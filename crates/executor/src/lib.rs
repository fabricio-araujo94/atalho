//! Asynchronous application execution with platform-specific process launching.

use atalho_core::{AppEntry, AppError, CommandEntry, Executor, History, Result};
#[cfg(windows)]
use std::path::Path;
use std::sync::Arc;

/// Default executor for the current platform.
pub struct SystemExecutor {
    history: Option<Arc<dyn History>>,
}

impl std::fmt::Debug for SystemExecutor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SystemExecutor")
            .field("records_history", &self.history.is_some())
            .finish()
    }
}

impl SystemExecutor {
    /// Creates a new executor for the current platform.
    #[must_use]
    pub const fn new() -> Self {
        Self { history: None }
    }

    /// Enables application launch history recording.
    #[must_use]
    pub fn with_history(mut self, history: Arc<dyn History>) -> Self {
        self.history = Some(history);
        self
    }

    async fn launch_entry(&self, app: &AppEntry) -> Result<()> {
        let application = app.clone();
        tokio::task::spawn_blocking(move || launch_application(&application))
            .await
            .map_err(|error| {
                AppError::execution_failed(format!("Application launcher task failed: {error}"))
            })??;

        if let Some(history) = &self.history
            && let Err(error) = history.record(app.id).await
        {
            tracing::warn!("Failed to record application launch: {error}");
        }
        Ok(())
    }
}

impl Default for SystemExecutor {
    fn default() -> Self {
        Self::new()
    }
}

/// Windows-specific executor. On other platforms it uses the standard system executor.
pub struct WindowsExecutor(SystemExecutor);

impl WindowsExecutor {
    /// Creates a Windows executor with optional launch history.
    #[must_use]
    pub fn new(history: Option<Arc<dyn History>>) -> Self {
        let executor = SystemExecutor::new();
        Self(match history {
            Some(history) => executor.with_history(history),
            None => executor,
        })
    }
}

#[async_trait::async_trait]
impl Executor for SystemExecutor {
    async fn launch(&self, app: &AppEntry) -> Result<()> {
        self.launch_entry(app).await
    }

    async fn execute_command(&self, command: &CommandEntry) -> Result<()> {
        let command = command.clone();
        tokio::task::spawn_blocking(move || launch_command(&command))
            .await
            .map_err(|error| {
                AppError::execution_failed(format!("Command launcher task failed: {error}"))
            })?
    }
}

#[async_trait::async_trait]
impl Executor for WindowsExecutor {
    async fn launch(&self, app: &AppEntry) -> Result<()> {
        self.0.launch_entry(app).await
    }

    async fn execute_command(&self, command: &CommandEntry) -> Result<()> {
        Executor::execute_command(&self.0, command).await
    }
}

#[cfg(windows)]
fn launch_application(app: &AppEntry) -> Result<()> {
    if let Some(shortcut) = app.shortcut_path.as_ref() {
        return windows_process::shell_execute(shortcut, None, app.requires_admin)
            .map_err(|error| launch_error(app, error));
    }
    if uses_shell_execute(app) {
        return windows_process::shell_execute(
            &app.executable_path,
            app.arguments.as_deref(),
            app.requires_admin,
        )
        .map_err(|error| launch_error(app, error));
    }
    windows_process::create_process(&app.executable_path, app.arguments.as_deref())
        .map_err(|error| launch_error(app, error))
}

#[cfg(any(windows, test))]
fn uses_shell_execute(app: &AppEntry) -> bool {
    app.requires_admin
        || app
            .executable_path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("msc"))
}

#[cfg(not(windows))]
fn launch_application(app: &AppEntry) -> Result<()> {
    let mut command = std::process::Command::new(&app.executable_path);
    if let Some(arguments) = &app.arguments {
        command.args(split_arguments(arguments));
    }
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| launch_error(app, error))
}

#[cfg(windows)]
fn launch_command(command: &CommandEntry) -> Result<()> {
    let path = Path::new(&command.command);
    windows_process::create_process_with_args(path, &command.args).map_err(|error| {
        AppError::execution_failed(format!(
            "Failed to execute command '{}': {error}",
            command.title
        ))
    })
}

#[cfg(not(windows))]
fn launch_command(command: &CommandEntry) -> Result<()> {
    std::process::Command::new(&command.command)
        .args(&command.args)
        .spawn()
        .map(|_| ())
        .map_err(|error| {
            AppError::execution_failed(format!(
                "Failed to execute command '{}': {error}",
                command.title
            ))
        })
}

fn launch_error(app: &AppEntry, error: impl std::fmt::Display) -> AppError {
    AppError::execution_failed(format!(
        "Failed to execute application '{}': {error}",
        app.name
    ))
}

#[cfg(not(windows))]
fn split_arguments(arguments: &str) -> Vec<&str> {
    arguments.split_whitespace().collect()
}

#[cfg(any(windows, test))]
fn quote_windows_argument(argument: &[u16]) -> Vec<u16> {
    let mut quoted = vec![u16::from(b'"')];
    let mut backslashes = 0;

    for &unit in argument {
        if unit == u16::from(b'\\') {
            backslashes += 1;
        } else if unit == u16::from(b'"') {
            quoted.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes * 2 + 1));
            quoted.push(unit);
            backslashes = 0;
        } else {
            quoted.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes));
            quoted.push(unit);
            backslashes = 0;
        }
    }

    quoted.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes * 2));
    quoted.push(u16::from(b'"'));
    quoted
}

#[cfg(any(windows, test))]
fn quote_cmd_argument(argument: &[u16]) -> Vec<u16> {
    let mut quoted = Vec::with_capacity(argument.len() + 2);
    quoted.push(u16::from(b'"'));
    quoted.extend_from_slice(argument);
    quoted.push(u16::from(b'"'));
    quoted
}

#[cfg(any(windows, test))]
fn validate_batch_component(
    value: &[u16],
    allow_parentheses: bool,
) -> std::result::Result<(), String> {
    let shell_metacharacters = [
        u16::from(b'&'),
        u16::from(b'|'),
        u16::from(b'<'),
        u16::from(b'>'),
        u16::from(b'^'),
        u16::from(b'%'),
        u16::from(b'!'),
        u16::from(b'"'),
    ];
    if value.iter().any(|unit| {
        *unit < 0x20
            || *unit == 0x7f
            || shell_metacharacters.contains(unit)
            || (!allow_parentheses && matches!(*unit, 0x28 | 0x29))
    }) {
        return Err(
            "batch paths and arguments cannot contain cmd.exe metacharacters or control characters"
                .to_owned(),
        );
    }
    Ok(())
}

#[cfg(windows)]
mod windows_process {
    use std::ffi::OsStr;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
    use windows::Win32::System::Threading::{
        CreateProcessW, DETACHED_PROCESS, PROCESS_INFORMATION, STARTUPINFOW,
    };
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, PWSTR};

    use super::{quote_cmd_argument, quote_windows_argument, validate_batch_component};

    #[derive(Clone, Copy)]
    enum Arguments<'a> {
        Raw(Option<&'a str>),
        Separate(&'a [String]),
    }

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: Owns the process/thread handle returned by CreateProcessW.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    pub fn shell_execute(
        path: &Path,
        arguments: Option<&str>,
        requires_admin: bool,
    ) -> std::result::Result<(), String> {
        let path_wide = wide(path.as_os_str());
        let args_wide = arguments.map(|arguments| wide(OsStr::new(arguments)));
        let verb = if requires_admin {
            wide(OsStr::new("runas"))
        } else {
            wide(OsStr::new("open"))
        };
        // SAFETY: All pointers refer to NUL-terminated buffers that remain live for the call.
        let result = unsafe {
            ShellExecuteW(
                HWND::default(),
                PCWSTR(verb.as_ptr()),
                PCWSTR(path_wide.as_ptr()),
                args_wide
                    .as_ref()
                    .map_or(PCWSTR::null(), |arguments| PCWSTR(arguments.as_ptr())),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        let error_code = result.0 as usize;
        if error_code <= 32 {
            let description = match error_code {
                0 => "out of memory or resources",
                2 => "file not found",
                3 => "path not found",
                5 => "access denied",
                8 => "out of memory",
                26 => "sharing violation",
                27 => "incomplete file association",
                28 => "DDE timeout",
                29 => "DDE transaction failed",
                30 => "DDE is busy",
                31 => "no application is associated with this file type",
                32 => "required DLL not found",
                _ => "unknown shell execution error",
            };
            Err(format!(
                "ShellExecuteW returned {error_code}: {description}"
            ))
        } else {
            Ok(())
        }
    }

    pub fn create_process(path: &Path, arguments: Option<&str>) -> std::result::Result<(), String> {
        create_process_with_arguments(path, Arguments::Raw(arguments))
    }

    pub fn create_process_with_args(
        path: &Path,
        arguments: &[String],
    ) -> std::result::Result<(), String> {
        create_process_with_arguments(path, Arguments::Separate(arguments))
    }

    fn create_process_with_arguments(
        path: &Path,
        arguments: Arguments<'_>,
    ) -> std::result::Result<(), String> {
        let path_wide: Vec<_> = path.as_os_str().encode_wide().collect();
        if path_wide.contains(&0) {
            return Err("process path contains a null character".to_owned());
        }
        let is_batch = path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
            });
        let (application_name, mut command_line) = if is_batch {
            build_batch_command_line(&path_wide, arguments)?
        } else {
            build_executable_command_line(path, &path_wide, arguments)?
        };
        command_line.push(0);

        let startup_info = STARTUPINFOW {
            cb: u32::try_from(size_of::<STARTUPINFOW>()).unwrap_or(u32::MAX),
            ..STARTUPINFOW::default()
        };
        let mut process_info = PROCESS_INFORMATION::default();
        let current_directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(|parent| wide(parent.as_os_str()));
        // SAFETY: `command_line` is mutable, NUL-terminated and remains alive for this call.
        unsafe {
            CreateProcessW(
                application_name
                    .as_ref()
                    .map_or(PCWSTR::null(), |name| PCWSTR(name.as_ptr())),
                PWSTR(command_line.as_mut_ptr()),
                None,
                None,
                false,
                DETACHED_PROCESS,
                None,
                current_directory
                    .as_ref()
                    .map_or(PCWSTR::null(), |directory| PCWSTR(directory.as_ptr())),
                &raw const startup_info,
                &raw mut process_info,
            )
            .map_err(|error| error.to_string())?;
        }
        let _process = OwnedHandle(process_info.hProcess);
        let _thread = OwnedHandle(process_info.hThread);
        Ok(())
    }

    fn build_batch_command_line(
        path_wide: &[u16],
        arguments: Arguments<'_>,
    ) -> std::result::Result<(Option<Vec<u16>>, Vec<u16>), String> {
        validate_batch_component(path_wide, true)?;

        let command_interpreter =
            std::env::var_os("COMSPEC").unwrap_or_else(|| OsStr::new("cmd.exe").to_os_string());
        let interpreter_wide: Vec<_> = command_interpreter.encode_wide().collect();
        let application_name = Path::new(&command_interpreter)
            .is_absolute()
            .then(|| wide(&command_interpreter));
        let mut command_line = quote_windows_argument(&interpreter_wide);
        append_ascii(&mut command_line, " /D /S /C \"");
        command_line.extend(quote_cmd_argument(path_wide));
        append_batch_arguments(&mut command_line, arguments)?;
        command_line.push(u16::from(b'"'));

        Ok((application_name, command_line))
    }

    fn append_batch_arguments(
        command_line: &mut Vec<u16>,
        arguments: Arguments<'_>,
    ) -> std::result::Result<(), String> {
        match arguments {
            Arguments::Raw(Some(arguments)) if !arguments.is_empty() => {
                let arguments_wide: Vec<_> = arguments.encode_utf16().collect();
                validate_batch_component(&arguments_wide, false)?;
                command_line.push(u16::from(b' '));
                command_line.extend(arguments_wide);
            }
            Arguments::Separate(arguments) => {
                append_separate_arguments(command_line, arguments, true)?;
            }
            Arguments::Raw(_) => {}
        }
        Ok(())
    }

    fn build_executable_command_line(
        path: &Path,
        path_wide: &[u16],
        arguments: Arguments<'_>,
    ) -> std::result::Result<(Option<Vec<u16>>, Vec<u16>), String> {
        let mut command_line = quote_windows_argument(path_wide);
        match arguments {
            Arguments::Raw(Some(arguments)) if !arguments.is_empty() => {
                let arguments_wide: Vec<_> = arguments.encode_utf16().collect();
                if arguments_wide.contains(&0) {
                    return Err("process arguments contain a null character".to_owned());
                }
                command_line.push(u16::from(b' '));
                command_line.extend(arguments_wide);
            }
            Arguments::Separate(arguments) => {
                append_separate_arguments(&mut command_line, arguments, false)?;
            }
            Arguments::Raw(_) => {}
        }
        let application_name = path.is_absolute().then(|| wide(path.as_os_str()));
        Ok((application_name, command_line))
    }

    fn append_separate_arguments(
        command_line: &mut Vec<u16>,
        arguments: &[String],
        validate_for_batch: bool,
    ) -> std::result::Result<(), String> {
        for argument in arguments {
            let argument_wide: Vec<_> = argument.encode_utf16().collect();
            if argument_wide.contains(&0) {
                return Err("process argument contains a null character".to_owned());
            }
            if validate_for_batch {
                validate_batch_component(&argument_wide, true)?;
            }
            command_line.push(u16::from(b' '));
            command_line.extend(if validate_for_batch {
                quote_cmd_argument(&argument_wide)
            } else {
                quote_windows_argument(&argument_wide)
            });
        }
        Ok(())
    }

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain([0]).collect()
    }

    fn append_ascii(command_line: &mut Vec<u16>, value: &str) {
        command_line.extend(value.encode_utf16());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atalho_core::{AppSource, History};
    use std::collections::HashMap;
    use std::time::Duration;
    use tokio::sync::mpsc;
    use uuid::Uuid;

    struct RecordingHistory(mpsc::UnboundedSender<Uuid>);

    #[async_trait::async_trait]
    impl History for RecordingHistory {
        async fn record(&self, entry_id: Uuid) -> Result<()> {
            self.0
                .send(entry_id)
                .map_err(|error| AppError::io_failed(error.to_string()))
        }

        async fn recent(&self, _limit: usize) -> Result<Vec<Uuid>> {
            Ok(Vec::new())
        }

        async fn frequency(&self) -> Result<HashMap<Uuid, u32>> {
            Ok(HashMap::new())
        }
    }

    struct BlockingHistory {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl History for BlockingHistory {
        async fn record(&self, _entry_id: Uuid) -> Result<()> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(())
        }

        async fn recent(&self, _limit: usize) -> Result<Vec<Uuid>> {
            Ok(Vec::new())
        }

        async fn frequency(&self) -> Result<HashMap<Uuid, u32>> {
            Ok(HashMap::new())
        }
    }

    fn missing_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "atalho_executor_test_{}_{}.exe",
            std::process::id(),
            name
        ))
    }

    #[test]
    fn msc_app_uses_shell_execute_association() {
        let app = AppEntry::new("Console", "tools/console.MSC", AppSource::Path);

        assert!(uses_shell_execute(&app));
    }

    #[test]
    fn regular_app_uses_shell_execute_only_when_elevation_is_required() {
        let app = AppEntry::new("Application", "tools/application.exe", AppSource::Path);
        assert!(!uses_shell_execute(&app));

        let elevated_app = app.with_admin_required(true);
        assert!(uses_shell_execute(&elevated_app));
    }

    #[test]
    fn windows_argument_quoting_preserves_spaces_quotes_and_trailing_backslashes() {
        let quote = |argument: &str| {
            String::from_utf16(&quote_windows_argument(
                &argument.encode_utf16().collect::<Vec<_>>(),
            ))
            .expect("quoted UTF-16 should be valid")
        };

        assert_eq!(quote("two words"), "\"two words\"");
        assert_eq!(quote("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote("C:\\tail\\"), "\"C:\\tail\\\\\"");
        assert_eq!(quote(""), "\"\"");
    }

    #[test]
    fn batch_quoting_preserves_trailing_backslashes() {
        let argument: Vec<_> = "C:\\tail\\".encode_utf16().collect();
        let quoted = String::from_utf16(&quote_cmd_argument(&argument))
            .expect("quoted UTF-16 should be valid");

        assert_eq!(quoted, "\"C:\\tail\\\"");
    }

    #[test]
    fn batch_validation_rejects_shell_metacharacters_and_controls() {
        let validate = |value: &str, allow_parentheses| {
            validate_batch_component(&value.encode_utf16().collect::<Vec<_>>(), allow_parentheses)
        };

        assert!(validate("safe argument with spaces", true).is_ok());
        assert!(validate("C:\\Program Files (x86)\\tool.bat", true).is_ok());
        assert!(validate("safe & unsafe", true).is_err());
        assert!(validate("C:\\tools\\%TEMP%\\tool.bat", true).is_err());
        assert!(validate("argument\"breakout", true).is_err());
        assert!(validate("C:\\tools & stuff\\tool.bat", true).is_err());
        assert!(validate("line\nbreak", true).is_err());
        assert!(validate("group (one)", false).is_err());
    }

    #[cfg(any(unix, windows))]
    fn successful_app() -> AppEntry {
        #[cfg(unix)]
        let executable = "/bin/sh";
        #[cfg(windows)]
        let executable = "cmd.exe";

        #[cfg(unix)]
        let arguments = "-c true";
        #[cfg(windows)]
        let arguments = "/C exit 0";

        AppEntry::new("Test process", executable, AppSource::Path).with_arguments(arguments)
    }

    #[tokio::test]
    async fn launch_nonexistent_binary_returns_execution_failed() {
        let executor = SystemExecutor::new();
        let app = AppEntry::new(
            "Missing",
            missing_path("missing_application"),
            AppSource::Path,
        );

        let error = executor
            .launch(&app)
            .await
            .expect_err("missing application must fail to launch");

        assert!(matches!(error, AppError::ExecutionFailed(_)));
    }

    #[tokio::test]
    async fn execute_nonexistent_command_returns_execution_failed() {
        let executor = SystemExecutor::new();
        let command = CommandEntry::new(
            "missing",
            "Missing command",
            missing_path("missing_command")
                .to_string_lossy()
                .into_owned(),
        );

        let error = executor
            .execute_command(&command)
            .await
            .expect_err("missing command must fail to execute");

        assert!(matches!(error, AppError::ExecutionFailed(_)));
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn successful_launch_records_application_id_in_history() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let history = Arc::new(RecordingHistory(sender));
        let executor = SystemExecutor::new().with_history(history);
        let app = successful_app();

        executor
            .launch(&app)
            .await
            .expect("test process should launch successfully");

        let recorded_id = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("history recording should complete")
            .expect("history recorder should send the application ID");
        assert_eq!(recorded_id, app.id);
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn successful_launch_waits_for_history_recording() {
        let history = Arc::new(BlockingHistory {
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let executor =
            Arc::new(SystemExecutor::new().with_history(Arc::<BlockingHistory>::clone(&history)));
        let app = successful_app();
        let launch = tokio::spawn(async move { executor.launch(&app).await });

        tokio::time::timeout(Duration::from_secs(5), history.started.notified())
            .await
            .expect("history recording should start");
        assert!(
            !launch.is_finished(),
            "launch should wait for history recording to finish"
        );

        history.release.notify_one();
        launch
            .await
            .expect("launch task should complete")
            .expect("test process should launch successfully");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_executor_launches_applications_and_commands() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let history = Arc::new(RecordingHistory(sender));
        let executor = WindowsExecutor::new(Some(history));
        let app = successful_app();
        let command =
            CommandEntry::new("test", "Test command", "cmd.exe").with_args(["/C", "exit", "0"]);

        executor
            .launch(&app)
            .await
            .expect("Windows executor should launch the test application");
        let recorded_id = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("Windows executor history recording should complete")
            .expect("history recorder should send the application ID");
        assert_eq!(recorded_id, app.id);

        executor
            .execute_command(&command)
            .await
            .expect("Windows executor should execute the test command");
    }
}
