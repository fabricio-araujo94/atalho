//! Windows shell link (.lnk) parsing via COM and `IShellLinkW`.

use atalho_core::{AppEntry, AppSource};
use std::path::PathBuf;
#[cfg(windows)]
use tracing::{debug, warn};

pub(crate) async fn index_shortcut(lnk_path: PathBuf, source: AppSource) -> Option<AppEntry> {
    let file_stem = lnk_path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_string();
    if file_stem.is_empty() {
        return None;
    }

    #[cfg(windows)]
    {
        let (shortcut_label, panic_label) = match source {
            AppSource::Desktop => ("desktop shortcut", "Desktop shortcut"),
            AppSource::StartMenu | AppSource::Path | AppSource::UserPinned => {
                ("shortcut", "Shortcut")
            }
        };
        let shortcut_copy = lnk_path.clone();
        let parse_result =
            tokio::task::spawn_blocking(move || parse_shortcut(&shortcut_copy)).await;

        match parse_result {
            Ok(Ok(info)) => {
                if !tokio::fs::try_exists(&info.target_path)
                    .await
                    .unwrap_or(false)
                {
                    debug!(
                        "Skipping {shortcut_label} {}: target {} does not exist",
                        lnk_path.display(),
                        info.target_path.display()
                    );
                    return None;
                }

                let mut entry = AppEntry::new(file_stem, info.target_path, source)
                    .with_shortcut(lnk_path)
                    .with_admin_required(info.requires_admin);
                if let Some(arguments) = info.arguments {
                    entry = entry.with_arguments(arguments);
                }
                if let Some(icon) = info.icon_path {
                    entry = entry.with_icon(icon);
                }
                Some(entry)
            }
            Ok(Err(error)) => {
                debug!(
                    "Failed to parse {shortcut_label} {}: {error}",
                    lnk_path.display()
                );
                None
            }
            Err(error) => {
                warn!(
                    "{panic_label} parsing task panicked for {}: {error}",
                    lnk_path.display()
                );
                None
            }
        }
    }

    #[cfg(not(windows))]
    {
        let canonical_target = tokio::fs::canonicalize(&lnk_path).await.unwrap_or(lnk_path);
        Some(AppEntry::new(file_stem, canonical_target, source))
    }
}

#[cfg(windows)]
mod windows_impl {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use windows::Win32::Foundation::{HWND, RPC_E_CHANGED_MODE};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, IPersistFile, STGM_READ,
    };
    use windows::Win32::UI::Shell::{
        IShellLinkDataList, IShellLinkW, SLDF_RUNAS_USER, SLR_NO_UI, ShellLink,
    };
    use windows::core::{Interface, PCWSTR};

    /// RAII guard ensuring `CoUninitialize` is called when leaving scope.
    pub struct ComGuard {
        _private: (),
        uninitialize: bool,
    }

    impl ComGuard {
        /// Initializes COM for the calling thread, reusing an existing apartment if needed.
        ///
        /// # Errors
        /// Returns [`windows::core::Error`] if COM initialization fails.
        pub fn new() -> windows::core::Result<Self> {
            // SAFETY: COM is initialized for this calling thread.
            let uninitialize = initialization_ownership(unsafe {
                CoInitializeEx(None, COINIT_MULTITHREADED).ok()
            })?;
            Ok(Self {
                _private: (),
                uninitialize,
            })
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.uninitialize {
                // SAFETY: This guard owns one successful CoInitializeEx call.
                unsafe { CoUninitialize() };
            }
        }
    }

    fn initialization_ownership(result: windows::core::Result<()>) -> windows::core::Result<bool> {
        match result {
            Ok(()) => Ok(true),
            Err(error) if error.code() == RPC_E_CHANGED_MODE => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Extracted properties from a Windows shortcut (.lnk) file.
    #[derive(Debug, Clone, Default)]
    pub struct ShortcutInfo {
        /// Resolved target executable path.
        pub target_path: PathBuf,
        /// Optional command-line arguments.
        pub arguments: Option<String>,
        /// Optional icon location path.
        pub icon_path: Option<PathBuf>,
        /// Whether the shortcut requests administrator elevation.
        pub requires_admin: bool,
    }

    /// Parses a `.lnk` file from disk and extracts target path, arguments, and icon location.
    ///
    /// # Errors
    /// Returns [`windows::core::Error`] if loading or resolving the shortcut fails.
    pub fn parse_shortcut(lnk_path: &Path) -> windows::core::Result<ShortcutInfo> {
        let _guard = ComGuard::new()?;

        // SAFETY: Instantiating ShellLink COM class in-process.
        let shell_link: IShellLinkW =
            unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)? };

        let persist: IPersistFile = shell_link.cast()?;

        let mut wide_path: Vec<u16> = lnk_path.as_os_str().encode_wide().collect();
        wide_path.push(0);

        // SAFETY: Loading shortcut file into IPersistFile with read-only access.
        unsafe {
            persist.Load(PCWSTR(wide_path.as_ptr()), STGM_READ)?;
        }

        let link_data: IShellLinkDataList = shell_link.cast()?;
        // SAFETY: Reads flags from the loaded shell link's data list.
        let link_flags = unsafe { link_data.GetFlags()? };
        let requires_admin = link_flags & SLDF_RUNAS_USER.0 as u32 != 0;

        // SAFETY: Resolving link without displaying UI dialogs if broken.
        if let Err(error) =
            unsafe { shell_link.Resolve(HWND(std::ptr::null_mut()), SLR_NO_UI.0 as u32) }
        {
            tracing::trace!(path = %lnk_path.display(), error = %error, "Failed to resolve shell link");
        }

        // 1. Target path
        let mut target_buf = [0u16; 1024];
        // SAFETY: Querying target path into preallocated buffer.
        unsafe {
            shell_link.GetPath(&mut target_buf, std::ptr::null_mut(), 0)?;
        }
        let target_len = target_buf.iter().position(|&c| c == 0).unwrap_or(0);
        if target_len == 0 {
            return Err(windows::core::Error::from_win32());
        }
        let target_os = OsString::from_wide(&target_buf[..target_len]);
        let raw_target = PathBuf::from(target_os);
        let target_path = dunce::canonicalize(&raw_target).unwrap_or(raw_target);

        // 2. Arguments
        let mut args_buf = [0u16; 1024];
        // SAFETY: Querying arguments string.
        if let Err(error) = unsafe { shell_link.GetArguments(&mut args_buf) } {
            tracing::trace!(path = %lnk_path.display(), error = %error, "Failed to read shell-link arguments");
        }
        let args_len = args_buf.iter().position(|&c| c == 0).unwrap_or(0);
        let arguments = if args_len > 0 {
            let s = String::from_utf16_lossy(&args_buf[..args_len])
                .trim()
                .to_string();
            if s.is_empty() { None } else { Some(s) }
        } else {
            None
        };

        // 3. Icon path
        let mut icon_buf = [0u16; 1024];
        let mut icon_index = 0i32;
        // SAFETY: Querying icon location string.
        if let Err(error) =
            unsafe { shell_link.GetIconLocation(&mut icon_buf, &raw mut icon_index) }
        {
            tracing::trace!(path = %lnk_path.display(), error = %error, "Failed to read shell-link icon location");
        }
        let icon_len = icon_buf.iter().position(|&c| c == 0).unwrap_or(0);
        let icon_path = if icon_len > 0 {
            let icon_os = OsString::from_wide(&icon_buf[..icon_len]);
            let raw_icon = PathBuf::from(icon_os);
            if raw_icon.exists() {
                Some(dunce::canonicalize(&raw_icon).unwrap_or(raw_icon))
            } else {
                None
            }
        } else {
            None
        };

        Ok(ShortcutInfo {
            target_path,
            arguments,
            icon_path,
            requires_admin,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::initialization_ownership;
        use windows::Win32::Foundation::{E_FAIL, RPC_E_CHANGED_MODE};
        use windows::core::Error;

        #[test]
        fn initialization_ownership_only_balances_owned_com_initialization() {
            assert!(matches!(initialization_ownership(Ok(())), Ok(true)));
            assert!(matches!(
                initialization_ownership(Err(Error::new(
                    RPC_E_CHANGED_MODE,
                    "COM already initialized in another apartment",
                ))),
                Ok(false)
            ));
            assert!(matches!(
                initialization_ownership(Err(Error::new(E_FAIL, "COM initialization failed"))),
                Err(error) if error.code() == E_FAIL
            ));
        }
    }
}

#[cfg(windows)]
pub use windows_impl::*;

#[cfg(not(windows))]
mod stub_impl {
    use atalho_core::{AppError, Result};
    use std::path::{Path, PathBuf};

    #[derive(Debug, Clone, Default)]
    pub struct ShortcutInfo {
        pub target_path: PathBuf,
        pub arguments: Option<String>,
        pub icon_path: Option<PathBuf>,
        pub requires_admin: bool,
    }

    /// Returns an unsupported-platform error because shell links require Windows COM.
    ///
    /// # Errors
    /// Always returns [`AppError::PlatformFailed`] on non-Windows platforms.
    pub fn parse_shortcut(_lnk_path: &Path) -> Result<ShortcutInfo> {
        Err(AppError::unsupported_platform())
    }
}

#[cfg(not(windows))]
pub use stub_impl::*;
