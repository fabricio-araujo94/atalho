use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

pub(crate) struct ComGuard {
    uninitialize: bool,
}

impl ComGuard {
    pub(crate) fn initialize() -> windows::core::Result<Self> {
        // SAFETY: COM is initialized for this calling thread.
        let uninitialize =
            initialization_ownership(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() })?;
        Ok(Self { uninitialize })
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
