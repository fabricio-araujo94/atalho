//! # Atalho Application Entry Point
//!
//! Composition root that owns the launcher runtime, tray, persistence, and
//! orderly shutdown sequence.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use app::search::SearchService;
use atalho_core::{
    AppConfig, AppEntry, AppSource, Config, Executor, History, HotkeyModifiers, KeyCode, Matcher,
    Persistence, SearchEvent, SearchRequest,
};
use executor::SystemExecutor;
use indexer::DefaultIndexer;
use matcher::FuzzyMatcher;
#[cfg(windows)]
use persistence::FilePersistence;
#[cfg(not(windows))]
use persistence::InMemoryPersistence;
use platform::{PlatformManager, SingleInstanceGuard, TrayController, TrayEvent};
use std::sync::{Arc, mpsc as std_mpsc};
use std::thread::JoinHandle;
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use ui::UiCommand;

fn main() -> atalho_core::Result<()> {
    let Some(instance) = SingleInstanceGuard::acquire()? else {
        return Ok(());
    };

    run_application(instance)
}

fn run_application(instance: SingleInstanceGuard) -> atalho_core::Result<()> {
    let session = initialize_application(instance)?;
    let (ui_result, shutdown_context) = run_ui(session);
    shutdown(shutdown_context);
    ui_result
}

struct ApplicationSession {
    config: AppConfig,
    app_persistence: Arc<dyn Persistence>,
    history: Arc<dyn History>,
    tray: TrayContext,
    search: SearchContext,
    workers: WorkerContext,
}

fn initialize_application(
    instance: SingleInstanceGuard,
) -> atalho_core::Result<ApplicationSession> {
    let persistence = initialize_persistence()?;
    let tray = initialize_tray(instance, &persistence.config)?;
    let (search, executor) = initialize_search(&persistence)?;
    let workers = start_workers(&search, &persistence, &tray, executor);
    Ok(ApplicationSession {
        config: persistence.config,
        app_persistence: persistence.app_persistence,
        history: persistence.history,
        tray,
        search,
        workers,
    })
}

fn run_ui(session: ApplicationSession) -> (atalho_core::Result<()>, ShutdownContext) {
    let ApplicationSession {
        config,
        app_persistence,
        history,
        tray,
        search,
        workers,
    } = session;
    let TrayContext {
        instance,
        tray,
        tray_event_bridge,
        ui_command_sender,
        ui_command_receiver,
    } = tray;
    let SearchContext {
        runtime,
        search_service,
        search_events,
    } = search;
    let WorkerContext {
        query_sender,
        execute_sender,
        query_worker,
        launch_worker,
        auto_start_sender,
        auto_start_worker,
    } = workers;

    let ui_result = ui::run(
        query_sender,
        execute_sender,
        search_events,
        ui_command_receiver,
        auto_start_sender.clone(),
        config.max_results,
        config.auto_start,
        config.theme,
    )
    .map_err(|error| atalho_core::AppError::execution_failed(format!("Iced UI failed: {error}")));

    let shutdown_context = ShutdownContext {
        runtime,
        search_service,
        auto_start_sender,
        ui_command_sender,
        query_worker,
        launch_worker,
        auto_start_worker,
        app_persistence,
        history,
        instance,
        tray,
        tray_event_bridge,
    };
    (ui_result, shutdown_context)
}

struct PersistenceContext {
    config: AppConfig,
    app_persistence: Arc<dyn Persistence>,
    history: Arc<dyn History>,
    config_store: Arc<dyn Config>,
}

fn initialize_persistence() -> atalho_core::Result<PersistenceContext> {
    #[cfg(windows)]
    let persistence = Arc::new(FilePersistence::new()?);
    #[cfg(not(windows))]
    let persistence = Arc::new(InMemoryPersistence::new());
    let app_persistence = Arc::clone(&persistence);
    let history = Arc::clone(&persistence);
    let app_persistence: Arc<dyn Persistence> = app_persistence;
    let history: Arc<dyn History> = history;
    let config_store = Arc::clone(&persistence);
    let config_store: Arc<dyn Config> = config_store;
    #[cfg(windows)]
    let config = load_startup_config(&persistence)?;
    #[cfg(not(windows))]
    let config = config_store.load()?;
    Ok(PersistenceContext {
        config,
        app_persistence,
        history,
        config_store,
    })
}

#[cfg(windows)]
fn load_startup_config(persistence: &FilePersistence) -> atalho_core::Result<AppConfig> {
    if let Some(config) = persistence.load_optional_config()? {
        return Ok(config);
    }

    let config = initial_config(None, platform::auto_start_enabled()?);
    persistence.save(&config)?;
    Ok(config)
}

fn initial_config(saved_config: Option<AppConfig>, startup_shortcut_exists: bool) -> AppConfig {
    saved_config.unwrap_or_else(|| AppConfig {
        auto_start: startup_shortcut_exists,
        ..AppConfig::default()
    })
}

struct TrayContext {
    instance: SingleInstanceGuard,
    tray: TrayController,
    tray_event_bridge: JoinHandle<()>,
    ui_command_sender: mpsc::UnboundedSender<UiCommand>,
    ui_command_receiver: mpsc::UnboundedReceiver<UiCommand>,
}

fn initialize_tray(
    mut instance: SingleInstanceGuard,
    config: &AppConfig,
) -> atalho_core::Result<TrayContext> {
    let (hotkey_modifiers, hotkey_key) = configured_hotkey(&config.hotkey);
    let (tray_event_sender, tray_event_receiver) = std_mpsc::channel();
    let tray = TrayController::start(tray_event_sender.clone(), hotkey_modifiers, hotkey_key)?;
    instance.listen_for_show(tray_event_sender)?;

    let (ui_command_sender, ui_command_receiver) = mpsc::unbounded_channel();
    let tray_event_bridge =
        start_tray_event_bridge(tray_event_receiver, ui_command_sender.clone())?;

    let platform = PlatformManager::new();
    info!("Platform detected: {:?}", platform.platform_kind());

    Ok(TrayContext {
        instance,
        tray,
        tray_event_bridge,
        ui_command_sender,
        ui_command_receiver,
    })
}

struct SearchContext {
    runtime: tokio::runtime::Runtime,
    search_service: Arc<SearchService>,
    search_events: tokio::sync::broadcast::Receiver<SearchEvent>,
}

fn initialize_search(
    persistence: &PersistenceContext,
) -> atalho_core::Result<(SearchContext, Arc<SystemExecutor>)> {
    let indexer = default_indexer(&persistence.config);
    let matcher = Arc::new(FuzzyMatcher::new());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            atalho_core::AppError::execution_failed(format!("Tokio startup failed: {error}"))
        })?;
    let search_service = Arc::new(
        SearchService::with_debounce(
            indexer,
            Arc::clone(&matcher) as Arc<dyn Matcher>,
            Arc::clone(&persistence.app_persistence),
            std::time::Duration::from_millis(persistence.config.debounce_ms),
        )
        .with_history(Arc::clone(&persistence.history)),
    );
    let executor = Arc::new(SystemExecutor::new().with_history(Arc::clone(&persistence.history)));
    let search_events = search_service.subscribe();
    runtime.block_on(search_service.initialize())?;
    Ok((
        SearchContext {
            runtime,
            search_service,
            search_events,
        },
        executor,
    ))
}

struct WorkerContext {
    query_sender: mpsc::UnboundedSender<SearchRequest>,
    execute_sender: mpsc::UnboundedSender<AppEntry>,
    query_worker: tokio::task::JoinHandle<()>,
    launch_worker: tokio::task::JoinHandle<()>,
    auto_start_sender: mpsc::UnboundedSender<bool>,
    auto_start_worker: tokio::task::JoinHandle<()>,
}

fn start_workers(
    search: &SearchContext,
    persistence: &PersistenceContext,
    tray: &TrayContext,
    executor: Arc<SystemExecutor>,
) -> WorkerContext {
    let (query_sender, mut query_receiver) = mpsc::unbounded_channel();
    let service = Arc::clone(&search.search_service);
    let query_worker = search.runtime.spawn(async move {
        while let Some(request) = query_receiver.recv().await {
            service.submit_query(request);
        }
    });

    let (execute_sender, mut execute_receiver) = mpsc::unbounded_channel();
    let launch_service = Arc::clone(&search.search_service);
    let launch_worker = search.runtime.spawn(async move {
        while let Some(entry) = execute_receiver.recv().await {
            if let Err(error) = executor.execute_app(&entry).await {
                launch_service.report_error(error);
            }
        }
    });

    let (auto_start_sender, auto_start_worker) = start_auto_start_worker(
        &search.runtime,
        persistence.config.clone(),
        Arc::clone(&persistence.config_store),
        Arc::clone(&search.search_service),
        tray.ui_command_sender.clone(),
    );

    WorkerContext {
        query_sender,
        execute_sender,
        query_worker,
        launch_worker,
        auto_start_sender,
        auto_start_worker,
    }
}

struct ShutdownContext {
    runtime: tokio::runtime::Runtime,
    search_service: Arc<SearchService>,
    auto_start_sender: mpsc::UnboundedSender<bool>,
    ui_command_sender: mpsc::UnboundedSender<UiCommand>,
    query_worker: tokio::task::JoinHandle<()>,
    launch_worker: tokio::task::JoinHandle<()>,
    auto_start_worker: tokio::task::JoinHandle<()>,
    app_persistence: Arc<dyn Persistence>,
    history: Arc<dyn History>,
    instance: SingleInstanceGuard,
    tray: TrayController,
    tray_event_bridge: JoinHandle<()>,
}

fn shutdown(context: ShutdownContext) {
    // Best effort: each cleanup step runs even if a previous one fails.
    let ShutdownContext {
        runtime,
        search_service,
        auto_start_sender,
        ui_command_sender,
        query_worker,
        launch_worker,
        auto_start_worker,
        app_persistence,
        history,
        mut instance,
        mut tray,
        tray_event_bridge,
    } = context;
    search_service.cancel_tasks();
    drop(auto_start_sender);
    drop(ui_command_sender);
    runtime.block_on(async {
        for (name, result) in [
            (
                "query worker",
                query_worker.await.map_err(|error| error.to_string()),
            ),
            (
                "launch worker",
                launch_worker.await.map_err(|error| error.to_string()),
            ),
            (
                "auto-start worker",
                auto_start_worker.await.map_err(|error| error.to_string()),
            ),
        ] {
            if let Err(error) = result {
                error!("{name} did not stop cleanly: {error}");
            }
        }
        let cached_apps = search_service.cache().read().await.clone();
        if let Err(error) = app_persistence.save_apps(&cached_apps).await {
            error!("Could not flush the application index: {error}");
        }
        if let Err(error) = history.flush().await {
            error!("Could not flush launch history: {error}");
        }
    });
    if let Err(error) = instance.stop_listening() {
        error!("Could not stop the single-instance listener: {error}");
    }
    if let Err(error) = tray.shutdown() {
        error!("Could not remove the launcher tray icon: {error}");
    }
    if tray_event_bridge.join().is_err() {
        warn!("Tray event bridge did not stop cleanly");
    }
    drop(instance);
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
}

fn start_tray_event_bridge(
    receiver: std_mpsc::Receiver<TrayEvent>,
    ui_sender: mpsc::UnboundedSender<UiCommand>,
) -> atalho_core::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("launcher-tray-event-bridge".to_owned())
        .spawn(move || {
            while let Ok(event) = receiver.recv() {
                let command = match event {
                    TrayEvent::ToggleVisibility => UiCommand::ToggleVisibility,
                    TrayEvent::Show => UiCommand::Show,
                    TrayEvent::Settings => UiCommand::OpenSettings,
                    TrayEvent::Quit => UiCommand::Quit,
                };
                if ui_sender.send(command).is_err() {
                    break;
                }
            }
        })
        .map_err(|error| {
            atalho_core::AppError::execution_failed(format!(
                "Tray event bridge startup failed: {error}"
            ))
        })
}

fn default_indexer(config: &AppConfig) -> Arc<DefaultIndexer> {
    let sources: Vec<AppSource> = config
        .index_sources
        .iter()
        .filter(|toggle| toggle.enabled)
        .map(|toggle| toggle.source)
        .collect();
    Arc::new(DefaultIndexer::from_sources(&sources))
}

fn configured_hotkey(value: &str) -> (HotkeyModifiers, KeyCode) {
    parse_hotkey(value).unwrap_or_else(|error| {
        warn!(
            hotkey = %value,
            %error,
            "Invalid configured hotkey; using Alt+Space"
        );
        (HotkeyModifiers::ALT, KeyCode::Space)
    })
}

fn parse_hotkey(value: &str) -> std::result::Result<(HotkeyModifiers, KeyCode), String> {
    let mut modifiers = HotkeyModifiers::NONE;
    let mut key = None;
    for part in value.split('+').map(str::trim) {
        if part.is_empty() {
            return Err("hotkey contains an empty component".to_owned());
        }

        let parsed_key = match part.to_ascii_lowercase().as_str() {
            "alt" => {
                modifiers.alt = true;
                None
            }
            "ctrl" | "control" => {
                modifiers.ctrl = true;
                None
            }
            "shift" => {
                modifiers.shift = true;
                None
            }
            "win" | "super" | "windows" => {
                modifiers.win = true;
                None
            }
            "space" => Some(KeyCode::Space),
            "enter" | "return" => Some(KeyCode::Return),
            "escape" | "esc" => Some(KeyCode::Escape),
            "tab" => Some(KeyCode::Tab),
            "backspace" => Some(KeyCode::Backspace),
            "plus" => Some(KeyCode::Char('+')),
            f if f.starts_with('f') && f.len() > 1 => {
                let rest = f
                    .strip_prefix('f')
                    .ok_or_else(|| format!("invalid function key {part:?}"))?;
                let number = rest.parse::<u8>().map_err(|_| {
                    format!("invalid function key {part:?}; expected F1 through F24")
                })?;
                if !(1..=24).contains(&number) {
                    return Err(format!(
                        "invalid function key {part:?}; expected F1 through F24"
                    ));
                }
                Some(KeyCode::F(number))
            }
            _ => {
                let mut chars = part.chars();
                match (chars.next(), chars.next()) {
                    (Some(character), None) => Some(KeyCode::Char(character)),
                    _ => return Err(format!("invalid hotkey key {part:?}")),
                }
            }
        };
        if let Some(parsed_key) = parsed_key
            && key.replace(parsed_key).is_some()
        {
            return Err("hotkey must contain exactly one key".to_owned());
        }
    }
    key.map(|key| (modifiers, key))
        .ok_or_else(|| "hotkey must contain a key".to_owned())
}

fn start_auto_start_worker(
    runtime: &tokio::runtime::Runtime,
    config: AppConfig,
    config_store: Arc<dyn Config>,
    service: Arc<SearchService>,
    ui_sender: mpsc::UnboundedSender<UiCommand>,
) -> (mpsc::UnboundedSender<bool>, tokio::task::JoinHandle<()>) {
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let worker = runtime.spawn(async move {
        let mut current_config = config;
        while let Some(enabled) = receiver.recv().await {
            let previous = current_config.auto_start;
            let os_result = tokio::task::spawn_blocking(move || platform::set_auto_start(enabled))
                .await
                .map_err(|error| {
                    atalho_core::AppError::execution_failed(format!(
                        "Auto-start registration task failed: {error}"
                    ))
                })
                .and_then(std::convert::identity);
            if let Err(error) = os_result {
                service.report_error(error);
                let _ = ui_sender.send(UiCommand::AutoStartState(previous));
                continue;
            }

            let mut updated = current_config.clone();
            updated.auto_start = enabled;
            let config_for_save = Arc::clone(&config_store);
            let save_result = tokio::task::spawn_blocking(move || config_for_save.save(&updated))
                .await
                .map_err(|error| {
                    atalho_core::AppError::execution_failed(format!(
                        "Auto-start configuration save task failed: {error}"
                    ))
                })
                .and_then(std::convert::identity);
            if let Err(error) = save_result {
                match tokio::task::spawn_blocking(move || platform::set_auto_start(previous)).await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(rollback_error)) => {
                        error!("Could not restore prior auto-start registration: {rollback_error}");
                    }
                    Err(join_error) => {
                        error!("Auto-start rollback task failed to join: {join_error}");
                    }
                }
                service.report_error(error);
                let _ = ui_sender.send(UiCommand::AutoStartState(previous));
            } else {
                current_config.auto_start = enabled;
                let _ = ui_sender.send(UiCommand::AutoStartState(enabled));
            }
        }
    });
    (sender, worker)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_config_uses_startup_shortcut_only_without_saved_preferences() {
        assert!(initial_config(None, true).auto_start);
        assert!(!initial_config(None, false).auto_start);
        assert!(
            !initial_config(
                Some(AppConfig {
                    auto_start: false,
                    ..AppConfig::default()
                }),
                true,
            )
            .auto_start
        );
    }

    #[test]
    fn parse_hotkey_accepts_case_insensitive_function_keys() {
        assert_eq!(
            parse_hotkey("alt+F12"),
            Ok((HotkeyModifiers::ALT, KeyCode::F(12)))
        );
        assert_eq!(
            parse_hotkey("F24"),
            Ok((HotkeyModifiers::NONE, KeyCode::F(24)))
        );
    }

    #[test]
    fn parse_hotkey_accepts_named_plus_key() {
        assert_eq!(
            parse_hotkey("alt+plus"),
            Ok((HotkeyModifiers::ALT, KeyCode::Char('+')))
        );
    }

    #[test]
    fn parse_hotkey_rejects_invalid_function_keys() {
        assert!(parse_hotkey("F0").is_err());
        assert!(parse_hotkey("F25").is_err());
        assert!(parse_hotkey("F٢").is_err());
        assert!(parse_hotkey("Ctrl+").is_err());
        assert!(parse_hotkey("Ctrl+A+B").is_err());
    }

    #[test]
    fn parse_hotkey_accepts_exactly_one_unicode_scalar_as_a_key() {
        assert_eq!(
            parse_hotkey("alt+é"),
            Ok((HotkeyModifiers::ALT, KeyCode::Char('é')))
        );
        assert!(parse_hotkey("ab").is_err());
        assert_eq!(
            configured_hotkey("invalid"),
            (HotkeyModifiers::ALT, KeyCode::Space)
        );
    }
}
