//! Iced-based graphical interface for the Atalho launcher.

pub mod style;

use atalho_core::{AppEntry, ScoredMatch, SearchEvent, SearchRequest, ThemeName};
#[cfg(windows)]
use atalho_core::{ForegroundManager, WindowHelper};
use iced::futures::SinkExt;
use iced::keyboard::{self, Key, Modifiers};
use iced::widget::{button, checkbox, column, container, row, scrollable, text, text_input};
use iced::{
    Alignment, Color, Element, Event, Fill, Length, Subscription, Task, Theme as IcedTheme, event,
    window,
};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{Mutex, broadcast, mpsc};

static NEXT_SUBSCRIPTION_ID: AtomicU64 = AtomicU64::new(1);
const SEARCH_INPUT_ID: &str = "launcher-search";

/// Custom launcher palette.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    /// Main panel fill.
    pub background: Color,
    /// Primary label color.
    pub foreground: Color,
    /// Interactive accent.
    pub accent: Color,
    /// Selected result fill.
    pub selection: Color,
    /// Match highlight color.
    pub highlight: Color,
}

impl Theme {
    /// Dark launcher palette.
    pub const DARK: Self = Self {
        background: style::DARK_BACKGROUND,
        foreground: style::DARK_FOREGROUND,
        accent: style::DARK_ACCENT,
        selection: style::DARK_SELECTION,
        highlight: style::DARK_HIGHLIGHT,
    };

    /// Light launcher palette.
    pub const LIGHT: Self = Self {
        background: style::LIGHT_BACKGROUND,
        foreground: style::LIGHT_FOREGROUND,
        accent: style::LIGHT_ACCENT,
        selection: style::LIGHT_SELECTION,
        highlight: style::LIGHT_HIGHLIGHT,
    };

    /// Solarized launcher palette.
    pub const SOLARIZED: Self = Self {
        background: style::SOLARIZED_BACKGROUND,
        foreground: style::SOLARIZED_FOREGROUND,
        accent: style::SOLARIZED_ACCENT,
        selection: style::SOLARIZED_SELECTION,
        highlight: style::SOLARIZED_HIGHLIGHT,
    };
}

impl Default for Theme {
    fn default() -> Self {
        Self::DARK
    }
}

/// Messages handled by the launcher Elm update loop.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    /// Search input changed.
    QueryChanged(String),
    /// Search service returned a result set.
    ResultsReceived(Vec<ScoredMatch>, usize, u64),
    /// An application icon finished loading.
    IconLoaded(PathBuf, Option<atalho_core::Image>),
    /// Search service started processing the latest query.
    SearchLoading,
    /// Search service reported an error.
    SearchFailed(String),
    /// Clear a transient execution or search error message.
    ToastExpired,
    /// Move selection to the previous result.
    SelectionUp,
    /// Move selection to the next result.
    SelectionDown,
    /// Focus the next focusable widget.
    FocusNext,
    /// Focus the previous focusable widget.
    FocusPrevious,
    /// Execute the selected result.
    ExecuteSelected,
    /// Show or hide the launcher contents.
    ToggleVisibility,
    /// Switch the launcher palette.
    ThemeChanged(Theme),
    /// Clear the current query.
    ClearQuery,
    /// Apply the available monitor width to the launcher window.
    MonitorSizeReceived(window::Id, Option<iced::Size>),
    /// Apply native window configuration after the Iced window is created.
    NativeWindowReady(u64),
    /// Select a result row by index.
    SelectResult(usize),
    /// Execute a result by index.
    ExecuteResult(usize),
    /// Open the settings panel.
    OpenSettings,
    /// Return from settings to search.
    CloseSettings,
    /// Change the sign-in startup preference.
    AutoStartChanged(bool),
    /// Apply the startup preference after the platform operation completes.
    AutoStartState(bool),
    /// Exit the application after lifecycle cleanup is initiated.
    Quit,
    /// Handle an event from the tray/lifecycle command stream.
    UiCommand(UiCommand),
}

/// Commands sent to the UI from the tray and lifecycle coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiCommand {
    /// Show the launcher window.
    Show,
    /// Toggle launcher visibility.
    ToggleVisibility,
    /// Open launcher settings.
    OpenSettings,
    /// Exit the launcher.
    Quit,
    /// Update the displayed startup state.
    AutoStartState(bool),
}

/// Iced application state for the launcher.
pub struct LauncherState {
    /// Current search text.
    pub query: String,
    /// Ranked result candidates.
    pub results: Vec<ScoredMatch>,
    /// Selected result index.
    pub selected_index: usize,
    /// Whether launcher content is currently visible.
    pub is_visible: bool,
    /// Active launcher palette.
    pub theme: Theme,
    /// Maximum number of displayed search results.
    pub max_results: usize,
    window_width: f32,
    /// Total number of matches before truncation.
    pub total_results: usize,
    /// Last search duration in microseconds.
    pub elapsed_us: u64,
    /// Most recent search error, if any.
    pub search_error: Option<String>,
    /// Whether the settings panel is open.
    pub settings_open: bool,
    /// Whether the launcher starts at sign-in.
    pub auto_start: bool,
    icons: HashMap<PathBuf, atalho_core::Image>,
    loading_icons: HashSet<PathBuf>,
    query_sender: mpsc::UnboundedSender<SearchRequest>,
    execute_sender: mpsc::UnboundedSender<AppEntry>,
    auto_start_sender: mpsc::UnboundedSender<bool>,
    ui_commands: UiCommandSource,
    search_events: SearchEventSource,
    #[cfg(windows)]
    native_hwnd: Option<atalho_core::Hwnd>,
}

impl LauncherState {
    /// Creates launcher state connected to the async search and execution channels.
    #[must_use]
    #[allow(clippy::missing_const_for_fn)]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        query_sender: mpsc::UnboundedSender<SearchRequest>,
        execute_sender: mpsc::UnboundedSender<AppEntry>,
        search_events: SearchEventSource,
        ui_commands: UiCommandSource,
        auto_start_sender: mpsc::UnboundedSender<bool>,
        max_results: usize,
        auto_start: bool,
        theme_name: ThemeName,
    ) -> Self {
        let theme = match theme_name {
            ThemeName::Dark => Theme::DARK,
            ThemeName::Light => Theme::LIGHT,
            ThemeName::Solarized => Theme::SOLARIZED,
        };
        Self {
            query: String::new(),
            results: Vec::new(),
            selected_index: 0,
            is_visible: true,
            theme,
            max_results,
            window_width: style::WINDOW_WIDTH,
            total_results: 0,
            elapsed_us: 0,
            search_error: None,
            settings_open: false,
            auto_start,
            icons: HashMap::new(),
            loading_icons: HashSet::new(),
            query_sender,
            execute_sender,
            auto_start_sender,
            ui_commands,
            search_events,
            #[cfg(windows)]
            native_hwnd: None,
        }
    }

    /// Updates state and sends side-effectful work through async channels.
    pub fn update(&mut self, message: Message) -> Task<Message> {
        if self.settings_open
            && matches!(
                &message,
                Message::SelectionUp
                    | Message::SelectionDown
                    | Message::ExecuteSelected
                    | Message::ExecuteResult(_)
            )
        {
            return Task::none();
        }

        match message {
            Message::QueryChanged(query) => self.update_query(query),
            Message::ResultsReceived(results, total, elapsed_us) => {
                self.update_results(results, total, elapsed_us)
            }
            Message::MonitorSizeReceived(id, monitor_size) => {
                self.update_monitor_size(id, monitor_size)
            }
            Message::NativeWindowReady(raw_id) => {
                self.update_native_window(raw_id);
                Task::none()
            }
            Message::IconLoaded(path, image) => {
                self.loading_icons.remove(&path);
                if let Some(image) = image {
                    self.icons.insert(path, image);
                }
                Task::none()
            }
            Message::SearchLoading | Message::ToastExpired => {
                self.search_error = None;
                Task::none()
            }
            Message::SearchFailed(error) => self.update_search_failed(error),
            Message::SelectionUp => {
                self.select_previous();
                Task::none()
            }
            Message::SelectionDown => {
                self.select_next();
                Task::none()
            }
            Message::FocusNext => iced::widget::operation::focus_next(),
            Message::FocusPrevious => iced::widget::operation::focus_previous(),
            Message::ExecuteSelected => self.execute_selected(),
            Message::ToggleVisibility => self.toggle_visibility(),
            Message::ThemeChanged(theme) => {
                self.theme = theme;
                Task::none()
            }
            Message::ClearQuery => self.clear_query(),
            Message::SelectResult(index) => {
                if index < self.results.len() {
                    self.selected_index = index;
                }
                Task::none()
            }
            Message::ExecuteResult(index) => self.execute_at(index),
            Message::OpenSettings => self.open_settings(),
            Message::CloseSettings => self.close_settings(),
            Message::AutoStartChanged(enabled) => {
                self.auto_start = enabled;
                if let Err(error) = self.auto_start_sender.send(enabled) {
                    self.search_error = Some(format!("Settings service unavailable: {error}"));
                }
                Task::none()
            }
            Message::AutoStartState(enabled) => {
                self.auto_start = enabled;
                Task::none()
            }
            Message::Quit => iced::exit(),
            Message::UiCommand(command) => self.handle_command(command),
        }
    }

    fn update_query(&mut self, query: String) -> Task<Message> {
        self.query.clone_from(&query);
        self.selected_index = 0;
        if let Err(error) = self
            .query_sender
            .send(SearchRequest::new(query, self.max_results))
        {
            self.search_error = Some(format!("Search service unavailable: {error}"));
        }
        focus_search_input()
    }

    fn update_results(
        &mut self,
        results: Vec<ScoredMatch>,
        total: usize,
        elapsed_us: u64,
    ) -> Task<Message> {
        self.results = results.into_iter().take(self.max_results).collect();
        self.total_results = total;
        self.elapsed_us = elapsed_us;
        self.search_error = None;
        self.selected_index = 0;
        let mut tasks = Vec::new();
        for scored in &self.results {
            let entry = &scored.entry;
            let icon_path = entry
                .icon_path
                .clone()
                .unwrap_or_else(|| entry.executable_path.clone());
            if self.icons.contains_key(&icon_path) || !self.loading_icons.insert(icon_path.clone())
            {
                continue;
            }
            let task_path = icon_path;
            tasks.push(Task::perform(
                async move {
                    let image = platform::icon_for(&task_path).await.ok();
                    (task_path, image)
                },
                |(path, image)| Message::IconLoaded(path, image),
            ));
        }
        let new_size = iced::Size::new(self.window_width, self.window_height());
        let resize_task = window::latest()
            .then(move |id| id.map_or_else(Task::none, |id| window::resize(id, new_size)));
        tasks.push(resize_task);
        Task::batch(tasks)
    }

    fn update_monitor_size(
        &mut self,
        id: window::Id,
        monitor_size: Option<iced::Size>,
    ) -> Task<Message> {
        let Some(monitor_size) = monitor_size else {
            eprintln!("Unable to adapt launcher width: monitor dimensions are unavailable.");
            return Task::none();
        };
        self.window_width = style::responsive_window_width(monitor_size.width);
        let new_size = iced::Size::new(self.window_width, self.window_height());
        let minimum_width = self.window_width.min(style::MIN_WINDOW_WIDTH);
        let horizontal_adjustment = (style::WINDOW_WIDTH - self.window_width) / 2.0;
        window::position(id).then(move |position| {
            let mut tasks = vec![
                window::resize(id, new_size),
                window::set_min_size(
                    id,
                    Some(iced::Size::new(minimum_width, style::INITIAL_WINDOW_HEIGHT)),
                ),
            ];
            if let Some(position) = position {
                tasks.push(window::move_to(
                    id,
                    iced::Point::new(position.x + horizontal_adjustment, position.y),
                ));
            }
            Task::batch(tasks)
        })
    }

    fn update_native_window(&mut self, raw_id: u64) {
        #[cfg(windows)]
        match isize::try_from(raw_id) {
            Ok(hwnd) => {
                self.native_hwnd = Some(hwnd);
                let mut helper = platform::WindowsWindowHelper::new();
                if let Err(error) = helper.set_borderless(hwnd) {
                    let message = format!("Could not configure launcher window: {error}");
                    eprintln!("{message}");
                    self.search_error = Some(message);
                }
            }
            Err(error) => {
                let message = format!("Invalid native launcher window handle: {error}");
                eprintln!("{message}");
                self.search_error = Some(message);
            }
        }
        #[cfg(not(windows))]
        let _ = raw_id;
    }

    fn update_search_failed(&mut self, error: String) -> Task<Message> {
        self.search_error = Some(error);
        Task::perform(
            tokio::time::sleep(std::time::Duration::from_secs(3)),
            |()| Message::ToastExpired,
        )
    }

    fn clear_query(&mut self) -> Task<Message> {
        self.query.clear();
        self.selected_index = 0;
        if let Err(error) = self
            .query_sender
            .send(SearchRequest::new(String::new(), self.max_results))
        {
            self.search_error = Some(format!("Search service unavailable: {error}"));
        }
        Task::none()
    }

    fn open_settings(&mut self) -> Task<Message> {
        self.settings_open = true;
        self.is_visible = true;
        #[cfg(windows)]
        self.activate_native_window();
        let size = iced::Size::new(self.window_width, self.window_height());
        window::latest().then(move |id| {
            id.map_or_else(Task::none, |id| {
                Task::batch([window::minimize(id, false), window::resize(id, size)])
            })
        })
    }

    fn close_settings(&mut self) -> Task<Message> {
        self.settings_open = false;
        let size = iced::Size::new(self.window_width, self.window_height());
        window::latest().then(move |id| {
            id.map_or_else(Task::none, |id| {
                Task::batch([window::resize(id, size), focus_search_input()])
            })
        })
    }

    fn window_height(&self) -> f32 {
        if self.settings_open {
            style::SETTINGS_WINDOW_HEIGHT
        } else {
            let visible_rows = u16::try_from(self.results.len())
                .unwrap_or(u16::MAX)
                .min(style::MAX_VISIBLE_RESULTS);
            style::RESULT_ROW_HEIGHT
                .mul_add(f32::from(visible_rows), style::INITIAL_WINDOW_HEIGHT)
                .min(style::MAX_WINDOW_HEIGHT)
        }
    }

    fn toggle_visibility(&mut self) -> Task<Message> {
        self.is_visible = !self.is_visible;
        let minimized = !self.is_visible;
        if !minimized {
            #[cfg(windows)]
            self.activate_native_window();
        }
        window::latest().then(move |id| {
            id.map_or_else(Task::none, |id| {
                if minimized {
                    window::minimize(id, true)
                } else {
                    Task::batch([
                        window::minimize(id, false),
                        window::gain_focus(id),
                        focus_search_input(),
                    ])
                }
            })
        })
    }

    fn handle_command(&mut self, command: UiCommand) -> Task<Message> {
        match command {
            UiCommand::Show => {
                self.is_visible = true;
                #[cfg(windows)]
                self.activate_native_window();
                window::latest().then(|id| {
                    id.map_or_else(Task::none, |id| {
                        Task::batch([
                            window::minimize(id, false),
                            window::gain_focus(id),
                            focus_search_input(),
                        ])
                    })
                })
            }
            UiCommand::ToggleVisibility => self.update(Message::ToggleVisibility),
            UiCommand::OpenSettings => self.update(Message::OpenSettings),
            UiCommand::Quit => self.update(Message::Quit),
            UiCommand::AutoStartState(enabled) => self.update(Message::AutoStartState(enabled)),
        }
    }

    #[cfg(windows)]
    fn activate_native_window(&mut self) {
        if let Some(hwnd) = self.native_hwnd
            && let Err(error) = platform::WindowsForegroundManager::new().bring_to_front(hwnd)
        {
            let message = format!("Could not activate launcher window: {error}");
            eprintln!("{message}");
            self.search_error = Some(message);
        }
    }

    const fn select_previous(&mut self) {
        if !self.results.is_empty() {
            self.selected_index = if self.selected_index == 0 {
                self.results.len() - 1
            } else {
                self.selected_index - 1
            };
        }
    }

    const fn select_next(&mut self) {
        if !self.results.is_empty() {
            self.selected_index = (self.selected_index + 1) % self.results.len();
        }
    }

    fn execute_selected(&mut self) -> Task<Message> {
        self.execute_at(self.selected_index)
    }

    fn execute_at(&mut self, index: usize) -> Task<Message> {
        if let Some(entry) = self.results.get(index).map(|result| result.entry.clone()) {
            return match self.execute_sender.send(entry) {
                Ok(()) => {
                    self.is_visible = false;
                    window::latest()
                        .then(|id| id.map_or_else(Task::none, |id| window::minimize(id, true)))
                }
                Err(error) => {
                    self.search_error = Some(format!("Application executor unavailable: {error}"));
                    Task::none()
                }
            };
        }
        Task::none()
    }
}

/// Cloneable handle that carries search broadcast events into an Iced subscription.
#[derive(Clone)]
pub struct SearchEventSource(EventSubscription);

/// Cloneable handle that carries tray/lifecycle commands into an Iced subscription.
#[derive(Clone)]
pub struct UiCommandSource(UiCommandSubscription);

impl SearchEventSource {
    /// Wraps a broadcast receiver for use by a launcher instance.
    #[must_use]
    pub fn new(receiver: broadcast::Receiver<SearchEvent>) -> Self {
        Self(EventSubscription {
            id: NEXT_SUBSCRIPTION_ID.fetch_add(1, Ordering::Relaxed),
            receiver: Arc::new(Mutex::new(receiver)),
        })
    }
}

impl UiCommandSource {
    /// Wraps a command receiver for use by a launcher instance.
    #[must_use]
    pub fn new(receiver: mpsc::UnboundedReceiver<UiCommand>) -> Self {
        Self(UiCommandSubscription {
            id: NEXT_SUBSCRIPTION_ID.fetch_add(1, Ordering::Relaxed),
            receiver: Arc::new(Mutex::new(receiver)),
        })
    }
}

/// Runs the Iced launcher in a centered, borderless, transparent, topmost window.
///
/// The application should drain the query and execution channels on its async
/// runtime, forwarding query requests to `SearchService::submit_query`.
///
/// # Errors
/// Returns an error if Iced cannot create or run the native launcher window.
#[allow(clippy::too_many_arguments)]
pub fn run(
    query_sender: mpsc::UnboundedSender<SearchRequest>,
    execute_sender: mpsc::UnboundedSender<AppEntry>,
    search_events: broadcast::Receiver<SearchEvent>,
    ui_commands: mpsc::UnboundedReceiver<UiCommand>,
    auto_start_sender: mpsc::UnboundedSender<bool>,
    max_results: usize,
    auto_start: bool,
    theme_name: ThemeName,
) -> iced::Result {
    let search_events = SearchEventSource::new(search_events);
    let ui_commands = UiCommandSource::new(ui_commands);
    iced::application(
        move || {
            let state = LauncherState::new(
                query_sender.clone(),
                execute_sender.clone(),
                search_events.clone(),
                ui_commands.clone(),
                auto_start_sender.clone(),
                max_results,
                auto_start,
                theme_name,
            );
            (state, responsive_window_task())
        },
        |state: &mut LauncherState, message| state.update(message),
        view,
    )
    .subscription(subscription)
    .theme(|state: &LauncherState| {
        if state.theme == Theme::LIGHT {
            IcedTheme::Light
        } else {
            IcedTheme::Dark
        }
    })
    .style(
        |state: &LauncherState, _theme: &IcedTheme| iced::theme::Style {
            background_color: Color::TRANSPARENT,
            text_color: state.theme.foreground,
        },
    )
    .window(window::Settings {
        size: iced::Size::new(style::WINDOW_WIDTH, style::INITIAL_WINDOW_HEIGHT),
        decorations: false,
        transparent: true,
        resizable: false,
        minimizable: false,
        closeable: false,
        level: window::Level::AlwaysOnTop,
        min_size: None,
        max_size: Some(iced::Size::new(
            style::WINDOW_WIDTH,
            style::MAX_WINDOW_HEIGHT,
        )),
        position: window::Position::SpecificWith(centered_position),
        exit_on_close_request: false,
        ..window::Settings::default()
    })
    .run()
}

fn responsive_window_task() -> Task<Message> {
    window::latest().then(|id| {
        id.map_or_else(
            || {
                eprintln!("Unable to adapt launcher width: no active window was found.");
                Task::none()
            },
            |id| {
                Task::batch([
                    focus_search_input(),
                    window::monitor_size(id)
                        .map(move |monitor_size| Message::MonitorSizeReceived(id, monitor_size)),
                    window::raw_id::<Message>(id).map(Message::NativeWindowReady),
                ])
            },
        )
    })
}

fn focus_search_input() -> Task<Message> {
    iced::widget::operation::focus(iced::widget::Id::new(SEARCH_INPUT_ID))
}

fn centered_position(window_size: iced::Size, monitor_size: iced::Size) -> iced::Point {
    let (x, y) = platform::centered_window_origin(
        (window_size.width, window_size.height),
        (monitor_size.width, monitor_size.height),
    );
    iced::Point::new(x, y)
}

/// Pure launcher view.
pub fn view(state: &LauncherState) -> Element<'_, Message> {
    if !state.is_visible {
        return container(text("")).width(Fill).height(Fill).into();
    }
    if state.settings_open {
        return settings_view(state);
    }

    let search_bar = row![
        container(text(style::MAGNIFIER).size(style::SEARCH_ICON_SIZE))
            .center_x(style::SEARCH_ICON_SIZE)
            .center_y(style::SEARCH_CONTROL_HEIGHT),
        text_input(style::SEARCH_PLACEHOLDER, &state.query)
            .id(iced::widget::Id::new(SEARCH_INPUT_ID))
            .on_input(Message::QueryChanged)
            .size(style::SEARCH_TEXT_SIZE)
            .padding(style::SEARCH_PADDING)
            .width(Fill),
        button(
            container(text(style::CLEAR_GLYPH).size(style::CLEAR_ICON_SIZE))
                .center_x(Fill)
                .center_y(Fill)
        )
        .on_press(Message::ClearQuery)
        .width(style::CLEAR_BUTTON_SIZE)
        .height(style::CLEAR_BUTTON_SIZE)
        .padding(0)
        .style(move |_theme, status| {
            let background = match status {
                button::Status::Hovered | button::Status::Pressed => {
                    Some(state.theme.selection.into())
                }
                button::Status::Active | button::Status::Disabled => None,
            };
            button::Style {
                background,
                text_color: state.theme.foreground,
                border: iced::Border::default().rounded(style::CORNER_RADIUS),
                ..button::Style::default()
            }
        }),
    ]
    .spacing(style::ROW_SPACING)
    .align_y(Alignment::Center);

    let results = results_list(state);

    let status = row![
        text(state.search_error.as_deref().map_or_else(
            || format!("{} results", state.total_results),
            std::borrow::ToOwned::to_owned,
        ))
        .size(style::STATUS_TEXT_SIZE)
        .color(
            state
                .search_error
                .as_ref()
                .map_or(state.theme.foreground, |_| { state.theme.highlight })
        ),
        button(text(style::SETTINGS_BUTTON))
            .padding(style::BUTTON_PADDING)
            .on_press(Message::OpenSettings),
        text(format!("{} μs", state.elapsed_us)).size(style::STATUS_TEXT_SIZE),
    ]
    .spacing(style::STATUS_SPACING)
    .align_y(Alignment::Center);

    container(
        column![search_bar, results, status]
            .spacing(style::SECTION_SPACING)
            .padding(style::PANEL_PADDING)
            .width(Fill),
    )
    .width(Fill)
    .style(move |_theme| iced::widget::container::Style {
        background: Some(state.theme.background.into()),
        text_color: Some(state.theme.foreground),
        border: iced::Border::default().rounded(style::CORNER_RADIUS),
        shadow: iced::Shadow {
            color: style::SHADOW_COLOR,
            offset: iced::Vector::new(style::SHADOW_OFFSET, style::SHADOW_OFFSET),
            blur_radius: style::SHADOW_BLUR,
        },
        ..iced::widget::container::Style::default()
    })
    .into()
}

fn results_list(state: &LauncherState) -> Element<'_, Message> {
    let mut result_rows = column![].spacing(style::RESULT_SPACING).width(Fill);
    for (index, scored) in state.results.iter().take(state.max_results).enumerate() {
        let selected = index == state.selected_index;
        let entry = &scored.entry;
        let icon_path = entry
            .icon_path
            .clone()
            .unwrap_or_else(|| entry.executable_path.clone());
        let icon: Element<'_, Message> = state.icons.get(&icon_path).map_or_else(
            || {
                text(style::APP_ICON)
                    .size(style::ICON_SIZE)
                    .width(style::ICON_COLUMN_WIDTH)
                    .into()
            },
            |image| {
                iced::widget::image(iced::widget::image::Handle::from_rgba(
                    image.width,
                    image.height,
                    image.rgba.clone(),
                ))
                .width(style::ICON_SIZE)
                .height(style::ICON_SIZE)
                .into()
            },
        );
        let row_contents = row![
            container(icon).width(style::ICON_COLUMN_WIDTH),
            text(&entry.name)
                .size(style::RESULT_TEXT_SIZE)
                .font(iced::Font {
                    weight: iced::font::Weight::Bold,
                    ..iced::Font::default()
                })
                .color(if scored.match_positions.is_empty() {
                    state.theme.foreground
                } else {
                    state.theme.highlight
                })
                .width(Fill),
            text(source_badge(entry.source))
                .size(style::BADGE_TEXT_SIZE)
                .color(state.theme.accent),
        ]
        .spacing(style::ROW_SPACING)
        .align_y(Alignment::Center);
        result_rows = result_rows.push(
            button(row_contents)
                .on_press(Message::SelectResult(index))
                .width(Fill)
                .padding(style::RESULT_ROW_PADDING)
                .style(move |_theme, status| {
                    let background = if selected || status == button::Status::Hovered {
                        state.theme.selection
                    } else {
                        Color::TRANSPARENT
                    };
                    button::Style {
                        background: Some(background.into()),
                        text_color: state.theme.foreground,
                        border: iced::Border::default().rounded(style::CORNER_RADIUS),
                        ..button::Style::default()
                    }
                }),
        );
    }
    scrollable(result_rows)
        .height(Length::Shrink)
        .width(Fill)
        .into()
}

fn settings_view(state: &LauncherState) -> Element<'_, Message> {
    let mut content = column![
        row![
            text(style::SETTINGS_TITLE).size(style::SETTINGS_TITLE_SIZE),
            iced::widget::Space::new().width(Fill),
            button(text(style::SETTINGS_CLOSE)).on_press(Message::CloseSettings),
        ]
        .align_y(Alignment::Center),
        checkbox(state.auto_start)
            .label(style::AUTO_START_LABEL)
            .on_toggle(Message::AutoStartChanged),
    ];
    if let Some(error) = state.search_error.as_deref() {
        content = content.push(
            text(error)
                .size(style::STATUS_TEXT_SIZE)
                .color(state.theme.highlight),
        );
    }

    container(
        content
            .spacing(style::SECTION_SPACING)
            .padding(style::PANEL_PADDING)
            .width(Fill),
    )
    .width(Fill)
    .height(Fill)
    .style(move |_theme| iced::widget::container::Style {
        background: Some(state.theme.background.into()),
        text_color: Some(state.theme.foreground),
        border: iced::Border::default().rounded(style::CORNER_RADIUS),
        shadow: iced::Shadow {
            color: style::SHADOW_COLOR,
            offset: iced::Vector::new(style::SHADOW_OFFSET, style::SHADOW_OFFSET),
            blur_radius: style::SHADOW_BLUR,
        },
        ..iced::widget::container::Style::default()
    })
    .into()
}

const fn source_badge(source: atalho_core::AppSource) -> &'static str {
    match source {
        atalho_core::AppSource::StartMenu => "START",
        atalho_core::AppSource::Path => "PATH",
        atalho_core::AppSource::Desktop => "DESKTOP",
        atalho_core::AppSource::UserPinned => "PINNED",
    }
}

fn subscription(state: &LauncherState) -> Subscription<Message> {
    Subscription::batch([
        event::listen_with(keyboard_message),
        Subscription::run_with(state.search_events.0.clone(), search_event_stream),
        Subscription::run_with(state.ui_commands.0.clone(), ui_command_stream),
    ])
}

fn keyboard_message(event: Event, status: event::Status, _window: window::Id) -> Option<Message> {
    if status == event::Status::Captured {
        return None;
    }
    let Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. }) = event else {
        return None;
    };
    map_key(key, modifiers)
}

fn map_key(key: Key, modifiers: Modifiers) -> Option<Message> {
    if modifiers.control() {
        if let Key::Character(character) = key
            && let Some(number) = character.as_str().parse::<usize>().ok()
            && (1..=9).contains(&number)
        {
            return Some(Message::ExecuteResult(number - 1));
        }
        return None;
    }
    match key {
        Key::Named(keyboard::key::Named::ArrowUp) => Some(Message::SelectionUp),
        Key::Named(keyboard::key::Named::ArrowDown) => Some(Message::SelectionDown),
        Key::Named(keyboard::key::Named::Tab) => {
            if modifiers.shift() {
                Some(Message::FocusPrevious)
            } else {
                Some(Message::FocusNext)
            }
        }
        Key::Named(keyboard::key::Named::Enter) => Some(Message::ExecuteSelected),
        Key::Named(keyboard::key::Named::Escape) => Some(Message::ToggleVisibility),
        _ => None,
    }
}

#[derive(Clone)]
struct EventSubscription {
    id: u64,
    receiver: Arc<Mutex<broadcast::Receiver<SearchEvent>>>,
}

#[derive(Clone)]
struct UiCommandSubscription {
    id: u64,
    receiver: Arc<Mutex<mpsc::UnboundedReceiver<UiCommand>>>,
}

impl PartialEq for EventSubscription {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for EventSubscription {}

impl PartialEq for UiCommandSubscription {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for UiCommandSubscription {}

impl Hash for EventSubscription {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl Hash for UiCommandSubscription {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

fn search_event_stream(
    subscription: &EventSubscription,
) -> impl iced::futures::Stream<Item = Message> + 'static + use<> {
    let receiver = Arc::clone(&subscription.receiver);
    iced::stream::channel(style::EVENT_CHANNEL_CAPACITY, async move |mut output| {
        loop {
            let event = receiver.lock().await.recv().await;
            match event {
                Ok(SearchEvent::Results(response)) => {
                    let message = Message::ResultsReceived(
                        response.results,
                        response.total,
                        response.elapsed_us,
                    );
                    if output.send(message).await.is_err() {
                        break;
                    }
                }
                Ok(SearchEvent::Loading) => {
                    if output.send(Message::SearchLoading).await.is_err() {
                        break;
                    }
                }
                Ok(SearchEvent::Error(error)) => {
                    if output
                        .send(Message::SearchFailed(error.to_string()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

fn ui_command_stream(
    subscription: &UiCommandSubscription,
) -> impl iced::futures::Stream<Item = Message> + 'static + use<> {
    let receiver = Arc::clone(&subscription.receiver);
    iced::stream::channel(style::EVENT_CHANNEL_CAPACITY, async move |mut output| {
        loop {
            let command = receiver.lock().await.recv().await;
            let Some(command) = command else {
                break;
            };
            if output.send(Message::UiCommand(command)).await.is_err() {
                break;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use atalho_core::{AppSource, ScoredMatch, ThemeName};

    fn state() -> LauncherState {
        let (query_sender, _) = mpsc::unbounded_channel();
        let (execute_sender, _) = mpsc::unbounded_channel();
        let (event_sender, event_receiver) = broadcast::channel(4);
        drop(event_sender);
        LauncherState::new(
            query_sender,
            execute_sender,
            SearchEventSource::new(event_receiver),
            UiCommandSource::new(mpsc::unbounded_channel().1),
            mpsc::unbounded_channel().0,
            8,
            false,
            ThemeName::Dark,
        )
    }

    #[test]
    fn empty_search_window_fits_search_and_status_controls() {
        let state = state();

        assert!(state.window_height() >= 104.0);
    }

    #[test]
    fn query_update_emits_search_request() {
        let (query_sender, mut query_receiver) = mpsc::unbounded_channel();
        let (execute_sender, _) = mpsc::unbounded_channel();
        let (_, ui_command_receiver) = mpsc::unbounded_channel();
        let (auto_start_sender, _) = mpsc::unbounded_channel();
        let (event_sender, event_receiver) = broadcast::channel(4);
        let mut state = LauncherState::new(
            query_sender,
            execute_sender,
            SearchEventSource::new(event_receiver),
            UiCommandSource::new(ui_command_receiver),
            auto_start_sender,
            8,
            false,
            ThemeName::Dark,
        );

        let _task = state.update(Message::QueryChanged("calc".to_owned()));

        assert_eq!(
            query_receiver.try_recv().ok(),
            Some(SearchRequest::new("calc", 8))
        );
        drop(event_sender);
    }

    #[test]
    fn view_builds_with_results_and_keyboard_navigation_wraps() {
        let mut state = state();
        state.results = vec![
            ScoredMatch::new(
                AppEntry::new("First", "first.exe", AppSource::StartMenu),
                20,
                vec![0],
            ),
            ScoredMatch::new(
                AppEntry::new("Second", "second.exe", AppSource::Path),
                10,
                Vec::new(),
            ),
        ];
        let element = view(&state);
        drop(element);

        let _task = state.update(Message::SelectionUp);
        assert_eq!(state.selected_index, 1);
        let _task = state.update(Message::SelectionDown);
        assert_eq!(state.selected_index, 0);
    }

    #[test]
    fn executing_result_hides_launcher_after_dispatch() {
        let (execute_sender, mut execute_receiver) = mpsc::unbounded_channel();
        let (query_sender, _) = mpsc::unbounded_channel();
        let (event_sender, event_receiver) = broadcast::channel(4);
        let mut state = LauncherState::new(
            query_sender,
            execute_sender,
            SearchEventSource::new(event_receiver),
            UiCommandSource::new(mpsc::unbounded_channel().1),
            mpsc::unbounded_channel().0,
            8,
            false,
            ThemeName::Dark,
        );
        state.results = vec![ScoredMatch::new(
            AppEntry::new("Editor", "editor.exe", AppSource::StartMenu),
            10,
            Vec::new(),
        )];

        let _task = state.update(Message::ExecuteSelected);

        assert!(!state.is_visible);
        assert_eq!(
            execute_receiver.try_recv().ok().map(|entry| entry.name),
            Some("Editor".to_owned())
        );
        drop(event_sender);
    }

    #[test]
    fn result_navigation_and_execution_are_ignored_while_settings_are_open() {
        let (execute_sender, mut execute_receiver) = mpsc::unbounded_channel();
        let (query_sender, _) = mpsc::unbounded_channel();
        let (event_sender, event_receiver) = broadcast::channel(4);
        let mut state = LauncherState::new(
            query_sender,
            execute_sender,
            SearchEventSource::new(event_receiver),
            UiCommandSource::new(mpsc::unbounded_channel().1),
            mpsc::unbounded_channel().0,
            8,
            false,
            ThemeName::Dark,
        );
        state.results = vec![
            ScoredMatch::new(
                AppEntry::new("First", "first.exe", AppSource::StartMenu),
                20,
                Vec::new(),
            ),
            ScoredMatch::new(
                AppEntry::new("Second", "second.exe", AppSource::Path),
                10,
                Vec::new(),
            ),
        ];
        state.selected_index = 1;
        state.settings_open = true;

        let _task = state.update(Message::SelectionUp);
        assert_eq!(state.selected_index, 1);
        let _task = state.update(Message::SelectionDown);
        assert_eq!(state.selected_index, 1);
        let _task = state.update(Message::ExecuteSelected);
        let _task = state.update(Message::ExecuteResult(0));

        assert!(state.is_visible);
        assert_eq!(state.selected_index, 1);
        assert!(execute_receiver.try_recv().is_err());
        drop(event_sender);
    }

    #[test]
    fn failed_execution_dispatch_keeps_launcher_visible() {
        let (execute_sender, execute_receiver) = mpsc::unbounded_channel();
        drop(execute_receiver);
        let (query_sender, _) = mpsc::unbounded_channel();
        let (event_sender, event_receiver) = broadcast::channel(4);
        let mut state = LauncherState::new(
            query_sender,
            execute_sender,
            SearchEventSource::new(event_receiver),
            UiCommandSource::new(mpsc::unbounded_channel().1),
            mpsc::unbounded_channel().0,
            8,
            false,
            ThemeName::Dark,
        );
        state.results = vec![ScoredMatch::new(
            AppEntry::new("Editor", "editor.exe", AppSource::StartMenu),
            10,
            Vec::new(),
        )];

        let _task = state.update(Message::ExecuteSelected);

        assert!(state.is_visible);
        assert!(state.search_error.is_some());
        drop(event_sender);
    }

    #[test]
    fn ctrl_digit_selects_requested_result_and_execute_message_is_distinct() {
        let mapped = map_key(Key::Character("3".into()), Modifiers::CTRL);
        assert_eq!(mapped, Some(Message::ExecuteResult(2)));
        assert_eq!(
            map_key(
                Key::Named(keyboard::key::Named::Enter),
                Modifiers::default()
            ),
            Some(Message::ExecuteSelected)
        );
    }

    #[test]
    fn tab_moves_widget_focus_instead_of_result_selection() {
        assert_eq!(
            map_key(Key::Named(keyboard::key::Named::Tab), Modifiers::default()),
            Some(Message::FocusNext)
        );
        assert_eq!(
            map_key(Key::Named(keyboard::key::Named::Tab), Modifiers::SHIFT),
            Some(Message::FocusPrevious)
        );
        assert_eq!(
            map_key(
                Key::Named(keyboard::key::Named::ArrowDown),
                Modifiers::default()
            ),
            Some(Message::SelectionDown)
        );
    }

    #[test]
    fn captured_keyboard_events_are_ignored() {
        let key = Key::Named(keyboard::key::Named::ArrowDown);
        let event = Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::ArrowDown),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::default(),
            text: None,
            repeat: false,
        });

        assert_eq!(
            keyboard_message(event, event::Status::Captured, window::Id::unique()),
            None
        );
    }

    #[test]
    fn auto_start_setting_emits_update_and_updates_view_state() {
        let (auto_start_sender, mut auto_start_receiver) = mpsc::unbounded_channel();
        let (query_sender, _) = mpsc::unbounded_channel();
        let (execute_sender, _) = mpsc::unbounded_channel();
        let (event_sender, event_receiver) = broadcast::channel(4);
        let mut state = LauncherState::new(
            query_sender,
            execute_sender,
            SearchEventSource::new(event_receiver),
            UiCommandSource::new(mpsc::unbounded_channel().1),
            auto_start_sender,
            8,
            false,
            ThemeName::Dark,
        );

        let _task = state.update(Message::AutoStartChanged(true));

        assert!(state.auto_start);
        assert_eq!(auto_start_receiver.try_recv().ok(), Some(true));
        state.settings_open = true;
        drop(view(&state));
        drop(event_sender);
    }
}
