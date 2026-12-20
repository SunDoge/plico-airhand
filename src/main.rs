#![cfg_attr(windows, windows_subsystem = "windows")]

use plico::{SvgAsset, Track};
use plico_desktop::{EffectPayload, EffectQueue};
#[derive(Debug, PartialEq)]
enum HostAction {
    Window(WindowCommand),
    SetClipboard(String),
}

use plico_desktop::desktop::{
    DesktopClient, DesktopEvent, DesktopOptions, MenuAction, TrayImage, TrayItem, integration,
};
use plico_desktop::{AppActivation, SingleInstance, SingleInstanceOutcome, WindowCommand};
use plico_renderer::Widget;
use plico_tree::prelude::*;

mod i18n;

macro_rules! tr {
    ($lang:expr, $zh:expr, $en:expr) => {
        if crate::i18n::is_zh($lang) { $zh } else { $en }
    };
}

mod appearance;
mod audio;
mod avsync;
mod host;
#[cfg(any(target_os = "macos", test))]
mod macos_uninstall;
mod microphone;
mod native_cursor;
mod remote;
mod terminal;
mod video_decoder;

use airhand_lib::native_frontend::Device;
use airhand_link::Problem;
use airhand_proto::session::{
    Codec, DisplayInfo, MicState, Platform, QualitySettings, SystemAction,
};
use appearance::Appearance;
use host::{HostBackend, HostServerState, HostSnapshot};
use i18n::Lang;
use remote::{
    ControllerHub, EnhanceLevel, RemoteBackend, RemoteConnectOptions, RemoteNoticeState,
    RemotePhase, RemoteSnapshot, RemoteSurfaceSelector, SwitchingRemoteSurface, ViewMode,
    problem_waits_for_server,
};

const APP_NAME: &str = if cfg!(windows) {
    "PlicoAirhand"
} else {
    "Airhand"
};
#[cfg(windows)]
static LOGO: SvgAsset = plico::svg_asset!("../assets/plico-airhand.svg");
#[cfg(not(windows))]
static LOGO: SvgAsset = plico::svg_asset!("../assets/icon.svg");

// Airhand client/src/components/Icons.tsx at 5bbca7b. See assets/airhand-icons.LICENSE.
static RENAME_ICON: SvgAsset = plico::svg_asset!("../assets/rename.svg");
static REMOVE_ICON: SvgAsset = plico::svg_asset!("../assets/remove.svg");
static SAVE_ICON: SvgAsset = plico::svg_asset!("../assets/save.svg");
static CANCEL_ICON: SvgAsset = plico::svg_asset!("../assets/cancel.svg");
static SETTINGS_ICON: SvgAsset = plico::svg_asset!("../assets/settings.svg");
static TERMINAL_ICON: SvgAsset = plico::svg_asset!("../assets/terminal.svg");

const TOP_REVEAL_REGION: f64 = 80.;
const TAB_DRAG_THRESHOLD: f64 = 36.;
const BACKGROUND_ARG: &str = "--background";
const COPY_FEEDBACK_DURATION: std::time::Duration = std::time::Duration::from_millis(1_500);

fn activation_requests_background(activation: &AppActivation) -> bool {
    activation
        .args
        .iter()
        .any(|argument| argument == BACKGROUND_ARG)
}

fn apply_initial_activation(app: &mut Application, activation: &AppActivation) {
    if activation_requests_background(activation) {
        app.pending_host_actions
            .push_back(HostAction::Window(WindowCommand::Close));
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum AppMode {
    #[default]
    Host,
    Controller,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Quality {
    Saver,
    #[default]
    Balanced,
    Smooth,
    Hd,
    Native,
}

impl Quality {
    fn label(self, lang: Lang) -> &'static str {
        match self {
            Self::Saver => tr!(lang, "省流", "Data saver"),
            Self::Balanced => tr!(lang, "均衡", "Balanced"),
            Self::Smooth => tr!(lang, "流畅", "Smooth"),
            Self::Hd => tr!(lang, "高清", "HD"),
            Self::Native => tr!(lang, "原画", "Native"),
        }
    }

    fn description(self, lang: Lang) -> &'static str {
        match self {
            Self::Saver => tr!(
                lang,
                "720p · 24fps · 1.2 Mbps，适合移动网络",
                "720p · 24fps · 1.2 Mbps, for mobile networks"
            ),
            Self::Balanced => tr!(
                lang,
                "1080p · 30fps · 4 Mbps，办公首选",
                "1080p · 30fps · 4 Mbps, best for office work"
            ),
            Self::Smooth => tr!(
                lang,
                "1080p · 60fps · 8 Mbps，滚动与动画更顺滑",
                "1080p · 60fps · 8 Mbps, smoother scrolling and animation"
            ),
            Self::Hd => tr!(
                lang,
                "1440p · 60fps · 16 Mbps，设计/看图",
                "1440p · 60fps · 16 Mbps, for design and images"
            ),
            Self::Native => tr!(
                lang,
                "原始分辨率 · 60fps · 30 Mbps，局域网",
                "Native resolution · 60fps · 30 Mbps, for LAN"
            ),
        }
    }

    fn settings(self) -> QualitySettings {
        match self {
            Self::Saver => QualitySettings {
                fps: 24,
                bitrate_kbps: 1_200,
                max_short: 720,
                ..Default::default()
            },
            Self::Balanced => QualitySettings::default(),
            Self::Smooth => QualitySettings {
                fps: 60,
                bitrate_kbps: 8_000,
                max_short: 1080,
                ..Default::default()
            },
            Self::Hd => QualitySettings {
                fps: 60,
                bitrate_kbps: 16_000,
                max_short: 1440,
                ..Default::default()
            },
            Self::Native => QualitySettings {
                fps: 60,
                bitrate_kbps: 30_000,
                max_short: 0,
                ..Default::default()
            },
        }
    }

    fn apply(self, current: QualitySettings) -> QualitySettings {
        QualitySettings {
            codec: current.codec,
            draw_cursor: current.draw_cursor,
            ..self.settings()
        }
    }

    fn from_settings(settings: &QualitySettings) -> Option<Self> {
        [
            Self::Saver,
            Self::Balanced,
            Self::Smooth,
            Self::Hd,
            Self::Native,
        ]
        .into_iter()
        .find(|preset| {
            let candidate = preset.settings();
            candidate.fps == settings.fps
                && candidate.bitrate_kbps == settings.bitrate_kbps
                && candidate.max_short == settings.max_short
        })
    }
}

fn preferred_quality_settings() -> QualitySettings {
    QualitySettings {
        codec: video_decoder::supported_codecs()
            .into_iter()
            .next()
            .unwrap_or(Codec::H264),
        ..Default::default()
    }
}

fn codec_label(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "H.264",
        Codec::H265 => "H.265 / HEVC",
        Codec::AV1 => "AV1",
        Codec::AV1High => "AV1 High (4:4:4)",
        Codec::Unknown(_) => "—",
    }
}

fn quality_summary(settings: &QualitySettings, lang: Lang) -> String {
    let description = Quality::from_settings(settings).map_or_else(
        || {
            let resolution = if settings.max_short == 0 {
                tr!(lang, "原始分辨率", "Native resolution").to_owned()
            } else {
                format!("{}p", settings.max_short)
            };
            format!(
                "{resolution} · {}fps · {}",
                settings.fps,
                format_bitrate(settings.bitrate_kbps as f32)
            )
        },
        |quality| quality.description(lang).to_owned(),
    );
    tr!(
        lang,
        format!("{description} · 优先使用 {}", codec_label(settings.codec)),
        format!("{description} · Prefers {}", codec_label(settings.codec))
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SessionState {
    #[default]
    Idle,
    Connecting,
    Connected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectIntent {
    Start,
    Busy(BusyReason),
    Retry,
    Pair,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BusyReason {
    Server,
    Approval,
    Remote,
    Reconnecting,
    Connecting,
}

impl ConnectIntent {
    fn label(self, lang: Lang) -> &'static str {
        match self {
            Self::Start => tr!(lang, "开始连接", "Connect"),
            Self::Busy(reason) => reason.label(lang),
            Self::Retry => tr!(lang, "重试连接", "Retry"),
            Self::Pair => tr!(lang, "配对并连接", "Pair and connect"),
        }
    }
}

impl BusyReason {
    fn label(self, lang: Lang) -> &'static str {
        match self {
            Self::Server => tr!(lang, "等待中转服务器", "Waiting for server"),
            Self::Approval => tr!(lang, "等待对方同意", "Waiting for approval"),
            Self::Remote => tr!(lang, "等待对方上线", "Waiting for remote computer"),
            Self::Reconnecting => tr!(lang, "正在自动重连", "Reconnecting"),
            Self::Connecting => tr!(lang, "正在连接", "Connecting"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RemoteShortcut {
    zh: &'static str,
    en: &'static str,
    keys: &'static [&'static str],
}

impl RemoteShortcut {
    fn label(self, lang: Lang) -> &'static str {
        tr!(lang, self.zh, self.en)
    }
}

const WINDOWS_SHORTCUTS: &[RemoteShortcut] = &[
    RemoteShortcut {
        zh: "Win 开始",
        en: "Start menu",
        keys: &["MetaLeft"],
    },
    RemoteShortcut {
        zh: "Alt + Tab",
        en: "Switch apps",
        keys: &["AltLeft", "Tab"],
    },
    RemoteShortcut {
        zh: "Win + D 桌面",
        en: "Show desktop",
        keys: &["MetaLeft", "KeyD"],
    },
    RemoteShortcut {
        zh: "Win + E 文件",
        en: "File Explorer",
        keys: &["MetaLeft", "KeyE"],
    },
    RemoteShortcut {
        zh: "Win + R 运行",
        en: "Run",
        keys: &["MetaLeft", "KeyR"],
    },
    RemoteShortcut {
        zh: "任务管理器",
        en: "Task Manager",
        keys: &["ControlLeft", "ShiftLeft", "Escape"],
    },
    RemoteShortcut {
        zh: "Alt + F4",
        en: "Close window",
        keys: &["AltLeft", "F4"],
    },
    RemoteShortcut {
        zh: "PrintScreen",
        en: "Screenshot",
        keys: &["PrintScreen"],
    },
];

const LINUX_SHORTCUTS: &[RemoteShortcut] = &[
    RemoteShortcut {
        zh: "Super 菜单",
        en: "Activities / app menu",
        keys: &["MetaLeft"],
    },
    RemoteShortcut {
        zh: "Alt + Tab",
        en: "Switch apps",
        keys: &["AltLeft", "Tab"],
    },
    RemoteShortcut {
        zh: "Super + D 桌面",
        en: "Show desktop",
        keys: &["MetaLeft", "KeyD"],
    },
    RemoteShortcut {
        zh: "Ctrl + Alt + T",
        en: "Terminal",
        keys: &["ControlLeft", "AltLeft", "KeyT"],
    },
    RemoteShortcut {
        zh: "Alt + F2",
        en: "Run command",
        keys: &["AltLeft", "F2"],
    },
    RemoteShortcut {
        zh: "Super + L 锁屏",
        en: "Lock screen",
        keys: &["MetaLeft", "KeyL"],
    },
    RemoteShortcut {
        zh: "Alt + F4",
        en: "Close window",
        keys: &["AltLeft", "F4"],
    },
    RemoteShortcut {
        zh: "PrintScreen",
        en: "Screenshot",
        keys: &["PrintScreen"],
    },
];

const MAC_SHORTCUTS: &[RemoteShortcut] = &[
    RemoteShortcut {
        zh: "Command + Tab",
        en: "Switch apps",
        keys: &["MetaLeft", "Tab"],
    },
    RemoteShortcut {
        zh: "Command + 空格",
        en: "Spotlight",
        keys: &["MetaLeft", "Space"],
    },
    RemoteShortcut {
        zh: "Control + ↑",
        en: "Mission Control",
        keys: &["ControlLeft", "ArrowUp"],
    },
    RemoteShortcut {
        zh: "强制退出",
        en: "Force Quit",
        keys: &["MetaLeft", "AltLeft", "Escape"],
    },
    RemoteShortcut {
        zh: "Command + Q",
        en: "Quit app",
        keys: &["MetaLeft", "KeyQ"],
    },
    RemoteShortcut {
        zh: "锁定屏幕",
        en: "Lock screen",
        keys: &["ControlLeft", "MetaLeft", "KeyQ"],
    },
    RemoteShortcut {
        zh: "Command + Shift + 5",
        en: "Screenshot",
        keys: &["MetaLeft", "ShiftLeft", "Digit5"],
    },
];

fn shortcuts_for(platform: Option<Platform>, os: &str) -> &'static [RemoteShortcut] {
    match platform {
        Some(Platform::Windows) => WINDOWS_SHORTCUTS,
        Some(Platform::Mac) => MAC_SHORTCUTS,
        Some(Platform::Linux | Platform::Android | Platform::Ios | Platform::Unknown(_)) => {
            LINUX_SHORTCUTS
        }
        None if os.is_empty() || os.to_ascii_lowercase().contains("windows") => WINDOWS_SHORTCUTS,
        None if os.to_ascii_lowercase().starts_with("macos") => MAC_SHORTCUTS,
        None => LINUX_SHORTCUTS,
    }
}

fn system_action_label(action: SystemAction, lang: Lang) -> &'static str {
    match action {
        SystemAction::Back => tr!(lang, "返回", "Back"),
        SystemAction::Home => tr!(lang, "主页", "Home"),
        SystemAction::Recents => tr!(lang, "最近任务", "Recent apps"),
        SystemAction::Notifications => tr!(lang, "通知栏", "Notifications"),
        SystemAction::QuickSettings => tr!(lang, "快捷设置", "Quick settings"),
        SystemAction::Screenshot => tr!(lang, "截屏", "Screenshot"),
        SystemAction::LockScreen => tr!(lang, "锁屏", "Lock screen"),
        SystemAction::PowerMenu => tr!(lang, "电源菜单", "Power menu"),
        SystemAction::VolumeUp => tr!(lang, "音量 +", "Volume +"),
        SystemAction::VolumeDown => tr!(lang, "音量 −", "Volume −"),
        SystemAction::Unknown(_) => tr!(lang, "未知操作", "Unknown action"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShortcutCommand {
    Combo(&'static [&'static str]),
    System(SystemAction),
}

struct RemovedDevice {
    device: Device,
    expires_at: std::time::Instant,
}

#[derive(Clone, Copy, Debug)]
struct MouseLockHint {
    tab_id: u64,
    expires_at: std::time::Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostCopyKind {
    ControlCode,
    PairingCode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostDestructiveAction {
    NewControlCode,
    ForgetPaired,
}

type ActivationWake = std::sync::Arc<std::sync::Mutex<Option<plico_renderer::WakeCallback>>>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct AppDetails {
    version: String,
    server: String,
    pinned: bool,
    hostname: String,
    config_path: Option<String>,
    lang: Lang,
}

impl Default for AppDetails {
    fn default() -> Self {
        Self {
            version: String::new(),
            server: String::new(),
            pinned: false,
            hostname: String::new(),
            config_path: None,
            lang: Lang::Zh,
        }
    }
}

impl From<airhand_lib::native_frontend::AppInfo> for AppDetails {
    fn from(info: airhand_lib::native_frontend::AppInfo) -> Self {
        Self {
            version: info.version.into(),
            server: info.server,
            pinned: info.pinned,
            hostname: info.hostname,
            config_path: info.config_path,
            lang: info.lang,
        }
    }
}

struct Application {
    surface: Option<std::rc::Rc<std::cell::RefCell<terminal::Surface>>>,
    effects: EffectQueue,
    mode: AppMode,
    code: String,
    pairing: String,
    quality: QualitySettings,
    session: SessionState,
    remote: RemoteSnapshot,
    host: HostSnapshot,
    saved_devices: Vec<Device>,
    device_query: String,
    editing_device: Option<String>,
    device_name_buffer: String,
    select_device_name: bool,
    device_rename_had_focus: bool,
    removed_device: Option<RemovedDevice>,
    device_error: Option<String>,
    ui_wake: plico_renderer::WakeCallback,
    remembered_session: Option<RememberedSession>,
    retry_at: Option<std::time::Instant>,
    retry_count: u32,
    retry_signal_seen: u64,
    clipboard_sync: bool,
    audio_enabled: bool,
    mic_enabled: bool,
    av_sync_enabled: bool,
    view_mode: ViewMode,
    enhance: EnhanceLevel,
    enhance_error: Option<String>,
    local_cursor: bool,
    local_cursor_error: Option<String>,
    host_copy_feedback: Option<(HostCopyKind, std::time::Instant)>,
    mouse_lock_hinted_tabs: std::collections::HashSet<u64>,
    mouse_lock_hint: Option<MouseLockHint>,
    remote_focus_epoch: u64,
    quality_open: bool,
    shortcuts_open: bool,
    displays_open: bool,
    clipboard_open: bool,
    audio_open: bool,
    mic_open: bool,
    sessions_open: bool,
    connection_open: bool,
    fullscreen: bool,
    native_fullscreen_seen: bool,
    window_video_hidden: bool,
    to_host_confirm: bool,
    to_host_session_count: usize,
    close_after_host_switch: bool,
    host_command_confirm: bool,
    pending_host_command: Option<HostDestructiveAction>,
    #[cfg(target_os = "macos")]
    uninstall_confirm: bool,
    #[cfg(target_os = "macos")]
    uninstall_done: bool,
    #[cfg(target_os = "macos")]
    uninstall_available: bool,
    #[cfg(target_os = "macos")]
    uninstall_pending: bool,
    #[cfg(target_os = "macos")]
    uninstall_failures: Option<Vec<macos_uninstall::Failure>>,
    #[cfg(target_os = "macos")]
    uninstall_tx: std::sync::mpsc::Sender<Vec<macos_uninstall::Failure>>,
    #[cfg(target_os = "macos")]
    uninstall_rx: std::sync::mpsc::Receiver<Vec<macos_uninstall::Failure>>,
    settings_open: bool,
    appearance: Appearance,
    appearance_save_failed: bool,
    app_menu_open: bool,
    app_menu_shortcuts_open: bool,
    focus_app_menu: bool,
    settings_focus_epoch: u64,
    server_panel_open: bool,
    config_path_copy_expires_at: Option<std::time::Instant>,
    startup_pending: bool,
    startup_error: Option<String>,
    startup_tx:
        std::sync::mpsc::Sender<Result<airhand_lib::native_frontend::StartupStatus, String>>,
    startup_rx:
        std::sync::mpsc::Receiver<Result<airhand_lib::native_frontend::StartupStatus, String>>,
    details: AppDetails,
    desktop: Option<DesktopClient>,
    single_instance: Option<SingleInstance>,
    activation_wake: Option<ActivationWake>,
    tray_available: bool,
    pending_host_actions: std::collections::VecDeque<HostAction>,
    terminal: terminal::Terminal,
    controller_hub: Option<ControllerHub>,
    controller_backend: Option<RemoteBackend>,
    controller_tabs: Vec<ControllerTab>,
    /// Stable user-visible order. Session IDs are identities, not positions.
    tab_order: Vec<u64>,
    closed_tabs: Vec<ClosedTab>,
    active_tab_id: u64,
    next_tab_id: u64,
    surface_selector: Option<RemoteSurfaceSelector>,
    grid_open: bool,
    host_backend: Option<HostBackend>,
}

struct ControllerTab {
    id: u64,
    code: String,
    pairing: String,
    quality: QualitySettings,
    session: SessionState,
    remote: RemoteSnapshot,
    remembered_session: Option<RememberedSession>,
    retry_at: Option<std::time::Instant>,
    retry_count: u32,
    retry_signal_seen: u64,
    clipboard_sync: bool,
    audio_enabled: bool,
    mic_enabled: bool,
    av_sync_enabled: bool,
    view_mode: ViewMode,
    quality_open: bool,
    shortcuts_open: bool,
    displays_open: bool,
    clipboard_open: bool,
    audio_open: bool,
    mic_open: bool,
    connection_open: bool,
    backend: RemoteBackend,
}

/// Lets Airhand reconcile controller state before the desktop extension hides
/// the window for close-to-tray.
struct CloseAwareSurfaceSource {
    inner: TreeSource<Application>,
    widget: std::rc::Rc<std::cell::RefCell<terminal::Surface>>,
    auxiliary_tab_pressed: Option<u64>,
    remote_focus_epoch_seen: u64,
    settings_focus_epoch_seen: u64,
    remote_keyboard_override: bool,
    pointer_at_top: bool,
}

impl CloseAwareSurfaceSource {
    fn new(mut application: Application, surface: SwitchingRemoteSurface) -> Self {
        let remote_focus_epoch_seen = application.remote_focus_epoch;
        let settings_focus_epoch_seen = application.settings_focus_epoch;
        let widget = std::rc::Rc::new(std::cell::RefCell::new(terminal::Surface::new(
            surface,
            application.terminal.clone(),
        )));
        application.surface = Some(widget.clone());
        Self {
            inner: TreeSource::with_clock(application, plico::SystemClock::default()),
            widget,
            auxiliary_tab_pressed: None,
            remote_focus_epoch_seen,
            settings_focus_epoch_seen,
            remote_keyboard_override: false,
            pointer_at_top: false,
        }
    }

    fn sync_settings_focus_request(&mut self) {
        let epoch = self.inner.view().settings_focus_epoch;
        if epoch == self.settings_focus_epoch_seen {
            return;
        }
        let app = self.inner.view();
        let label = if app.focus_app_menu {
            tr!(app.details.lang, "快捷菜单", "Quick menu")
        } else {
            tr!(app.details.lang, "设置", "Settings")
        };
        let Some(target) = self
            .inner
            .semantics()
            .node_by_role(plico_renderer::SemanticRole::Button, label, None)
            .map(|node| node.id)
        else {
            return;
        };
        if plico_renderer::FrameSource::handle_semantic_action(
            &mut self.inner,
            plico_renderer::SemanticAction::Focus { target },
        ) {
            self.settings_focus_epoch_seen = epoch;
        }
    }

    fn sync_remote_focus_request(&mut self) {
        let app = self.inner.view();
        let epoch = app.remote_focus_epoch;
        let eligible = app.can_focus_remote_desktop() && self.widget.borrow().accepts_input();
        if self.remote_keyboard_override && !eligible {
            self.release_remote_keyboard_override();
        }
        if epoch == self.remote_focus_epoch_seen {
            return;
        }
        self.remote_focus_epoch_seen = epoch;
        self.remote_keyboard_override = eligible;
        self.widget.borrow_mut().focus_changed(eligible);
    }

    fn release_remote_keyboard_override(&mut self) {
        if self.remote_keyboard_override {
            self.remote_keyboard_override = false;
            self.widget.borrow_mut().focus_changed(false);
        }
    }

    fn tab_at(&mut self, point: plico_renderer::Point) -> Option<u64> {
        let snapshot = self.inner.semantics();
        snapshot
            .exposed_nodes()
            .into_iter()
            .rev()
            .filter(|node| {
                let [x0, y0, x1, y1] = node.bounds;
                point.x >= f64::from(x0)
                    && point.x < f64::from(x1)
                    && point.y >= f64::from(y0)
                    && point.y < f64::from(y1)
            })
            .find_map(|node| {
                self.inner
                    .view()
                    .controller_tab_id_for_label(node.label.as_deref()?)
            })
    }
}

impl plico_renderer::FrameSource for CloseAwareSurfaceSource {
    fn set_gpu_context(&mut self, context: Option<plico_renderer::GpuContext>) {
        // The remote widget outlives its tree node. After switching to Host it
        // may already be unmounted when Wayland releases the window for the tray.
        if context.is_none() {
            plico_renderer::Widget::set_gpu_context(&mut *self.widget.borrow_mut(), None);
        }
        plico_renderer::FrameSource::set_gpu_context(&mut self.inner, context);
    }

    fn set_multi_click_settings(&mut self, settings: plico_renderer::MultiClickSettings) {
        plico_renderer::FrameSource::set_multi_click_settings(&mut self.inner, settings);
    }

    fn set_wake_callback(&mut self, wake: plico_renderer::WakeCallback) {
        plico_renderer::FrameSource::set_wake_callback(&mut self.inner, wake);
    }

    fn poll_async(&mut self) -> bool {
        plico_renderer::FrameSource::poll_async(&mut self.inner)
    }

    fn take_effect(&mut self) -> Option<plico_renderer::EffectRequest> {
        plico_renderer::FrameSource::take_effect(&mut self.inner)
    }

    fn complete_effect(&mut self, completion: plico_renderer::EffectCompletion) {
        plico_renderer::FrameSource::complete_effect(&mut self.inner, completion);
    }

    fn prepare_for_event(
        &mut self,
        text: &mut plico_renderer::TextContext,
    ) -> Result<(), plico_renderer::FrameSourceError> {
        plico_renderer::FrameSource::prepare_for_event(&mut self.inner, text)
    }

    fn render_frame(
        &mut self,
        scene: &mut plico_renderer::Scene,
        text: &mut plico_renderer::TextContext,
        size: (u32, u32),
        scale: f64,
    ) -> Result<(usize, f64, f64), plico_renderer::FrameSourceError> {
        self.render_logical_frame(scene, text, (size.0 as f32, size.1 as f32), scale)
    }
    fn render_logical_frame(
        &mut self,
        scene: &mut plico_renderer::Scene,
        text: &mut plico_renderer::TextContext,
        size: (f32, f32),
        scale: f64,
    ) -> Result<(usize, f64, f64), plico_renderer::FrameSourceError> {
        let result = plico_renderer::FrameSource::render_logical_frame(
            &mut self.inner,
            scene,
            text,
            size,
            scale,
        )?;
        self.sync_remote_focus_request();
        self.sync_settings_focus_request();
        // The Tree input owns its selection. Apply it once, after autofocus
        // has mounted the rename field and published its document revision.
        if self.inner.view().select_device_name && self.inner.view().device_rename_had_focus {
            let snapshot = self.inner.semantics();
            if let Some(target) = snapshot.focus
                && let Some(document) = snapshot.input_text.get(&target)
                && self.inner.handle_semantic_action(
                    plico_renderer::SemanticAction::SetTextSelection {
                        target,
                        revision: document.revision,
                        selection: [0, self.inner.view().device_name_buffer.chars().count()],
                    },
                )
            {
                self.inner.view_mut().select_device_name = false;
            }
        }
        Ok(result)
    }
    fn close_requested(&mut self) -> bool {
        self.inner.request_rebuild();
        self.inner.view_mut().request_close_to_tray()
    }

    fn handle_event(&mut self, event: plico_renderer::UiEvent) -> plico_renderer::EventResponse {
        let release_override = matches!(
            &event,
            plico_renderer::UiEvent::Pointer(pointer)
                if pointer.phase == plico_renderer::PointerPhase::Down
        ) || matches!(&event, plico_renderer::UiEvent::Focus(false));
        if release_override {
            self.release_remote_keyboard_override();
        }
        if let plico_renderer::UiEvent::WindowMetrics(metrics) = &event {
            if metrics.occluded && !self.inner.view().window_video_hidden {
                // The surface may own native focus even without an override.
                self.remote_keyboard_override = false;
                self.widget.borrow_mut().focus_changed(false);
                self.auxiliary_tab_pressed = None;
            }
            self.inner.update(|app| {
                app.observe_window_state(metrics.fullscreen, metrics.occluded);
            });
        }
        if let plico_renderer::UiEvent::Pointer(pointer) = &event {
            use plico_renderer::{PointerButton, PointerPhase};
            match pointer.phase {
                PointerPhase::Down if pointer.button == Some(PointerButton::Auxiliary) => {
                    self.auxiliary_tab_pressed = self.tab_at(pointer.position);
                    if self.auxiliary_tab_pressed.is_some() {
                        return plico_renderer::EventResponse::handled();
                    }
                }
                PointerPhase::Up if pointer.button == Some(PointerButton::Auxiliary) => {
                    if let Some(pressed) = self.auxiliary_tab_pressed.take() {
                        if self.tab_at(pointer.position) == Some(pressed) {
                            self.inner.update(|app| app.close_tab(pressed));
                        }
                        return plico_renderer::EventResponse::handled();
                    }
                }
                PointerPhase::Cancel | PointerPhase::Leave => {
                    self.auxiliary_tab_pressed = None;
                }
                _ => {}
            }
        }
        if self.remote_keyboard_override
            && matches!(
                &event,
                plico_renderer::UiEvent::Key(_)
                    | plico_renderer::UiEvent::ModifiersChanged(_)
                    | plico_renderer::UiEvent::TextInput(_)
                    | plico_renderer::UiEvent::Paste(_)
                    | plico_renderer::UiEvent::Ime(_)
            )
        {
            let result = self.widget.borrow_mut().handle_event(&event);
            let fallback = !result.is_handled()
                && !self.widget.borrow().accepts_text_input()
                && matches!(&event, plico_renderer::UiEvent::Key(key)
                    if key.phase == plico_renderer::KeyPhase::Down
                        && !key.synthetic
                        && self.inner.view_mut().on_unhandled_key(key));
            if fallback {
                self.inner.request_rebuild();
            }
            return plico_renderer::EventResponse {
                handled: result.is_handled() || fallback,
                request_redraw: result.requests_redraw() || fallback,
                consume_key_text: result.consumes_key_text() || fallback,
                text_input: Some(self.widget.borrow().accepts_text_input()),
                clipboard: result.clipboard_request().cloned(),
                ..Default::default()
            };
        }
        // Reading Ui::pointer_position does not subscribe the view to pointer motion.
        let mut reveal_changed = false;
        if let plico_renderer::UiEvent::Pointer(pointer) = &event {
            use plico_renderer::PointerPhase;
            let at_top = !matches!(pointer.phase, PointerPhase::Leave | PointerPhase::Cancel)
                && (0.0..=TOP_REVEAL_REGION).contains(&pointer.position.y);
            reveal_changed =
                at_top != self.pointer_at_top && immersive_remote_visible(self.inner.view());
            self.pointer_at_top = at_top;
        }
        let mut response = plico_renderer::FrameSource::handle_event(&mut self.inner, event);
        if reveal_changed {
            self.inner.request_rebuild();
            response.request_redraw = true;
        }
        self.sync_remote_focus_request();
        self.sync_settings_focus_request();
        response
    }

    fn ime_state(&self) -> Option<plico_renderer::ImeState> {
        plico_renderer::FrameSource::ime_state(&self.inner)
    }

    fn ime_query_text(
        &self,
        range: std::ops::Range<usize>,
    ) -> Option<plico::ImeRangeResult<String>> {
        self.inner.ime_query_text(range)
    }

    fn ime_query_bounds(
        &self,
        range: std::ops::Range<usize>,
    ) -> Option<plico::ImeRangeResult<[f64; 4]>> {
        self.inner.ime_query_bounds(range)
    }

    fn ime_character_index_for_point(&self, point: plico_renderer::Point) -> Option<usize> {
        self.inner.ime_character_index_for_point(point)
    }

    fn take_accessibility_announcements(&mut self) -> Vec<String> {
        self.inner.take_accessibility_announcements()
    }

    fn set_semantics_enabled(&mut self, enabled: bool) {
        plico_renderer::FrameSource::set_semantics_enabled(&mut self.inner, enabled);
    }

    fn semantic_snapshot(&self) -> Option<std::sync::Arc<plico_renderer::SemanticSnapshot>> {
        plico_renderer::FrameSource::semantic_snapshot(&self.inner)
    }

    fn handle_semantic_action(&mut self, action: plico_renderer::SemanticAction) -> bool {
        let handled = plico_renderer::FrameSource::handle_semantic_action(&mut self.inner, action);
        if handled {
            self.sync_remote_focus_request();
            self.sync_settings_focus_request();
        }
        handled
    }

    fn base_color(&self) -> peniko::Color {
        plico_renderer::FrameSource::base_color(&self.inner)
    }

    fn has_anim(&self) -> bool {
        plico_renderer::FrameSource::has_anim(&self.inner)
    }

    fn animation_deadline(&self) -> Option<std::time::Instant> {
        plico_renderer::FrameSource::animation_deadline(&self.inner)
    }
}

/// Returns true only after the native window was observed fullscreen and then
/// left it while the application still expected immersive mode. Initial metrics
/// can arrive before a queued SetFullscreen command, so a bare `false` is not an
/// exit until one `true` has been seen.
fn reconcile_native_fullscreen(requested: bool, native: bool, seen: &mut bool) -> bool {
    if !requested {
        *seen = false;
        return false;
    }
    if native {
        *seen = true;
        return false;
    }
    if *seen {
        *seen = false;
        return true;
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SessionPreferences {
    clipboard_sync: bool,
    audio_enabled: bool,
    mic_enabled: bool,
    av_sync_enabled: bool,
    view_mode: ViewMode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ConnectedCredentials {
    resume: airhand_proto::signal::ResumeToken,
    host_key: String,
}

#[derive(Clone, Debug, PartialEq)]
struct RememberedSession {
    code: String,
    host_key: String,
    quality: QualitySettings,
    resume: airhand_proto::signal::ResumeToken,
}

struct ControllerFrontend {
    hub: ControllerHub,
    backend: RemoteBackend,
    surface_selector: RemoteSurfaceSelector,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct TabDragState {
    pressed: bool,
    point: Option<(f64, f64)>,
    distance_x: f64,
    reordered: bool,
}

impl TabDragState {
    /// Returns `(move direction, suppress click, press started)`. Small pointer
    /// movement stays a click, while the press edge can select the tab before
    /// pointer-up just like the Tauri title bar.
    fn sample(
        &mut self,
        pressed: bool,
        point: Option<(f64, f64)>,
        draggable: bool,
    ) -> (i8, bool, bool) {
        let press_started = pressed && !self.pressed;
        if !pressed {
            let suppress_click = self.reordered;
            *self = Self::default();
            return (0, suppress_click, false);
        }
        self.pressed = true;
        if !draggable {
            return (0, false, press_started);
        }
        let Some(point) = point else {
            return (0, false, press_started);
        };
        if let Some(previous) = self.point {
            self.distance_x += point.0 - previous.0;
        }
        self.point = Some(point);
        let direction = if self.distance_x <= -TAB_DRAG_THRESHOLD {
            -1
        } else if self.distance_x >= TAB_DRAG_THRESHOLD {
            1
        } else {
            0
        };
        if direction != 0 {
            self.distance_x = 0.;
            self.reordered = true;
        }
        (direction, false, press_started)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TabInteraction {
    clicked: bool,
    press_started: bool,
    move_direction: i8,
}

#[derive(Clone)]
struct ClosedTab {
    code: String,
    quality: QualitySettings,
    resume: Option<airhand_proto::signal::ResumeToken>,
    host_key: Option<String>,
    clipboard_sync: bool,
    audio_enabled: bool,
    mic_enabled: bool,
    av_sync_enabled: bool,
    view_mode: ViewMode,
}

impl ClosedTab {
    fn from_background(tab: &ControllerTab) -> Self {
        Self {
            code: tab.code.clone(),
            quality: tab.quality,
            resume: tab.remote.resume,
            host_key: tab.remote.host_key.clone(),
            clipboard_sync: tab.clipboard_sync,
            audio_enabled: tab.audio_enabled,
            mic_enabled: tab.mic_enabled,
            av_sync_enabled: tab.av_sync_enabled,
            view_mode: tab.view_mode,
        }
    }
}

impl ControllerTab {
    fn preferences(&self) -> SessionPreferences {
        SessionPreferences {
            clipboard_sync: self.clipboard_sync,
            audio_enabled: self.audio_enabled,
            mic_enabled: self.mic_enabled,
            av_sync_enabled: self.av_sync_enabled,
            view_mode: self.view_mode,
        }
    }

    fn effective_settings(&self) -> QualitySettings {
        self.quality
    }

    fn connect_attempt(&mut self) {
        if !valid_control_code(&self.code) {
            return;
        }
        self.session = SessionState::Connecting;
        let (resume, host_key) = remote_credentials_for_code(&self.code, &self.remote);
        let (known_host_name, known_host_os) = known_remote_identity(&self.remote, None);
        self.backend.connect(
            self.code.clone(),
            RemoteConnectOptions {
                pairing: (!self.pairing.is_empty()).then(|| self.pairing.clone()),
                settings: self.effective_settings(),
                resume,
                host_key,
                known_host_name,
                known_host_os,
                clipboard_sync: self.clipboard_sync,
                audio_enabled: self.audio_enabled,
                mic_enabled: self.mic_enabled,
                av_sync_enabled: self.av_sync_enabled,
            },
        );
    }

    fn schedule_retry(&mut self) {
        if !self.remote.retryable || self.retry_at.is_some() {
            return;
        }
        let waits_for_server = self
            .remote
            .problem
            .as_ref()
            .is_some_and(problem_waits_for_server);
        let delay = if self.remote.phase == RemotePhase::Waiting {
            std::time::Duration::from_secs(60)
        } else if waits_for_server {
            std::time::Duration::from_secs(5)
        } else {
            if self.retry_count >= 30 {
                self.backend.stop_retrying();
                return;
            }
            let seconds = 1_u64 << self.retry_count.min(3);
            self.retry_count += 1;
            std::time::Duration::from_secs(seconds)
        };
        self.retry_at = Some(std::time::Instant::now() + delay);
        self.backend.wake_retry_after(delay);
    }

    fn poll(&mut self) -> bool {
        let mut changed = false;
        let snapshot = self.backend.snapshot();
        if snapshot != self.remote {
            self.remote = snapshot;
            self.quality = self.remote.quality;
            self.session = match self.remote.phase {
                RemotePhase::Connected => SessionState::Connected,
                RemotePhase::Connecting
                | RemotePhase::AwaitingApproval
                | RemotePhase::Reconnecting
                | RemotePhase::Waiting => SessionState::Connecting,
                RemotePhase::Idle | RemotePhase::Failed => SessionState::Idle,
            };
            clear_remembered_session_while_disconnected(
                &mut self.remembered_session,
                self.remote.phase,
            );
            if self.remote.phase == RemotePhase::Connected {
                self.retry_at = None;
                self.retry_count = 0;
                self.pairing.clear();
            } else if self.remote.retryable {
                if self.remote.retry_signal != self.retry_signal_seen {
                    self.retry_signal_seen = self.remote.retry_signal;
                    self.retry_at = Some(std::time::Instant::now());
                } else {
                    self.schedule_retry();
                }
            } else {
                self.retry_at = None;
            }
            changed = true;
        }
        if self
            .retry_at
            .is_some_and(|at| std::time::Instant::now() >= at)
        {
            self.retry_at = None;
            self.connect_attempt();
            changed = true;
        }
        changed
    }
}

fn connected_device(
    existing: Option<&Device>,
    code: String,
    remote: &RemoteSnapshot,
    quality: QualitySettings,
    credentials: ConnectedCredentials,
    preferences: SessionPreferences,
    last_used: i64,
) -> Device {
    let name = remote.host_name.trim();
    let os = remote.host_os.trim();
    Device {
        server: existing.map_or_else(
            || airhand_lib::native_frontend::link_config().server.clone(),
            |d| d.server.clone(),
        ),
        code,
        alias: existing.and_then(|device| device.alias.clone()),
        name: if name.is_empty() {
            existing.map_or_else(String::new, |device| device.name.clone())
        } else {
            name.to_owned()
        },
        os: if os.is_empty() {
            existing.map_or_else(String::new, |device| device.os.clone())
        } else {
            os.to_owned()
        },
        resume: Some(credentials.resume),
        host_key: Some(credentials.host_key),
        last_used,
        quality: Some(quality),
        mouse: existing.and_then(|device| device.mouse.clone()),
        swap_ctrl_command: existing.is_some_and(|device| device.swap_ctrl_command),
        auto_privacy: existing.is_some_and(|device| device.auto_privacy),
        auto_host_mute: existing.is_some_and(|device| device.auto_host_mute),
        view_style: existing.and_then(|device| device.view_style),
        virtual_display: existing.and_then(|device| device.virtual_display),
        clipboard_sync: preferences.clipboard_sync,
        audio_enabled: preferences.audio_enabled,
        mic_enabled: preferences.mic_enabled,
        av_sync_enabled: preferences.av_sync_enabled,
        view_original: preferences.view_mode == ViewMode::Original,
    }
}

fn clear_remembered_session_while_disconnected(
    remembered: &mut Option<RememberedSession>,
    phase: RemotePhase,
) {
    if phase != RemotePhase::Connected {
        *remembered = None;
    }
}

impl Default for Application {
    fn default() -> Self {
        let (startup_tx, startup_rx) = std::sync::mpsc::channel();
        #[cfg(target_os = "macos")]
        let (uninstall_tx, uninstall_rx) = std::sync::mpsc::channel();
        Self {
            surface: None,
            effects: EffectQueue::default(),
            mode: AppMode::Host,
            code: String::new(),
            pairing: String::new(),
            quality: preferred_quality_settings(),
            session: SessionState::Idle,
            remote: RemoteSnapshot::default(),
            host: HostSnapshot::default(),
            saved_devices: Vec::new(),
            device_query: String::new(),
            editing_device: None,
            device_name_buffer: String::new(),
            select_device_name: false,
            device_rename_had_focus: false,
            removed_device: None,
            device_error: None,
            ui_wake: std::sync::Arc::new(|| {}),
            remembered_session: None,
            retry_at: None,
            retry_count: 0,
            retry_signal_seen: 0,
            clipboard_sync: true,
            audio_enabled: true,
            mic_enabled: false,
            av_sync_enabled: false,
            view_mode: ViewMode::Fit,
            enhance: EnhanceLevel::Off,
            enhance_error: None,
            local_cursor: true,
            local_cursor_error: None,
            host_copy_feedback: None,
            mouse_lock_hinted_tabs: std::collections::HashSet::new(),
            mouse_lock_hint: None,
            remote_focus_epoch: 0,
            quality_open: false,
            shortcuts_open: false,
            displays_open: false,
            clipboard_open: false,
            audio_open: false,
            mic_open: false,
            sessions_open: false,
            connection_open: false,
            fullscreen: false,
            native_fullscreen_seen: false,
            window_video_hidden: false,
            to_host_confirm: false,
            to_host_session_count: 0,
            close_after_host_switch: false,
            host_command_confirm: false,
            pending_host_command: None,
            #[cfg(target_os = "macos")]
            uninstall_confirm: false,
            #[cfg(target_os = "macos")]
            uninstall_done: false,
            #[cfg(target_os = "macos")]
            uninstall_available: false,
            #[cfg(target_os = "macos")]
            uninstall_pending: false,
            #[cfg(target_os = "macos")]
            uninstall_failures: None,
            #[cfg(target_os = "macos")]
            uninstall_tx,
            #[cfg(target_os = "macos")]
            uninstall_rx,
            settings_open: false,
            appearance: Appearance::default(),
            appearance_save_failed: false,
            app_menu_open: false,
            app_menu_shortcuts_open: false,
            focus_app_menu: false,
            settings_focus_epoch: 0,
            server_panel_open: false,
            config_path_copy_expires_at: None,
            startup_pending: false,
            startup_error: None,
            startup_tx,
            startup_rx,
            details: AppDetails::default(),
            desktop: None,
            single_instance: None,
            activation_wake: None,
            tray_available: true,
            pending_host_actions: std::collections::VecDeque::new(),
            terminal: Default::default(),
            controller_hub: None,
            controller_backend: None,
            controller_tabs: Vec::new(),
            tab_order: vec![1],
            closed_tabs: Vec::new(),
            active_tab_id: 1,
            next_tab_id: 2,
            surface_selector: None,
            grid_open: false,
            host_backend: None,
        }
    }
}

impl Application {
    fn maybe_show_mouse_lock_hint(&mut self, was_locked: bool) {
        if was_locked
            || !remote_pointer_locked(&self.remote)
            || !self.mouse_lock_hinted_tabs.insert(self.active_tab_id)
        {
            return;
        }
        let duration = std::time::Duration::from_secs(4);
        self.mouse_lock_hint = Some(MouseLockHint {
            tab_id: self.active_tab_id,
            expires_at: std::time::Instant::now() + duration,
        });
        let wake = self.ui_wake.clone();
        std::thread::spawn(move || {
            std::thread::sleep(duration);
            wake();
        });
    }

    fn mouse_lock_hint_visible(&self) -> bool {
        self.mouse_lock_hint.is_some_and(|hint| {
            hint.tab_id == self.active_tab_id && std::time::Instant::now() < hint.expires_at
        })
    }

    fn native(
        controller: ControllerFrontend,
        host: HostBackend,
        details: AppDetails,
        desktop: DesktopClient,
        single_instance: SingleInstance,
        activation_wake: ActivationWake,
    ) -> Self {
        let enhance = EnhanceLevel::parse(&airhand_lib::native_frontend::display_enhancement());
        let local_cursor = airhand_lib::native_frontend::display_local_cursor();
        controller.backend.set_enhance(enhance);
        controller.backend.set_local_cursor(local_cursor);
        let mut app = Self {
            host: host.snapshot(),
            saved_devices: airhand_lib::native_frontend::load_devices(),
            appearance: Appearance::load(details.config_path.as_deref()),
            details,
            desktop: Some(desktop),
            single_instance: Some(single_instance),
            activation_wake: Some(activation_wake),
            controller_hub: Some(controller.hub),
            controller_backend: Some(controller.backend),
            surface_selector: Some(controller.surface_selector),
            host_backend: Some(host),
            enhance,
            local_cursor,
            ..Self::default()
        };
        #[cfg(target_os = "macos")]
        {
            app.uninstall_available =
                macos_uninstall::Plan::current(app.details.config_path.as_deref()).is_some();
        }
        if let Ok(code) = std::env::var("AIRHAND_CONNECT_CODE") {
            app.mode = AppMode::Controller;
            app.code = sanitize_code(&code);
            app.pairing = std::env::var("AIRHAND_PAIRING").unwrap_or_default();
            app.start_connection();
        }
        app
    }

    fn set_window_video_hidden(&self, hidden: bool) {
        if self
            .controller_hub
            .as_ref()
            .is_some_and(|hub| hub.set_window_hidden(hidden))
        {
            for backend in self
                .controller_backend
                .iter()
                .chain(self.controller_tabs.iter().map(|tab| &tab.backend))
            {
                backend.refresh_video_settings(!hidden);
            }
        }
    }

    fn take_active_tab(&mut self) -> Option<ControllerTab> {
        let backend = self.controller_backend.take()?;
        backend.set_visible(false);
        backend.set_foreground(false);
        Some(ControllerTab {
            id: self.active_tab_id,
            code: std::mem::take(&mut self.code),
            pairing: std::mem::take(&mut self.pairing),
            quality: self.quality,
            session: std::mem::take(&mut self.session),
            remote: std::mem::take(&mut self.remote),
            remembered_session: self.remembered_session.take(),
            retry_at: self.retry_at.take(),
            retry_count: std::mem::take(&mut self.retry_count),
            retry_signal_seen: std::mem::take(&mut self.retry_signal_seen),
            clipboard_sync: self.clipboard_sync,
            audio_enabled: self.audio_enabled,
            mic_enabled: self.mic_enabled,
            av_sync_enabled: self.av_sync_enabled,
            view_mode: self.view_mode,
            quality_open: self.quality_open,
            shortcuts_open: self.shortcuts_open,
            displays_open: self.displays_open,
            clipboard_open: self.clipboard_open,
            audio_open: self.audio_open,
            mic_open: self.mic_open,
            connection_open: self.connection_open,
            backend,
        })
    }

    fn restore_tab(&mut self, tab: ControllerTab) {
        self.active_tab_id = tab.id;
        self.code = tab.code;
        self.pairing = tab.pairing;
        self.quality = tab.quality;
        self.session = tab.session;
        self.remote = tab.remote;
        self.remembered_session = tab.remembered_session;
        self.retry_at = tab.retry_at;
        self.retry_count = tab.retry_count;
        self.retry_signal_seen = tab.retry_signal_seen;
        self.clipboard_sync = tab.clipboard_sync;
        self.audio_enabled = tab.audio_enabled;
        self.mic_enabled = tab.mic_enabled;
        self.av_sync_enabled = tab.av_sync_enabled;
        self.view_mode = tab.view_mode;
        self.quality_open = tab.quality_open;
        self.shortcuts_open = tab.shortcuts_open;
        self.displays_open = tab.displays_open;
        self.clipboard_open = tab.clipboard_open;
        self.audio_open = tab.audio_open;
        self.mic_open = tab.mic_open;
        self.connection_open = tab.connection_open;
        tab.backend.set_wake_callback(self.ui_wake.clone());
        tab.backend.set_audio(tab.audio_enabled);
        tab.backend.set_av_sync(tab.av_sync_enabled);
        tab.backend.set_mic(tab.mic_enabled);
        tab.backend.set_enhance(self.enhance);
        tab.backend.set_local_cursor(self.local_cursor);
        tab.backend.set_visible(true);
        tab.backend.set_foreground(true);
        if let Some(selector) = &self.surface_selector {
            selector.select(tab.backend.surface());
        }
        self.controller_backend = Some(tab.backend);
    }

    fn select_tab(&mut self, id: u64) {
        self.terminal.borrow_mut().shown = false;
        self.sessions_open = false;
        if id == self.active_tab_id {
            self.close_grid();
            self.request_remote_focus();
            return;
        }
        let Some(index) = self.controller_tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        let target = self.controller_tabs.remove(index);
        self.close_grid();
        if let Some(current) = self.take_active_tab() {
            self.controller_tabs.push(current);
        }
        self.restore_tab(target);
        self.request_remote_focus();
    }

    fn tab_is_draft(&self, id: u64) -> bool {
        if id == self.active_tab_id {
            return controller_workspace_is_draft(&self.code, self.session, &self.remote);
        }
        self.controller_tabs
            .iter()
            .find(|tab| tab.id == id)
            .is_some_and(|tab| controller_workspace_is_draft(&tab.code, tab.session, &tab.remote))
    }

    fn new_tab(&mut self) {
        self.terminal.borrow_mut().shown = false;
        self.sessions_open = false;
        self.exit_fullscreen();
        if self.tab_is_draft(self.active_tab_id) {
            self.mode = AppMode::Controller;
            self.settings_open = false;
            return;
        }
        if let Some(id) = self
            .controller_tabs
            .iter()
            .find(|tab| controller_workspace_is_draft(&tab.code, tab.session, &tab.remote))
            .map(|tab| tab.id)
        {
            self.select_tab(id);
            self.mode = AppMode::Controller;
            self.settings_open = false;
            return;
        }
        self.close_grid();
        let Some(hub) = &self.controller_hub else {
            return;
        };
        let backend = match hub.open_session() {
            Ok(backend) => backend,
            Err(error) => {
                self.remote.status = tr!(
                    self.details.lang,
                    format!("无法新建会话：{error:#}"),
                    format!("Can't create session: {error:#}")
                );
                return;
            }
        };
        if let Some(current) = self.take_active_tab() {
            self.controller_tabs.push(current);
        }
        let id = self.next_tab_id;
        self.next_tab_id = self.next_tab_id.wrapping_add(1).max(2);
        self.tab_order.push(id);
        self.restore_tab(ControllerTab {
            id,
            code: String::new(),
            pairing: String::new(),
            quality: preferred_quality_settings(),
            session: SessionState::Idle,
            remote: backend.snapshot(),
            remembered_session: None,
            retry_at: None,
            retry_count: 0,
            retry_signal_seen: 0,
            clipboard_sync: true,
            audio_enabled: true,
            mic_enabled: false,
            av_sync_enabled: false,
            view_mode: ViewMode::Fit,
            quality_open: false,
            shortcuts_open: false,
            displays_open: false,
            clipboard_open: false,
            audio_open: false,
            mic_open: false,
            connection_open: false,
            backend,
        });
        self.mode = AppMode::Controller;
        self.settings_open = false;
        self.grid_open = false;
    }

    fn close_tab(&mut self, id: u64) {
        self.sessions_open = false;
        let closing_draft = self.tab_is_draft(id);
        if self.controller_tabs.is_empty() && id == self.active_tab_id && closing_draft {
            return;
        }
        self.close_grid();
        if id != self.active_tab_id {
            if let Some(index) = self.controller_tabs.iter().position(|tab| tab.id == id) {
                let tab = self.controller_tabs.remove(index);
                self.tab_order.retain(|tab_id| *tab_id != id);
                self.clear_mouse_lock_hint_for_tab(id);
                self.remember_closed_workspace(closing_draft, ClosedTab::from_background(&tab));
                tab.backend.disconnect();
            }
            return;
        }
        let closed = ClosedTab {
            code: self.code.clone(),
            quality: self.quality,
            resume: self.remote.resume,
            host_key: self.remote.host_key.clone(),
            clipboard_sync: self.clipboard_sync,
            audio_enabled: self.audio_enabled,
            mic_enabled: self.mic_enabled,
            av_sync_enabled: self.av_sync_enabled,
            view_mode: self.view_mode,
        };
        self.remember_closed_workspace(closing_draft, closed);
        if self.controller_tabs.is_empty() {
            self.reset_to_empty_controller_draft();
            return;
        }
        let closed_position = self
            .tab_order
            .iter()
            .position(|tab_id| *tab_id == id)
            .unwrap_or_default();
        self.tab_order.retain(|tab_id| *tab_id != id);
        let target_id = self.tab_order[closed_position.min(self.tab_order.len() - 1)];
        self.clear_mouse_lock_hint_for_tab(id);
        // Closing the selected tab changes the visible workspace. Tauri exits
        // immersive mode in this case, even when another session becomes active.
        self.disconnect();
        let target_index = self
            .controller_tabs
            .iter()
            .position(|tab| tab.id == target_id)
            .unwrap_or_default();
        let target = self.controller_tabs.remove(target_index);
        let _closed = self.controller_backend.take();
        self.restore_tab(target);
    }

    fn clear_mouse_lock_hint_for_tab(&mut self, id: u64) {
        self.mouse_lock_hinted_tabs.remove(&id);
        if self.mouse_lock_hint.is_some_and(|hint| hint.tab_id == id) {
            self.mouse_lock_hint = None;
        }
    }

    fn reset_to_empty_controller_draft(&mut self) {
        self.disconnect();
        self.clear_mouse_lock_hint_for_tab(self.active_tab_id);
        self.code.clear();
        self.pairing.clear();
        self.quality = preferred_quality_settings();
        self.remembered_session = None;
        self.retry_signal_seen = 0;
        self.reset_session_preferences();
        if let Some(backend) = &self.controller_backend {
            backend.update_quality(self.quality);
        }
    }

    fn remember_closed(&mut self, closed: ClosedTab) {
        if closed.code.len() != 6 {
            return;
        }
        self.closed_tabs.retain(|tab| tab.code != closed.code);
        self.closed_tabs.insert(0, closed);
        self.closed_tabs.truncate(8);
    }

    fn remember_closed_workspace(&mut self, draft: bool, closed: ClosedTab) {
        if !draft {
            self.remember_closed(closed);
        }
    }

    fn forget_closed_code(&mut self, code: &str) {
        self.closed_tabs.retain(|tab| tab.code != code);
    }

    fn reopen_last_tab(&mut self) {
        self.terminal.borrow_mut().shown = false;
        let Some(closed) = self.closed_tabs.first().cloned() else {
            return;
        };
        self.exit_fullscreen();
        if let Some(id) = self.open_tab_for_device(&closed.code) {
            self.forget_closed_code(&closed.code);
            self.select_tab(id);
            if self.remote.phase == RemotePhase::Failed {
                self.start_connection_with_current_preferences();
            }
            return;
        }
        if self.tab_is_draft(self.active_tab_id) {
            self.closed_tabs.remove(0);
            self.reopen_into_active_draft(closed);
            return;
        }
        self.close_grid();
        let Some(hub) = &self.controller_hub else {
            return;
        };
        let backend = match hub.open_session() {
            Ok(backend) => backend,
            Err(error) => {
                self.remote.status = tr!(
                    self.details.lang,
                    format!("无法恢复会话：{error:#}"),
                    format!("Can't reopen session: {error:#}")
                );
                return;
            }
        };
        self.closed_tabs.remove(0);
        if let Some(current) = self.take_active_tab() {
            self.controller_tabs.push(current);
        }
        let id = self.next_tab_id;
        self.next_tab_id = self.next_tab_id.wrapping_add(1).max(2);
        self.tab_order.push(id);
        let mut remote = backend.snapshot();
        remote.resume = closed.resume;
        remote.host_key = closed.host_key;
        remote.target_code = closed.code.parse().ok();
        self.restore_tab(ControllerTab {
            id,
            code: closed.code,
            pairing: String::new(),
            quality: closed.quality,
            session: SessionState::Idle,
            remote,
            remembered_session: None,
            retry_at: None,
            retry_count: 0,
            retry_signal_seen: 0,
            clipboard_sync: closed.clipboard_sync,
            audio_enabled: closed.audio_enabled,
            mic_enabled: closed.mic_enabled,
            av_sync_enabled: closed.av_sync_enabled,
            view_mode: closed.view_mode,
            quality_open: false,
            shortcuts_open: false,
            displays_open: false,
            clipboard_open: false,
            audio_open: false,
            mic_open: false,
            connection_open: false,
            backend,
        });
        self.set_mode(AppMode::Controller);
        self.settings_open = false;
        self.grid_open = false;
        self.start_connection_with_current_preferences();
    }

    fn reopen_into_active_draft(&mut self, closed: ClosedTab) {
        self.close_grid();
        let mut remote = if let Some(backend) = &self.controller_backend {
            backend.disconnect();
            backend.snapshot()
        } else {
            RemoteSnapshot {
                server_online: self.remote.server_online,
                server_problem: self.remote.server_problem.clone(),
                ..Default::default()
            }
        };
        remote.resume = closed.resume;
        remote.host_key = closed.host_key;
        remote.target_code = closed.code.parse().ok();
        self.code = closed.code;
        self.pairing.clear();
        self.quality = closed.quality.sanitized();
        self.session = SessionState::Idle;
        self.remote = remote;
        self.remembered_session = None;
        self.retry_at = None;
        self.retry_count = 0;
        self.retry_signal_seen = 0;
        self.clipboard_sync = closed.clipboard_sync;
        self.audio_enabled = closed.audio_enabled;
        self.mic_enabled = closed.mic_enabled;
        self.av_sync_enabled = closed.av_sync_enabled;
        self.view_mode = closed.view_mode;
        self.quality_open = false;
        self.shortcuts_open = false;
        self.displays_open = false;
        self.clipboard_open = false;
        self.audio_open = false;
        self.mic_open = false;
        self.connection_open = false;
        if let Some(backend) = &self.controller_backend {
            backend.update_quality(self.quality);
            backend.set_clipboard_sync(self.clipboard_sync);
            backend.set_audio(self.audio_enabled);
            backend.set_mic(self.mic_enabled);
            backend.set_av_sync(self.av_sync_enabled);
            backend.set_view_mode(self.view_mode);
        }
        self.mode = AppMode::Controller;
        self.settings_open = false;
        self.start_connection_with_current_preferences();
    }

    fn open_grid(&mut self) {
        self.terminal.borrow_mut().shown = false;
        self.open_grid_inner(false);
    }

    fn open_grid_inner(&mut self, allow_single: bool) {
        self.sessions_open = false;
        self.quality_open = false;
        self.shortcuts_open = false;
        self.displays_open = false;
        self.clipboard_open = false;
        self.audio_open = false;
        self.mic_open = false;
        let mut sessions = self
            .controller_tabs
            .iter()
            .filter(|tab| !tab.code.is_empty())
            .map(|tab| {
                tab.backend.grid_session(
                    tab.id,
                    grid_session_label(&tab.code, &tab.remote, tab.session, self.details.lang),
                )
            })
            .collect::<Vec<_>>();
        if (!self.code.is_empty() || self.session != SessionState::Idle)
            && let Some(backend) = &self.controller_backend
        {
            sessions.push(backend.grid_session(
                self.active_tab_id,
                grid_session_label(&self.code, &self.remote, self.session, self.details.lang),
            ));
        }
        if sessions.is_empty() || (!allow_single && sessions.len() < 2) {
            return;
        }
        for tab in &self.controller_tabs {
            tab.backend.set_grid_mode(true);
            tab.backend.set_visible(true);
        }
        if let Some(backend) = &self.controller_backend {
            backend.set_grid_mode(true);
            backend.set_visible(true);
            backend.set_foreground(false);
        }
        sessions.sort_by_key(|session| {
            self.tab_order
                .iter()
                .position(|tab_id| *tab_id == session.id)
                .unwrap_or(usize::MAX)
        });
        if let Some(selector) = &self.surface_selector {
            selector.select_grid(
                sessions,
                tr!(self.details.lang, "添加设备", "Add device").into(),
            );
            self.grid_open = true;
        }
        self.exit_fullscreen();
    }

    fn apply_grid_action(&mut self, action: remote::GridAction) {
        match action {
            remote::GridAction::Select(id) => self.select_tab(id),
            remote::GridAction::Close(id) => {
                let reopen_grid = self.grid_open;
                self.close_tab(id);
                if reopen_grid {
                    self.open_grid_inner(true);
                }
            }
            remote::GridAction::Add => self.new_tab(),
        }
    }

    fn close_grid(&mut self) {
        if !self.grid_open {
            return;
        }
        self.grid_open = false;
        for tab in &self.controller_tabs {
            tab.backend.set_grid_mode(false);
            tab.backend.set_visible(false);
        }
        if let Some(backend) = &self.controller_backend {
            backend.set_grid_mode(false);
            backend.set_visible(self.mode == AppMode::Controller);
            backend.set_foreground(self.mode == AppMode::Controller);
            if let Some(selector) = &self.surface_selector {
                selector.select(backend.surface());
            }
        }
    }

    fn ordered_tab_ids(&self) -> Vec<u64> {
        self.tab_order
            .iter()
            .copied()
            .filter(|id| {
                *id == self.active_tab_id || self.controller_tabs.iter().any(|tab| tab.id == *id)
            })
            .collect()
    }

    fn controller_session_count(&self) -> usize {
        self.controller_tabs
            .iter()
            .filter(|tab| !tab.code.is_empty())
            .count()
            + usize::from(!self.code.is_empty() || self.session != SessionState::Idle)
    }

    fn grid_tab_visible(&self) -> bool {
        let sessions = self.controller_session_count();
        sessions >= 2 || (self.grid_open && sessions > 0)
    }

    /// Browser-style shortcuts address the pinned grid before session tabs,
    /// matching the Tauri console's `tabOrder`. An empty connection draft is a
    /// normal tab but does not make the grid appear.
    fn ordered_shortcut_views(&self) -> Vec<ControllerShortcutView> {
        controller_shortcut_views(&self.ordered_tab_ids(), self.grid_tab_visible())
    }

    fn select_shortcut_view(&mut self, view: ControllerShortcutView) {
        match view {
            ControllerShortcutView::Grid => self.open_grid(),
            ControllerShortcutView::Tab(id) => self.select_tab(id),
        }
    }

    fn move_tab(&mut self, id: u64, direction: i8) {
        if self.tab_is_draft(id) {
            return;
        }
        let Some(index) = self.tab_order.iter().position(|tab_id| *tab_id == id) else {
            return;
        };
        let target = if direction < 0 {
            index.checked_sub(1)
        } else if direction > 0 && index + 1 < self.tab_order.len() {
            Some(index + 1)
        } else {
            None
        };
        if target.is_some_and(|target| self.tab_is_draft(self.tab_order[target])) {
            return;
        }
        let reopen_grid = self.grid_open;
        self.close_grid();
        move_ordered_id(&mut self.tab_order, id, direction);
        if reopen_grid {
            self.open_grid();
        }
    }

    fn cycle_tab(&mut self, backwards: bool) {
        let views = self.ordered_shortcut_views();
        if views.len() < 2 {
            return;
        }
        let current = if self.grid_open {
            ControllerShortcutView::Grid
        } else {
            ControllerShortcutView::Tab(self.active_tab_id)
        };
        let index = views
            .iter()
            .position(|view| *view == current)
            .unwrap_or_default();
        let next = if backwards {
            (index + views.len() - 1) % views.len()
        } else {
            (index + 1) % views.len()
        };
        self.select_shortcut_view(views[next]);
    }

    fn start_terminal_for(&mut self, code: &str, pairing: Option<String>) {
        if self.terminal.borrow().has_session(code) {
            self.terminal.borrow_mut().select(code);
        } else {
            let Some(hub) = self.controller_hub.as_ref() else {
                return;
            };
            if !valid_control_code(code) {
                return;
            }
            let saved = self.saved_devices.iter().find(|device| device.code == code);
            let (resume, host_key) = connection_credentials_for_code(code, &self.remote, saved);
            self.terminal.borrow_mut().open(
                code.to_owned(),
                airhand_link::controller::ConnectOptions {
                    terminal: true,
                    pairing,
                    resume,
                    host_key,
                    ..Default::default()
                },
                hub.terminal_transport(),
                self.ui_wake.clone(),
            );
        }
        self.server_panel_open = false;
    }

    fn start_connection(&mut self) {
        let code = self.code.clone();
        let pairing = self.pairing.clone();
        if self.reuse_open_device_tab(&code, (!pairing.is_empty()).then_some(pairing)) {
            return;
        }
        // Typing a code uses the quality selected in the draft even when the
        // target is known. Tauri restores only that device's control toggles;
        // clicking My devices is the path which also restores saved quality.
        self.restore_device_control_preferences();
        self.quality = self.quality.sanitized();
        self.start_connection_with_current_preferences();
    }

    fn start_connection_with_current_preferences(&mut self) {
        self.retry_at = None;
        self.retry_count = 0;
        self.retry_signal_seen = self.remote.retry_signal;
        self.connect_attempt();
    }

    fn connect_attempt(&mut self) {
        if !valid_control_code(&self.code) {
            return;
        }
        if self.mode != AppMode::Controller {
            self.set_mode(AppMode::Controller);
        }
        self.session = SessionState::Connecting;
        self.remembered_session = None;
        let settings = self.effective_quality_settings();
        let saved = self
            .saved_devices
            .iter()
            .find(|device| device.code == self.code);
        let (resume, host_key) = connection_credentials_for_code(&self.code, &self.remote, saved);
        let (known_host_name, known_host_os) = known_remote_identity(&self.remote, saved);
        if let Some(backend) = &self.controller_backend {
            backend.connect(
                self.code.clone(),
                RemoteConnectOptions {
                    pairing: (!self.pairing.is_empty()).then(|| self.pairing.clone()),
                    settings,
                    resume,
                    host_key,
                    known_host_name,
                    known_host_os,
                    clipboard_sync: self.clipboard_sync,
                    audio_enabled: self.audio_enabled,
                    mic_enabled: self.mic_enabled,
                    av_sync_enabled: self.av_sync_enabled,
                },
            );
        } else {
            self.session = SessionState::Connected;
        }
    }

    fn schedule_retry(&mut self) {
        if !self.remote.retryable || self.retry_at.is_some() {
            return;
        }
        let waits_for_server = self
            .remote
            .problem
            .as_ref()
            .is_some_and(problem_waits_for_server);
        let delay = if self.remote.phase == RemotePhase::Waiting {
            std::time::Duration::from_secs(60)
        } else if waits_for_server {
            std::time::Duration::from_secs(5)
        } else {
            if self.retry_count >= 30 {
                if let Some(backend) = &self.controller_backend {
                    backend.stop_retrying();
                }
                return;
            }
            let seconds = 1_u64 << self.retry_count.min(3);
            self.retry_count += 1;
            std::time::Duration::from_secs(seconds)
        };
        self.retry_at = Some(std::time::Instant::now() + delay);
        if let Some(backend) = &self.controller_backend {
            backend.wake_retry_after(delay);
        }
    }

    fn retry_connection(&mut self) {
        self.retry_at = None;
        self.connect_attempt();
    }

    fn disconnect(&mut self) {
        if let Some(backend) = &self.controller_backend {
            backend.disconnect();
        }
        self.session = SessionState::Idle;
        self.remote = RemoteSnapshot::default();
        self.retry_at = None;
        self.retry_count = 0;
        self.quality_open = false;
        self.shortcuts_open = false;
        self.displays_open = false;
        self.clipboard_open = false;
        self.audio_open = false;
        self.mic_open = false;
        self.sessions_open = false;
        self.connection_open = false;
        self.mic_enabled = false;
        self.av_sync_enabled = false;
        self.view_mode = ViewMode::Fit;
        if let Some(backend) = &self.controller_backend {
            backend.set_view_mode(self.view_mode);
        }
        self.exit_fullscreen();
    }

    fn exit_fullscreen(&mut self) {
        if !self.fullscreen {
            return;
        }
        self.fullscreen = false;
        self.pending_host_actions
            .push_back(HostAction::Window(WindowCommand::SetFullscreen(false)));
    }

    fn clear_stale_connection_target(&mut self, previous_code: &str) {
        if previous_code == self.code
            || (self.remote.phase == RemotePhase::Idle
                && self.remote.problem.is_none()
                && self.remote.target_code.is_none()
                && self.remote.resume.is_none()
                && self.remote.host_key.is_none())
        {
            return;
        }
        let remote = if let Some(backend) = &self.controller_backend {
            backend.disconnect();
            backend.snapshot()
        } else {
            RemoteSnapshot {
                server_online: self.remote.server_online,
                server_problem: self.remote.server_problem.clone(),
                quality: self.quality,
                ..Default::default()
            }
        };
        self.remote = remote;
        self.session = SessionState::Idle;
        self.remembered_session = None;
        self.retry_at = None;
        self.retry_count = 0;
        self.retry_signal_seen = 0;
        self.reset_session_preferences();
    }

    fn reset_connection_draft(&mut self) {
        let previous_code = std::mem::take(&mut self.code);
        self.pairing.clear();
        self.quality = preferred_quality_settings();
        self.clear_stale_connection_target(&previous_code);
        self.reset_session_preferences();
    }

    fn reset_session_preferences(&mut self) {
        self.clipboard_sync = true;
        self.audio_enabled = true;
        self.mic_enabled = false;
        self.av_sync_enabled = false;
        self.view_mode = ViewMode::Fit;
        if let Some(backend) = &self.controller_backend {
            backend.set_clipboard_sync(true);
            backend.set_audio(true);
            backend.set_mic(false);
            backend.set_av_sync(false);
            backend.set_view_mode(ViewMode::Fit);
        }
    }

    fn observe_window_state(&mut self, fullscreen: bool, hidden: bool) {
        self.window_video_hidden = hidden;
        self.set_window_video_hidden(hidden);
        if reconcile_native_fullscreen(
            self.fullscreen,
            fullscreen,
            &mut self.native_fullscreen_seen,
        ) {
            self.fullscreen = false;
            self.close_session_panel();
        }
    }

    fn toggle_fullscreen(&mut self) {
        self.fullscreen = !self.fullscreen;
        self.server_panel_open = false;
        self.quality_open = false;
        self.shortcuts_open = false;
        self.displays_open = false;
        self.clipboard_open = false;
        self.audio_open = false;
        self.mic_open = false;
        self.sessions_open = false;
        self.pending_host_actions
            .push_back(HostAction::Window(WindowCommand::SetFullscreen(
                self.fullscreen,
            )));
    }

    fn can_focus_remote_desktop(&self) -> bool {
        !self.window_video_hidden
            && !self.terminal.borrow().shown
            && self.mode == AppMode::Controller
            && !self.settings_open
            && !self.grid_open
            && self.session == SessionState::Connected
            && self.remote.phase == RemotePhase::Connected
    }

    fn request_remote_focus(&mut self) {
        self.remote_focus_epoch = self.remote_focus_epoch.wrapping_add(1);
    }

    fn close_app_menu(&mut self) {
        if !self.app_menu_open {
            return;
        }
        self.app_menu_open = false;
        self.app_menu_shortcuts_open = false;
        if self.mode == AppMode::Controller
            && self.session == SessionState::Connected
            && self.remote.phase == RemotePhase::Connected
            && !self.grid_open
        {
            self.request_remote_focus();
        } else {
            self.focus_app_menu = true;
            self.settings_focus_epoch = self.settings_focus_epoch.wrapping_add(1);
        }
    }

    /// Close transient controller disclosures before an Escape key can reach the remote desktop.
    /// Tauri's popovers do the same and return keyboard control to the session after dismissal.
    fn close_session_panel(&mut self) -> bool {
        let open = self.server_panel_open
            || self.app_menu_open
            || self.quality_open
            || self.shortcuts_open
            || self.displays_open
            || self.clipboard_open
            || self.audio_open
            || self.mic_open
            || self.sessions_open
            || self.connection_open;
        if open {
            let app_menu_open = self.app_menu_open;
            self.server_panel_open = false;
            self.app_menu_open = false;
            self.app_menu_shortcuts_open = false;
            self.quality_open = false;
            self.shortcuts_open = false;
            self.displays_open = false;
            self.clipboard_open = false;
            self.audio_open = false;
            self.mic_open = false;
            self.sessions_open = false;
            self.connection_open = false;
            if app_menu_open
                && !(self.mode == AppMode::Controller
                    && self.session == SessionState::Connected
                    && self.remote.phase == RemotePhase::Connected
                    && !self.grid_open)
            {
                self.focus_app_menu = true;
                self.settings_focus_epoch = self.settings_focus_epoch.wrapping_add(1);
            } else {
                self.request_remote_focus();
            }
        }
        open
    }

    fn connect_saved(&mut self, code: String) {
        if self.reuse_open_device_tab(&code, None) {
            return;
        }
        let previous_code = self.code.clone();
        self.code = code;
        self.clear_stale_connection_target(&previous_code);
        self.pairing.clear();
        let code = self.code.clone();
        self.forget_closed_code(&code);
        self.restore_device_preferences();
        self.start_connection_with_current_preferences();
    }

    /// Reuse an existing session instead of opening a second connection to the
    /// same control code. Tauri turns the active new-connection draft back into
    /// the existing tab; closing that draft must not add it to recently closed.
    fn reuse_open_device_tab(&mut self, code: &str, pairing: Option<String>) -> bool {
        let Some(id) = self.open_tab_for_device(code) else {
            return false;
        };
        self.forget_closed_code(code);
        if id != self.active_tab_id {
            if self.tab_is_draft(self.active_tab_id) {
                self.close_tab(self.active_tab_id);
            }
            self.select_tab(id);
        }
        if self.remote.phase == RemotePhase::Failed {
            if let Some(pairing) = pairing {
                self.pairing = pairing;
            }
            self.start_connection_with_current_preferences();
        }
        true
    }

    fn open_tab_for_device(&self, code: &str) -> Option<u64> {
        if self.code == code
            && !controller_workspace_is_draft(&self.code, self.session, &self.remote)
        {
            return Some(self.active_tab_id);
        }
        self.controller_tabs
            .iter()
            .find(|tab| {
                tab.code == code
                    && !controller_workspace_is_draft(&tab.code, tab.session, &tab.remote)
            })
            .map(|tab| tab.id)
    }

    fn restore_device_preferences(&mut self) {
        let saved = self
            .saved_devices
            .iter()
            .find(|device| device.code == self.code);
        self.quality = saved
            .and_then(|device| device.quality)
            .unwrap_or_else(preferred_quality_settings)
            .sanitized();
        self.restore_device_control_preferences();
    }

    fn restore_device_control_preferences(&mut self) {
        let saved = self
            .saved_devices
            .iter()
            .find(|device| device.code == self.code);
        self.clipboard_sync = saved.is_none_or(|device| device.clipboard_sync);
        self.audio_enabled = saved.is_none_or(|device| device.audio_enabled);
        self.mic_enabled = saved.is_some_and(|device| device.mic_enabled);
        self.av_sync_enabled = saved.is_some_and(|device| device.av_sync_enabled);
        self.view_mode = if saved.is_some_and(|device| device.view_original) {
            ViewMode::Original
        } else {
            ViewMode::Fit
        };
        if let Some(backend) = &self.controller_backend {
            backend.set_clipboard_sync(self.clipboard_sync);
            backend.set_audio(self.audio_enabled);
            backend.set_mic(self.mic_enabled);
            backend.set_av_sync(self.av_sync_enabled);
            backend.set_view_mode(self.view_mode);
        }
    }

    fn persist_active_preferences(&mut self) {
        let mut devices = self.saved_devices.clone();
        let Some(device) = devices.iter_mut().find(|device| device.code == self.code) else {
            return;
        };
        device.clipboard_sync = self.clipboard_sync;
        device.audio_enabled = self.audio_enabled;
        device.mic_enabled = self.mic_enabled;
        device.av_sync_enabled = self.av_sync_enabled;
        device.view_original = self.view_mode == ViewMode::Original;
        self.save_device_list(devices);
    }

    fn save_device_list(&mut self, devices: Vec<Device>) -> bool {
        let result = if let Some(host) = &self.host_backend {
            host.save_devices(devices)
        } else {
            // Preview and test applications have no host and must not edit user config.
            Ok(devices)
        };
        match result {
            Ok(devices) => {
                self.saved_devices = devices;
                self.device_error = None;
                true
            }
            Err(error) => {
                self.device_error = Some(tr!(
                    self.details.lang,
                    format!("无法保存“我的设备”：{error:#}"),
                    format!("Can't save My devices: {error:#}")
                ));
                false
            }
        }
    }

    fn begin_device_rename(&mut self, code: &str) {
        let Some(device) = self.saved_devices.iter().find(|device| device.code == code) else {
            return;
        };
        self.device_name_buffer = device_title(device);
        self.select_device_name = true;
        self.editing_device = Some(code.to_owned());
        // Native autofocus is applied after this view pass. Wait until the
        // editor has actually owned focus before treating an unfocused pass
        // as a blur.
        self.device_rename_had_focus = false;
        self.device_error = None;
    }

    fn cancel_device_rename(&mut self) {
        self.editing_device = None;
        self.device_name_buffer.clear();
        self.select_device_name = false;
        self.device_rename_had_focus = false;
    }

    fn device_rename_blurred(&mut self, focused: bool) -> bool {
        if focused {
            self.device_rename_had_focus = true;
            return false;
        }
        std::mem::take(&mut self.device_rename_had_focus)
    }

    fn commit_device_rename(&mut self) {
        let Some(code) = self.editing_device.clone() else {
            return;
        };
        if !self.saved_devices.iter().any(|device| device.code == code) {
            self.cancel_device_rename();
            return;
        }
        let name = self.device_name_buffer.clone();
        let devices = renamed_devices(&self.saved_devices, &code, &name);
        if self.save_device_list(devices) {
            self.cancel_device_rename();
        }
    }

    fn remove_device(&mut self, code: &str) {
        let Some(index) = self
            .saved_devices
            .iter()
            .position(|device| device.code == code)
        else {
            return;
        };
        let removed = self.saved_devices[index].clone();
        let mut devices = self.saved_devices.clone();
        devices.remove(index);
        if !self.save_device_list(devices) {
            return;
        }
        if self.editing_device.as_deref() == Some(code) {
            self.cancel_device_rename();
        }
        self.removed_device = Some(RemovedDevice {
            device: removed,
            expires_at: std::time::Instant::now() + std::time::Duration::from_secs(6),
        });
        let wake = self.ui_wake.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(6));
            wake();
        });
    }

    fn undo_remove_device(&mut self) {
        let Some(removed) = self.removed_device.as_ref() else {
            return;
        };
        let devices = restored_devices(&self.saved_devices, &removed.device);
        if self.save_device_list(devices) {
            self.removed_device = None;
        }
    }

    fn remember_connected_device(&mut self) {
        let (Some(resume), Some(host_key)) = (self.remote.resume, self.remote.host_key.clone())
        else {
            return;
        };
        let marker = RememberedSession {
            code: self.code.clone(),
            host_key: host_key.clone(),
            quality: self.quality,
            resume,
        };
        if self.remembered_session.as_ref() == Some(&marker) {
            return;
        }
        self.remembered_session = Some(marker);
        let preferences = self.active_session_preferences();
        self.persist_connected_device(
            self.code.clone(),
            self.remote.clone(),
            self.quality,
            ConnectedCredentials { resume, host_key },
            preferences,
        );
    }

    fn remember_terminal_devices(
        &mut self,
        authenticated: Vec<airhand_link::controller::SessionInfo>,
    ) {
        if authenticated.is_empty() {
            return;
        }
        let now = unix_time_ms();
        let mut devices = self.saved_devices.clone();
        for info in authenticated {
            let mut device = devices
                .iter()
                .position(|device| device.code == info.code)
                .map(|position| devices.remove(position))
                .unwrap_or_else(|| Device {
                    server: self.details.server.clone(),
                    code: info.code,
                    alias: None,
                    name: String::new(),
                    os: String::new(),
                    resume: None,
                    host_key: None,
                    last_used: now,
                    quality: None,
                    mouse: None,
                    swap_ctrl_command: false,
                    auto_privacy: false,
                    auto_host_mute: false,
                    view_style: None,
                    virtual_display: None,
                    clipboard_sync: true,
                    audio_enabled: true,
                    mic_enabled: false,
                    av_sync_enabled: false,
                    view_original: false,
                });
            if !info.host_name.trim().is_empty() {
                device.name = info.host_name;
            }
            if !info.host_os.trim().is_empty() {
                device.os = info.host_os;
            }
            device.resume = Some(info.resume);
            device.host_key = Some(info.host_key);
            device.last_used = now;
            devices.push(device);
        }
        self.save_device_list(devices);
    }

    fn active_session_preferences(&self) -> SessionPreferences {
        SessionPreferences {
            clipboard_sync: self.clipboard_sync,
            audio_enabled: self.audio_enabled,
            mic_enabled: self.mic_enabled,
            av_sync_enabled: self.av_sync_enabled,
            view_mode: self.view_mode,
        }
    }

    fn persist_connected_device(
        &mut self,
        code: String,
        remote: RemoteSnapshot,
        quality: QualitySettings,
        credentials: ConnectedCredentials,
        preferences: SessionPreferences,
    ) {
        self.forget_closed_code(&code);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as i64);
        let device = connected_device(
            self.saved_devices.iter().find(|device| device.code == code),
            code.clone(),
            &remote,
            quality,
            credentials,
            preferences,
            now,
        );
        self.saved_devices.retain(|device| device.code != code);
        self.saved_devices.push(device);
        let result = self.host_backend.as_ref().map_or_else(
            || Ok(self.saved_devices.clone()),
            |host| host.save_devices(self.saved_devices.clone()),
        );
        match result {
            Ok(devices) => self.saved_devices = devices,
            Err(error) => {
                self.remote.status = tr!(
                    self.details.lang,
                    format!("设备已连接，但保存失败：{error:#}"),
                    format!("Connected, but saving the device failed: {error:#}")
                )
            }
        }
    }

    fn set_quality(&mut self, settings: QualitySettings) {
        let settings = settings.sanitized();
        if settings == self.quality {
            return;
        }
        self.quality = settings;
        if let Some(backend) = &self.controller_backend {
            backend.update_quality(settings);
        }
        let mut devices = self.saved_devices.clone();
        if let Some(device) = devices.iter_mut().find(|device| device.code == self.code) {
            device.quality = Some(settings);
            self.save_device_list(devices);
        }
    }

    fn set_enhance(&mut self, level: EnhanceLevel) {
        if level == self.enhance {
            return;
        }
        self.enhance = level;
        self.enhance_error = None;
        if let Some(backend) = &self.controller_backend {
            backend.set_enhance(level);
        }
        for tab in &self.controller_tabs {
            tab.backend.set_enhance(level);
        }
        if let Err(error) = airhand_lib::native_frontend::set_display_enhancement(level.as_str()) {
            self.enhance_error = Some(tr!(
                self.details.lang,
                format!("画面增强设置保存失败：{error}"),
                format!("Couldn't save picture enhancement: {error}")
            ));
        }
    }

    fn set_local_cursor(&mut self, enabled: bool) {
        if enabled == self.local_cursor {
            return;
        }
        self.local_cursor = enabled;
        self.local_cursor_error = None;
        if let Some(backend) = &self.controller_backend {
            backend.set_local_cursor(enabled);
        }
        for tab in &self.controller_tabs {
            tab.backend.set_local_cursor(enabled);
        }
        if let Err(error) = airhand_lib::native_frontend::set_display_local_cursor(enabled) {
            self.local_cursor_error = Some(tr!(
                self.details.lang,
                format!("本地光标设置保存失败：{error}"),
                format!("Couldn't save the local cursor setting: {error}")
            ));
        }
    }

    fn effective_quality_settings(&self) -> QualitySettings {
        self.quality
    }

    fn toggle_clipboard_sync(&mut self) {
        self.clipboard_sync = !self.clipboard_sync;
        if let Some(backend) = &self.controller_backend {
            backend.set_clipboard_sync(self.clipboard_sync);
        }
        self.persist_active_preferences();
    }

    fn type_clipboard(&self) {
        if let Some(backend) = &self.controller_backend {
            backend.type_clipboard();
        }
    }

    fn toggle_audio(&mut self) {
        self.audio_enabled = !self.audio_enabled;
        if let Some(backend) = &self.controller_backend {
            backend.set_audio(self.audio_enabled);
        }
        self.persist_active_preferences();
    }

    fn toggle_av_sync(&mut self) {
        self.av_sync_enabled = !self.av_sync_enabled;
        if let Some(backend) = &self.controller_backend {
            backend.set_av_sync(self.av_sync_enabled);
        }
        self.persist_active_preferences();
    }

    fn toggle_mic(&mut self) {
        self.mic_enabled = !self.mic_enabled;
        if let Some(backend) = &self.controller_backend {
            backend.set_mic(self.mic_enabled);
        }
        self.persist_active_preferences();
    }

    fn toggle_view_mode(&mut self) {
        self.view_mode = match self.view_mode {
            ViewMode::Fit => ViewMode::Original,
            ViewMode::Original => ViewMode::Fit,
        };
        if let Some(backend) = &self.controller_backend {
            backend.set_view_mode(self.view_mode);
        }
        self.persist_active_preferences();
    }

    fn copy_host_code(&mut self, kind: HostCopyKind) {
        let value = match kind {
            HostCopyKind::ControlCode => self.host.code.map(|code| format!("{code:06}")),
            HostCopyKind::PairingCode => self.host.pairing.clone(),
        };
        let Some(value) = value else {
            return;
        };
        self.pending_host_actions
            .push_back(HostAction::SetClipboard(value));
        self.host_copy_feedback = Some((kind, std::time::Instant::now() + COPY_FEEDBACK_DURATION));
        let wake = self.ui_wake.clone();
        std::thread::spawn(move || {
            std::thread::sleep(COPY_FEEDBACK_DURATION);
            wake();
        });
    }

    fn host_commands_ready(&self) -> bool {
        self.host_backend.is_some() && self.host.service.is_none_or(|service| service.connected)
    }

    fn request_host_command(&mut self, command: HostDestructiveAction) {
        if !self.host_commands_ready() {
            self.settings_open = false;
            self.request_mode(AppMode::Host);
            self.pending_host_actions
                .push_back(HostAction::Window(WindowCommand::Show));
            return;
        }
        self.open_host_command_confirmation(command);
    }

    fn open_host_command_confirmation(&mut self, command: HostDestructiveAction) {
        self.pending_host_command = Some(command);
        self.host_command_confirm = true;
    }

    fn execute_host_command(&mut self) {
        let Some(command) = self.pending_host_command.take() else {
            return;
        };
        self.host_command_confirm = false;
        let Some(host) = &self.host_backend else {
            return;
        };
        match command {
            HostDestructiveAction::NewControlCode => host.new_control_code(),
            HostDestructiveAction::ForgetPaired => host.forget_paired(),
        }
    }

    fn change_startup(&mut self, on: bool) {
        if self.startup_pending {
            return;
        }
        self.startup_pending = true;
        self.startup_error = None;
        let sender = self.startup_tx.clone();
        let wake = self.ui_wake.clone();
        if let Some(host) = &self.host_backend
            && host.service_mode()
        {
            let _ = sender.send(host.set_startup(on));
            wake();
            return;
        }
        std::thread::spawn(move || {
            let result = airhand_lib::native_frontend::set_startup(on);
            let _ = sender.send(result);
            wake();
        });
    }

    #[cfg(target_os = "macos")]
    fn request_uninstall(&mut self) {
        if !self.uninstall_available || self.uninstall_pending {
            return;
        }
        self.uninstall_confirm = true;
        self.pending_host_actions
            .push_back(HostAction::Window(WindowCommand::Show));
    }

    #[cfg(target_os = "macos")]
    fn begin_uninstall(&mut self) {
        self.uninstall_confirm = false;
        let Some(plan) = macos_uninstall::Plan::current(self.details.config_path.as_deref()) else {
            self.uninstall_available = false;
            return;
        };

        self.close_grid();
        for tab in self.controller_tabs.drain(..) {
            tab.backend.disconnect();
        }
        if let Some(backend) = self.controller_backend.take() {
            backend.disconnect();
        }
        self.surface_selector = None;
        self.controller_hub = None;
        self.host_backend = None;
        self.uninstall_pending = true;
        self.uninstall_failures = None;

        let sender = self.uninstall_tx.clone();
        let wake = self.ui_wake.clone();
        std::thread::spawn(move || {
            let failures = plan.run();
            let _ = sender.send(failures);
            wake();
        });
    }

    #[cfg(target_os = "macos")]
    fn finish_uninstall(&mut self) {
        if let Some(desktop) = &self.desktop {
            desktop.handle().set_close_to_tray(false);
        }
        self.pending_host_actions
            .push_back(HostAction::Window(WindowCommand::Close));
    }

    fn handle_desktop_event(&mut self, event: DesktopEvent) -> bool {
        match event {
            DesktopEvent::Session(_) => false,
            DesktopEvent::Menu { id, .. } => match id.as_str() {
                "to_host" => {
                    self.request_mode(AppMode::Host);
                    self.settings_open = false;
                    self.pending_host_actions
                        .push_back(HostAction::Window(WindowCommand::Show));
                    true
                }
                "to_controller" => {
                    self.set_mode(AppMode::Controller);
                    self.settings_open = false;
                    self.pending_host_actions
                        .push_back(HostAction::Window(WindowCommand::Show));
                    true
                }
                "settings" => {
                    self.server_panel_open = false;
                    self.settings_open = true;
                    self.config_path_copy_expires_at = None;
                    self.pending_host_actions
                        .push_back(HostAction::Window(WindowCommand::Show));
                    true
                }
                #[cfg(target_os = "macos")]
                "uninstall" => {
                    self.request_uninstall();
                    true
                }
                "copy_code" => {
                    self.copy_host_code(HostCopyKind::ControlCode);
                    false
                }
                "copy_pairing" => {
                    self.copy_host_code(HostCopyKind::PairingCode);
                    false
                }
                "new_code" => {
                    self.request_host_command(HostDestructiveAction::NewControlCode);
                    true
                }
                "forget_paired" => {
                    self.request_host_command(HostDestructiveAction::ForgetPaired);
                    true
                }
                "new_pairing" => {
                    if self.host_commands_ready() {
                        if let Some(host) = &self.host_backend {
                            host.new_pairing_code();
                        }
                        false
                    } else {
                        self.settings_open = false;
                        self.request_mode(AppMode::Host);
                        self.pending_host_actions
                            .push_back(HostAction::Window(WindowCommand::Show));
                        true
                    }
                }
                "kick_all" => {
                    if self.host_commands_ready() {
                        if let Some(host) = &self.host_backend {
                            host.kick_all();
                        }
                        false
                    } else {
                        self.settings_open = false;
                        self.request_mode(AppMode::Host);
                        self.pending_host_actions
                            .push_back(HostAction::Window(WindowCommand::Show));
                        true
                    }
                }
                "lang_zh" => {
                    self.set_language(Lang::Zh);
                    true
                }
                "lang_en" => {
                    self.set_language(Lang::En);
                    true
                }
                _ => false,
            },
            DesktopEvent::TrayUnavailable => {
                self.tray_available = false;
                true
            }
            DesktopEvent::NotificationFailed(_) | DesktopEvent::NotificationActivated(_) => false,
        }
    }

    fn set_appearance(&mut self, appearance: Appearance) {
        self.appearance = appearance;
        self.appearance_save_failed = self
            .details
            .config_path
            .as_deref()
            .is_none_or(|config_path| appearance.save(config_path).is_err());
    }

    fn set_language(&mut self, lang: Lang) {
        self.details.lang = lang;
        airhand_lib::native_frontend::set_language(lang);
    }

    fn config_path_copy_active(&self) -> bool {
        self.config_path_copy_expires_at
            .is_some_and(|expires_at| std::time::Instant::now() < expires_at)
    }

    fn copy_config_path(&mut self) {
        let Some(path) = self.details.config_path.clone() else {
            return;
        };
        self.pending_host_actions
            .push_back(HostAction::SetClipboard(path));
        self.config_path_copy_expires_at = Some(std::time::Instant::now() + COPY_FEEDBACK_DURATION);
        let wake = self.ui_wake.clone();
        std::thread::spawn(move || {
            std::thread::sleep(COPY_FEEDBACK_DURATION);
            wake();
        });
    }

    fn active_controller_session_count(&self) -> usize {
        let current = usize::from(controller_session_active(
            &self.code,
            self.session,
            &self.remote,
            self.retry_at,
        ));
        current
            + self
                .controller_tabs
                .iter()
                .filter(|tab| {
                    controller_session_active(&tab.code, tab.session, &tab.remote, tab.retry_at)
                })
                .count()
    }

    fn controller_tab_id_for_label(&self, label: &str) -> Option<u64> {
        let active_draft = controller_workspace_is_draft(&self.code, self.session, &self.remote);
        let active_label = session_tab_accessibility_label(
            &controller_session_title(
                &self.code,
                &self.remote,
                &self.saved_devices,
                self.details.lang,
            ),
            &self.code,
            session_state_label(&self.remote, self.session, self.details.lang),
            active_draft,
        );
        if label == active_label {
            return Some(self.active_tab_id);
        }
        self.controller_tabs.iter().find_map(|tab| {
            let draft = controller_workspace_is_draft(&tab.code, tab.session, &tab.remote);
            let tab_label = session_tab_accessibility_label(
                &controller_session_title(
                    &tab.code,
                    &tab.remote,
                    &self.saved_devices,
                    self.details.lang,
                ),
                &tab.code,
                session_state_label(&tab.remote, tab.session, self.details.lang),
                draft,
            );
            (label == tab_label).then_some(tab.id)
        })
    }

    fn request_mode(&mut self, mode: AppMode) {
        self.close_after_host_switch = false;
        if mode == AppMode::Host && self.mode == AppMode::Controller {
            let sessions = self.active_controller_session_count();
            if sessions > 0 {
                self.to_host_session_count = sessions;
                self.to_host_confirm = true;
                return;
            }
            self.switch_to_host();
            return;
        }
        self.to_host_confirm = false;
        self.to_host_session_count = 0;
        self.set_mode(mode);
    }

    /// Prepare a user-requested window close without leaving a controller
    /// session running invisibly in the tray.
    fn request_close_to_tray(&mut self) -> bool {
        #[cfg(target_os = "macos")]
        if self.uninstall_pending {
            return false;
        }

        if self.mode != AppMode::Controller {
            return false;
        }
        let sessions = self.active_controller_session_count();
        if sessions > 0 {
            self.close_after_host_switch = true;
            self.to_host_session_count = sessions;
            self.to_host_confirm = true;
            return true;
        }
        self.switch_to_host();
        false
    }

    fn confirm_switch_to_host(&mut self) {
        let close_after_switch = std::mem::take(&mut self.close_after_host_switch);
        self.switch_to_host();
        if close_after_switch {
            self.pending_host_actions
                .push_back(HostAction::Window(WindowCommand::Close));
        }
    }

    fn cancel_switch_to_host(&mut self) {
        self.close_after_host_switch = false;
        self.to_host_confirm = false;
        self.to_host_session_count = 0;
    }

    fn switch_to_host(&mut self) {
        self.to_host_confirm = false;
        self.to_host_session_count = 0;
        self.close_grid();
        for tab in self.controller_tabs.drain(..) {
            tab.backend.disconnect();
        }
        self.closed_tabs.clear();
        self.disconnect();
        self.mouse_lock_hinted_tabs.clear();
        self.mouse_lock_hint = None;
        self.code.clear();
        self.pairing.clear();
        self.quality = preferred_quality_settings();
        self.remembered_session = None;
        self.retry_signal_seen = 0;
        self.clipboard_sync = true;
        self.audio_enabled = true;
        self.tab_order.clear();
        self.tab_order.push(self.active_tab_id);
        self.set_mode(AppMode::Host);
    }

    fn set_mode(&mut self, mode: AppMode) {
        self.server_panel_open = false;
        if mode != AppMode::Controller {
            self.close_grid();
        }
        self.mode = mode;
        if let Some(backend) = &self.controller_backend {
            backend.set_visible(mode == AppMode::Controller);
            backend.set_foreground(mode == AppMode::Controller);
        }
    }
}

impl Application {
    fn theme(&self) -> Theme {
        self.appearance.theme()
    }

    #[component]
    #[rustfmt::skip]
    fn show_content(&mut self, cx: &mut Ui<'_>) {
        let immersive = !self.terminal.borrow().shown && immersive_remote_visible(self);
        column().width_percent(100.).height_percent(100.).background(Color::Surface).show(cx, |cx| {
            if !immersive {
                title_bar(cx, self);
            }
            let terminal_visible = !self.settings_open && self.terminal.borrow().shown;
            self.terminal.borrow_mut().active_surface = terminal_visible;
            if self.settings_open {
                settings_view(cx, self);
            } else if terminal_visible {
                terminal::view(cx, self);
            } else if self.grid_open {
                controller_grid_view(cx, self);
            } else if controller_workspace_visible(&self.code, self.session, &self.remote) {
                remote_view(cx, self);
            } else {
                home_view(cx, self);
            }
            if !immersive && self.app_menu_open {
                if popover_dismiss_layer(
                    cx,
                    tr!(
                        self.details.lang,
                        "点击外部关闭设置菜单",
                        "Dismiss settings menu by clicking outside"
                    ),
                    f64::from(TITLE_POPOVER_TOP),
                    0.,
                ) {
                    self.close_app_menu();
                }
                app_menu_panel(cx, self);
            }
            if !immersive && self.server_panel_open {
                if popover_dismiss_layer(
                    cx,
                    tr!(
                        self.details.lang,
                        "点击外部关闭服务器详情",
                        "Dismiss server details by clicking outside"
                    ),
                    f64::from(TITLE_POPOVER_TOP),
                    0.,
                ) {
                    self.server_panel_open = false;
                    self.request_remote_focus();
                }
                server_status_panel(cx, self);
            }
        });
        to_host_confirmation(cx, self);
        host_command_confirmation(cx, self);
        macos_uninstall_confirmation(cx, self);
        macos_uninstall_result(cx, self);
    }
}

#[component]
#[rustfmt::skip]
fn controller_tabs_bar(cx: &mut Ui, app: &mut Application) {
    let lang = app.details.lang;
    let mut tabs = app.controller_tabs.iter().map(|tab| {
        let label = controller_session_title(&tab.code, &tab.remote, &app.saved_devices, lang);
        let draft = controller_workspace_is_draft(&tab.code, tab.session, &tab.remote);
        let state = session_state_label(&tab.remote, tab.session, lang).to_owned();
        (tab.id, label, tab.session, tab.remote.phase, tab.code.clone(), draft, state)
    }).collect::<Vec<_>>();
    let active_label = controller_session_title(&app.code, &app.remote, &app.saved_devices, lang);
    let active_state = session_state_label(&app.remote, app.session, lang).to_owned();
    tabs.push((
        app.active_tab_id,
        active_label,
        app.session,
        app.remote.phase,
        app.code.clone(),
        controller_workspace_is_draft(&app.code, app.session, &app.remote),
        active_state,
    ));
    // The Home button already represents the connection draft.
    tabs.retain(|tab| !tab.5);
    tabs.sort_by_key(|tab| {
        app.tab_order
            .iter()
            .position(|tab_id| *tab_id == tab.0)
            .unwrap_or(usize::MAX)
    });
    let tab_count = tabs.len();
    let session_count = app.controller_session_count();
    let grid_tab_visible = app.grid_tab_visible();
    let mut select = None;
    let mut close = None;
    let mut add = false;
    let mut reopen = false;
    let mut toggle_grid = false;
    let mut move_active = 0;
    let movable_tabs = app
        .tab_order
        .iter()
        .filter(|tab_id| !app.tab_is_draft(**tab_id))
        .copied()
        .collect::<Vec<_>>();
    let active_position = movable_tabs
        .iter()
        .position(|tab_id| *tab_id == app.active_tab_id)
        .unwrap_or_default();
    let active_is_draft = app.tab_is_draft(app.active_tab_id);
    let active_tab_position = tabs
        .iter()
        .position(|tab| tab.0 == app.active_tab_id)
        .unwrap_or_default();
    let visible_range = tab_strip_window(
        tabs.len(),
        active_tab_position,
        tab_strip_capacity(cx.viewport_width()),
    );
    let previous_hidden = visible_range.start.checked_sub(1).map(|index| tabs[index].0);
    let next_hidden = (visible_range.end < tabs.len()).then(|| tabs[visible_range.end].0);
    row().width(0.).grow(1.).min_width(0.).height(32.).gap(6.).align(Align::Center).show(cx, |cx| {
        row().width(0.).grow(1.).min_width(0.).gap(4.).clip(true).show(cx, |cx| {
            if grid_tab_visible
                && button(format!("▦ {session_count}")).height(28.)
                    .aria_label(tr!(lang, format!("多屏总览，{session_count} 台设备"), format!("Device grid, {session_count} devices")))
                    .primary_if(app.grid_open).show(cx).clicked()
            {
                toggle_grid = true;
            }
            if let Some(id) = previous_hidden
                && button("‹").height(28.).aria_label(tr!(lang, "显示左侧隐藏标签", "Show previous hidden tab")).show(cx).clicked()
            {
                select = Some(id);
            }
            for (id, label, session, phase, code, draft, state) in &tabs[visible_range.clone()] {
                row().key(*id).height(28.).gap(4.).align(Align::Center).show(cx, |cx| {
                    let prefix = session_tab_prefix(*session, *phase);
                    let interaction = draggable_tab(
                        cx,
                        format!("{prefix}{label}"),
                        session_tab_accessibility_label(label, code, state, *draft),
                        *id == app.active_tab_id,
                        !*draft,
                    );
                    if interaction.press_started {
                        select = Some(*id);
                    }
                    if interaction.clicked {
                        select = Some(*id);
                    }
                    if interaction.move_direction != 0 {
                        move_active = interaction.move_direction;
                        select = Some(*id);
                    }
                    if (tab_count > 1 || !*draft)
                        && button("×").height(28.)
                            .aria_label(session_tab_close_accessibility_label(label, code, *draft, lang)).show(cx).clicked()
                    {
                        close = Some(*id);
                    }
                });
            }
            if let Some(id) = next_hidden
                && button("›").height(28.).aria_label(tr!(lang, "显示右侧隐藏标签", "Show next hidden tab")).show(cx).clicked()
            {
                select = Some(id);
            }
            if button("＋").height(28.)
                .aria_label(tr!(lang, "新建连接（Ctrl+T）", "New connection (Ctrl+T)")).show(cx).clicked() { add = true; }
        });
        if movable_tabs.len() > 1 || (tab_count > 1 && !active_is_draft) {
            if button("←").height(28.).disabled(active_is_draft || active_position == 0).aria_label(tr!(lang, "向左移动当前标签", "Move current tab left")).show(cx).clicked() { move_active = -1; }
            if button("→").height(28.).disabled(active_is_draft || active_position + 1 >= movable_tabs.len()).aria_label(tr!(lang, "向右移动当前标签", "Move current tab right")).show(cx).clicked() { move_active = 1; }
        }
        if !app.closed_tabs.is_empty() && button(tr!(lang, "重开", "Reopen")).height(28.)
            .aria_label(tr!(lang, "重新打开最近关闭的连接（Ctrl+Shift+T）", "Reopen the last closed connection (Ctrl+Shift+T)")).show(cx).clicked() { reopen = true; }
    });
    if move_active != 0 || select.is_some() { cx.request_rebuild(); }
    if let Some(id) = close {
        app.close_tab(id);
    } else if move_active != 0 {
        if let Some(id) = select {
            app.select_tab(id);
        }
        app.move_tab(app.active_tab_id, move_active);
    } else if let Some(id) = select {
        app.select_tab(id);
    } else if toggle_grid {
        if app.grid_open { app.close_grid(); } else { app.open_grid(); }
    } else if reopen {
        app.reopen_last_tab();
    } else if add {
        app.new_tab();
    }
}

fn tab_strip_capacity(viewport_width: f32) -> usize {
    ((viewport_width - 280.).max(0.) / 180.).floor().max(1.) as usize
}

fn tab_strip_window(
    count: usize,
    active_position: usize,
    capacity: usize,
) -> std::ops::Range<usize> {
    let capacity = capacity.max(1).min(count.max(1));
    let active = active_position.min(count.saturating_sub(1));
    let start = active
        .saturating_add(1)
        .saturating_sub(capacity)
        .min(count.saturating_sub(capacity));
    start..(start + capacity).min(count)
}

fn draggable_tab(
    cx: &mut Ui<'_>,
    label: String,
    accessibility_label: String,
    selected: bool,
    draggable: bool,
) -> TabInteraction {
    let response = drag_area(accessibility_label)
        .activate_on_click()
        .width(128.)
        .height(28.)
        .max_width(150.)
        .padding_x(10.)
        .center()
        .radius(8.)
        .background(if selected {
            Color::Accent
        } else {
            Color::Control
        })
        .show(cx, |cx| {
            text(label)
                .font_size(12.)
                .ellipsis(true)
                .color(if selected {
                    Color::OnAccent
                } else {
                    Color::Foreground
                })
                .show(cx);
        });
    let (move_direction, suppress_click, press_started) =
        cx.local(TabDragState::default, |state, cx| {
            state.sample(
                response.pressed,
                cx.pointer_position().map(|p| (p.x, p.y)),
                draggable,
            )
        });
    TabInteraction {
        clicked: (response.clicked || response.ended == Some(DragEnd::Released)) && !suppress_click,
        press_started,
        move_direction,
    }
}

#[component]
#[rustfmt::skip]
fn controller_grid_view(cx: &mut Ui, app: &mut Application) {
    let bar = appearance::chrome(*cx.theme());
    let lang = app.details.lang;
    let mut sessions = app.controller_tabs.iter().filter(|tab| !tab.code.is_empty()).map(|tab| {
        (tab.id, grid_session_label(&tab.code, &tab.remote, tab.session, lang))
    }).collect::<Vec<_>>();
    if !app.code.is_empty() || app.session != SessionState::Idle {
        sessions.push((app.active_tab_id, grid_session_label(&app.code, &app.remote, app.session, lang)));
    }
    sessions.sort_by_key(|(id, _)| app.tab_order.iter().position(|tab_id| tab_id == id).unwrap_or(usize::MAX));
    let count = sessions.len();
    let compact = cx.viewport_width() < 800.;
    let mut action = None;
    row().height(42.).shrink(0.).padding_x(if compact { 12. } else { 18. }).align(Align::Center).gap(10.).background(bar).show(cx, |cx| {
        text(tr!(lang, format!("{count} 台设备"), format!("{count} devices"))).font_size(12.).weight(680).show(cx);
        text(tr!(lang, "点击画面进入控制", "Select a screen to control it")).font_size(10.).color(Color::Muted).show(cx);
    });
    column().key("video").width_percent(100.).height(0.).grow(1.).min_height(320.)
        .padding(10.).background(Color::Panel).clip(true).position(Position::Relative).show(cx, |cx| {
        if let Some(surface) = &app.surface { hosted(surface).width_full().height_full().show(cx); }
        action = grid_action_overlay(cx, &sessions, lang);
    });
    if let Some(action) = action {
        app.apply_grid_action(action);
    }
}

fn grid_column_count(total: usize) -> usize {
    match total {
        0 | 1 => 1,
        2..=4 => 2,
        5..=9 => 3,
        _ => 4,
    }
}

#[component]
#[rustfmt::skip]
fn grid_action_overlay(cx: &mut Ui, sessions: &[(u64, String)], lang: Lang) -> Option<remote::GridAction> {
    let mut action = None;
    let columns = grid_column_count(sessions.len() + 1);
    grid().absolute(0., 0.).width_percent(100.).height_percent(100.).grid_columns(vec![Track::Fr(1.); columns])
        .grid_auto_rows([Track::Fr(1.)]).gap(10.).show(cx, |cx| {
        for (id, label) in sessions {
            cx.keyed(*id, |cx| {
                column().width_percent(100.).height_percent(100.).position(Position::Relative)
                    .radius(8.).show(cx, |cx| {
                    let open = tr!(lang, format!("打开 {label}"), format!("Open {label}"));
                    if button_base(open).width_percent(100.).height_percent(100.)
                        .show_children(cx, |_cx| {}).response.clicked() {
                        action = Some(remote::GridAction::Select(*id));
                    }
                    let close = tr!(lang, format!("断开 {label}"), format!("Disconnect {label}"));
                    if button_base(close).absolute_bottom_right(0.,0.)
                        .width(36.).height(28.).show_children(cx, |_cx| {}).response.clicked() {
                        action = Some(remote::GridAction::Close(*id));
                    }
                });
            });
        }
        column().width_percent(100.).height_percent(100.).radius(8.)
            .show(cx, |cx| {
            if button_base(tr!(lang, "添加设备", "Add device"))
                .width_percent(100.).height_percent(100.).show_children(cx, |_cx| {}).response.clicked() {
                action = Some(remote::GridAction::Add);
            }
        });
    });
    action
}

const TITLE_BAR_HEIGHT: f32 = 40.;
const TITLE_POPOVER_TOP: f32 = TITLE_BAR_HEIGHT + 4.;

#[component]
#[rustfmt::skip]
fn title_bar(cx: &mut Ui, app: &mut Application) {
    let bar = appearance::chrome(*cx.theme());
    let lang = app.details.lang;
    let session_visible = controller_workspace_visible(&app.code, app.session, &app.remote);
    let terminal_shown = app.terminal.borrow().shown;
    let home_active = !app.settings_open && !app.grid_open && !session_visible && !terminal_shown;
    row().height(TITLE_BAR_HEIGHT).shrink(0.).padding_x(8.).align(Align::Center).gap(10.)
        .background(bar).border(1., Color::Border).show(cx, |cx| {
        let has_sessions = session_visible || !app.controller_tabs.is_empty();
        if button_base(tr!(lang, "主页", "Home")).height(30.).padding_x(9.).radius(8.).selected(home_active)
            .background(if home_active { Color::Panel } else { bar }).hover_background(Color::Control)
            .show_children(cx, |cx| {
                row().align(Align::Center).gap(7.).show(cx, |cx| {
                    svg(&LOGO).size(16., 16.).show(cx);
                    text(if has_sessions { tr!(lang, "主页", "Home") } else { APP_NAME }).font_size(12.).weight(650).show(cx);
                });
            }).response.clicked() {
            app.close_grid();
            app.terminal.borrow_mut().shown = false;
            if session_visible {
                app.new_tab();
            }
            app.settings_open = false;
            app.close_app_menu();
            app.server_panel_open = false;
        }
        let terminals = app.terminal.borrow().tabs()
            .map(|(code, label, selected)| (code.to_owned(), label.to_owned(), selected)).collect::<Vec<_>>();
        if !terminals.is_empty() && !app.settings_open {
            let capacity = ((cx.viewport_width() * 0.45 - 80.) / 142.).floor().max(1.) as usize;
            let selected = terminals.iter().position(|tab| tab.2).unwrap_or_default();
            let visible = tab_strip_window(terminals.len(), selected, capacity);
            row().gap(4.).align(Align::Center).show(cx, |cx| {
                if let Some(previous) = visible.start.checked_sub(1)
                    && button("‹").height(28.).aria_label(tr!(lang, "上一个终端", "Previous terminal")).show(cx).clicked() {
                    app.terminal.borrow_mut().select(&terminals[previous].0);
                    cx.request_rebuild();
                }
                for (code, label, selected) in &terminals[visible.clone()] {
                    row().key(code).height(28.).gap(4.).align(Align::Center).show(cx, |cx| {
                        if button(label.as_str()).icon(&TERMINAL_ICON).max_width(112.).height(28.).primary_if(*selected)
                            .aria_label(tr!(lang, format!("远程终端 · {label}"), format!("Remote terminal · {label}"))).show(cx).clicked() {
                            app.terminal.borrow_mut().select(code);
                            app.server_panel_open = false;
                            cx.request_rebuild();
                        }
                        if button("×").height(28.)
                            .aria_label(tr!(lang, format!("关闭终端 · {label}"), format!("Close terminal · {label}"))).show(cx).clicked() {
                            app.terminal.borrow_mut().close(code);
                            cx.request_rebuild();
                        }
                    });
                }
                if let Some((code, _, _)) = terminals.get(visible.end)
                    && button("›").height(28.).aria_label(tr!(lang, "下一个终端", "Next terminal")).show(cx).clicked() {
                    app.terminal.borrow_mut().select(code);
                    cx.request_rebuild();
                }
            });
        }
        if !app.settings_open && (app.grid_open || session_visible || !app.controller_tabs.is_empty() || !app.closed_tabs.is_empty()) {
            controller_tabs_bar(cx, app);
        } else {
            row().grow(1.).show(cx, |_| {});
        }
        row().shrink(0.).justify(Justify::End).align(Align::Center).gap(8.).show(cx, |cx| {
            if app.settings_open {
                if button(tr!(lang, "返回", "Back")).height(32.).primary().show(cx).clicked() {
                    app.settings_open = false;
                    app.config_path_copy_expires_at = None;
                    if app.mode == AppMode::Controller
                        && app.session == SessionState::Connected
                        && app.remote.phase == RemotePhase::Connected
                    {
                        app.request_remote_focus();
                    } else {
                        app.focus_app_menu = false;
                        app.settings_focus_epoch = app.settings_focus_epoch.wrapping_add(1);
                    }
                }
            } else if app.grid_open {
                server_status_button(cx, app, lang);
                if button(tr!(lang, "返回当前设备", "Back to current")).height(32.).show(cx).clicked() {
                    app.close_grid();
                }
            } else {
                server_status_button(cx, app, lang);
                if button_base(tr!(lang, "快捷菜单", "Quick menu"))
                    .aria_expanded(app.app_menu_open).width(32.).height(32.).radius(8.)
                    .background(if app.app_menu_open { Color::Selection } else { bar })
                    .hover_background(Color::Control)
                    .show_children(cx, |cx| {
                        row().width_full().height_percent(100.).align(Align::Center).justify(Justify::Center).gap(3.).show(cx, |cx| {
                            for dot in 0..3 {
                                column().key(dot).width(3.).height(3.).radius(2.).background(Color::Foreground).show(cx, |_| {});
                            }
                        });
                    }).response.clicked() {
                    if app.app_menu_open {
                        app.close_app_menu();
                    } else {
                        app.server_panel_open = false;
                        app.app_menu_open = true;
                        app.app_menu_shortcuts_open = false;
                        app.config_path_copy_expires_at = None;
                    }
                }
                settings_button(cx, app, lang);
            }
        });
    });
}

#[component]
fn settings_button(cx: &mut Ui, app: &mut Application, lang: Lang) {
    let bar = appearance::chrome(*cx.theme());
    let response = button_base(tr!(lang, "设置", "Settings"))
        .height(32.)
        .width(32.)
        .radius(8.)
        .hover_background(Color::Control)
        .background(bar)
        .show_children(cx, |cx| {
            row()
                .width_percent(100.)
                .height_percent(100.)
                .align(Align::Center)
                .justify(Justify::Center)
                .show(cx, |cx| {
                    svg(&SETTINGS_ICON)
                        .size(17., 17.)
                        .color(Color::Foreground)
                        .show(cx);
                });
        })
        .response;
    if response.clicked() {
        app.server_panel_open = false;
        app.app_menu_open = false;
        app.app_menu_shortcuts_open = false;
        app.config_path_copy_expires_at = None;
        app.settings_open = true;
    }
}

#[component]
#[rustfmt::skip]
fn app_menu_panel(cx: &mut Ui, app: &mut Application) {
    let lang = app.details.lang;
    let width = (cx.viewport_width() - 32.).min(390.);
    let max_height = (cx.viewport_size()[1] - 70.).max(220.);
    let mut open_full_settings = false;
    let mut switch_to_host = false;
    scroll().fit_content().absolute_right(8.,TITLE_POPOVER_TOP).width(width).max_height(max_height)
        .padding(14.).gap(11.).radius(16.).background(Color::Panel).border(1., Color::Border)
        .elevation(Elevation::PANEL).show(cx, |cx| {
        column().width_full().gap(11.).show(cx, |cx| {
        row().align(Align::Center).gap(11.).show(cx, |cx| {
            svg(&LOGO).size(34., 34.).show(cx);
            column().width(0.).grow(1.).gap(2.).show(cx, |cx| {
                text(APP_NAME).font_size(15.).weight(730).show(cx);
                column().width_percent(100.).show(cx, |cx| text(tr!(lang,
                    format!("版本 {}", if app.details.version.is_empty() { "—" } else { app.details.version.as_str() }),
                    format!("Version {}", if app.details.version.is_empty() { "—" } else { app.details.version.as_str() })
                )).font_size(9.).color(Color::Muted).ellipsis(true).show(cx));
            });
        });

        column().padding(11.).gap(8.).radius(11.).background(Color::Surface).border(1., Color::Border).show(cx, |cx| {
            row().align(Align::Center).gap(10.).show(cx, |cx| {
                text(tr!(lang, "设备名称", "Device name")).font_size(10.).color(Color::Muted).show(cx);
                column().width(0.).grow(1.).show(cx, |cx| text(if app.details.hostname.is_empty() { tr!(lang, "本机", "This computer") } else { app.details.hostname.as_str() }).font_size(10.).weight(650).ellipsis(true).show(cx));
            });
            row().align(Align::Center).gap(8.).show(cx, |cx| {
                text(tr!(lang, "界面语言", "Language")).font_size(10.).color(Color::Muted).grow(1.).show(cx);
                if button("中文").height(28.).primary_if(lang == Lang::Zh).show(cx).clicked() { app.set_language(Lang::Zh); }
                if button("EN").height(28.).primary_if(lang == Lang::En).show(cx).clicked() { app.set_language(Lang::En); }
            });
            if let Some(path) = app.details.config_path.as_ref() {
                let mut copy_path = false;
                row().align(Align::Center).gap(8.).show(cx, |cx| {
                    text(tr!(lang, "配置文件", "Config file")).font_size(10.).color(Color::Muted).grow(1.).show(cx);
                    if button(if app.config_path_copy_active() { tr!(lang, "已复制", "Copied") } else { tr!(lang, "复制路径", "Copy path") })
                        .height(28.).show(cx).clicked() {
                        copy_path = true;
                    }
                });
                column().width_percent(100.).show(cx, |cx| text(path.as_str()).font_size(9.).color(Color::Muted).ellipsis(true).show(cx));
                if copy_path {
                    app.copy_config_path();
                }
            }
        });

        if app.mode == AppMode::Controller {
            let switch_label = tr!(lang, "切换为被控端", "Switch to host");
            let switch_hint = tr!(lang,
                "关闭控制台，让这台电脑可以被别人控制",
                "Close the console and let others control this computer"
            );
            if button_base(tr!(lang,
                    "切换为被控端；活动会话会先确认",
                    "Switch to host; active sessions require confirmation"
                ))
                .width_percent(100.).min_height(52.).padding_x(12.).padding_y(8.)
                .radius(10.).background(Color::Control)
                .show_children(cx, |cx| {
                    column().width_percent(100.).gap(2.).show(cx, |cx| {
                        text(switch_label).font_size(11.).weight(650).show(cx);
                        column().width_percent(100.).show(cx, |cx| text(switch_hint).font_size(9.).color(Color::Muted).show(cx));
                    });
                }).response.clicked() {
                switch_to_host = true;
            }
            let shortcuts_label = tr!(lang, "键盘快捷键", "Keyboard shortcuts");
            let shortcuts_hint = tr!(lang,
                "没有在操作远程电脑时可用",
                "Available when you're not controlling a remote computer"
            );
            if button_base(shortcuts_label)
                .aria_expanded(app.app_menu_shortcuts_open).width_percent(100.).min_height(52.)
                .padding_x(12.).padding_y(8.).radius(10.).background(Color::Control)
                .show_children(cx, |cx| {
                    column().width_percent(100.).gap(2.).show(cx, |cx| {
                        text(shortcuts_label).font_size(11.).weight(650).show(cx);
                        column().width_percent(100.).show(cx, |cx| text(shortcuts_hint).font_size(9.).color(Color::Muted).show(cx));
                    });
                })
                .response.clicked() {
                app.app_menu_shortcuts_open = !app.app_menu_shortcuts_open;
            }
            if app.app_menu_shortcuts_open {
                column().padding_x(8.).gap(5.).show(cx, |cx| {
                    settings_shortcut(cx, "Ctrl + T", tr!(lang, "新建连接", "New connection"));
                    settings_shortcut(cx, "Ctrl + W", tr!(lang, "关闭当前标签", "Close current tab"));
                    settings_shortcut(cx, "Ctrl + Tab", tr!(lang, "切换标签", "Switch tabs"));
                    settings_shortcut(cx, "Ctrl + 1–9", tr!(lang, "切换到第 1~9 个标签", "Go to tab 1–9"));
                    settings_shortcut(cx, "Ctrl + Shift + T", tr!(lang, "重新打开", "Reopen closed"));
                });
            }
        }

        if button(tr!(lang, "完整设置…", "Full settings…"))
            .aria_label(tr!(lang, "打开完整设置与关于页面", "Open full Settings & About"))
            .width_percent(100.).height(34.).primary().show(cx).clicked() {
            open_full_settings = true;
        }
    });
    });
    if switch_to_host {
        app.app_menu_open = false;
        app.app_menu_shortcuts_open = false;
        app.request_mode(AppMode::Host);
    } else if open_full_settings {
        app.app_menu_open = false;
        app.app_menu_shortcuts_open = false;
        app.settings_open = true;
        app.config_path_copy_expires_at = None;
    }
}

fn relay_server_presentation(app: &Application, lang: Lang) -> (bool, String, Option<String>) {
    if app.mode == AppMode::Host {
        return match &app.host.server {
            HostServerState::Connected => (
                true,
                tr!(lang, "中转服务器已连接", "Relay server connected").into(),
                None,
            ),
            HostServerState::Connecting => (
                false,
                tr!(lang, "正在连接中转服务器", "Connecting to relay server").into(),
                None,
            ),
            HostServerState::Disconnected(problem) => (
                false,
                tr!(
                    lang,
                    "中转服务器连接异常",
                    "Relay server connection problem"
                )
                .into(),
                Some(connection_problem_text(problem, lang)),
            ),
        };
    }
    if app.remote.server_online {
        (
            true,
            tr!(lang, "中转服务器已连接", "Relay server connected").into(),
            None,
        )
    } else if let Some(problem) = &app.remote.server_problem {
        (
            false,
            tr!(
                lang,
                "中转服务器连接异常",
                "Relay server connection problem"
            )
            .into(),
            Some(connection_problem_text(problem, lang)),
        )
    } else {
        (
            false,
            tr!(lang, "正在连接中转服务器", "Connecting to relay server").into(),
            None,
        )
    }
}

fn server_status_button(cx: &mut Ui, app: &mut Application, lang: Lang) {
    let (online, status, problem) = relay_server_presentation(app, lang);
    let color = if online {
        Color::Success
    } else if problem.is_some() {
        Color::Danger
    } else {
        Color::Warning
    };
    let compact = cx.viewport_width() < 860.;
    let shown = if compact {
        tr!(lang, "服务器", "Server")
    } else {
        status.as_str()
    };
    let label = tr!(
        lang,
        format!("中转服务器详情：{status}"),
        format!("Relay server details: {status}")
    );
    let response = button_base(label)
        .height(32.)
        .padding_x(11.)
        .gap(7.)
        .align(Align::Center)
        .radius(16.)
        .background(Color::Panel)
        .aria_expanded(app.server_panel_open)
        .show_children(cx, |cx| {
            column()
                .width(7.)
                .height(7.)
                .radius(4.)
                .background(color)
                .show(cx, |_| {});
            text(shown).font_size(11.).color(Color::Muted).show(cx);
        });
    if response.response.clicked() {
        app.server_panel_open = !app.server_panel_open;
        if app.server_panel_open {
            app.app_menu_open = false;
            app.app_menu_shortcuts_open = false;
        }
    }
}

#[component]
#[rustfmt::skip]
fn server_status_panel(cx: &mut Ui, app: &mut Application) {
    let lang = app.details.lang;
    let (online, status, problem) = relay_server_presentation(app, lang);
    let color = if online { Color::Success } else if problem.is_some() { Color::Danger } else { Color::Warning };
    let width = (cx.viewport_width() - 32.).min(360.);
    let mut close = false;
    let mut open_settings = false;
    column().absolute_right(8.,TITLE_POPOVER_TOP).width(width)
        .padding(16.).gap(12.).radius(16.).background(Color::Panel).border(1., Color::Border)
        .elevation(Elevation::PANEL).show(cx, |cx| {
        row().align(Align::Center).gap(8.).show(cx, |cx| {
            column().width(9.).height(9.).radius(5.).background(color).show(cx, |_| {});
            column().width(0.).grow(1.).gap(2.).show(cx, |cx| {
                text(tr!(lang, "中转服务器", "Relay server")).font_size(13.).weight(700).show(cx);
                text(status.as_str()).font_size(10.).color(color).show(cx);
            });
            if button(tr!(lang, "关闭", "Close"))
                .aria_label(tr!(lang, "关闭服务器详情", "Close server details"))
                .height(28.).show(cx).clicked() {
                close = true;
            }
        });
        column().padding(12.).gap(5.).radius(10.).background(Color::Surface).border(1., Color::Border).show(cx, |cx| {
            row().align(Align::Center).gap(8.).show(cx, |cx| {
                text(tr!(lang, "地址", "Address")).font_size(10.).color(Color::Muted).grow(1.).show(cx);
                text(if app.details.pinned { tr!(lang, "证书已固定", "Certificate pinned") } else { tr!(lang, "首次连接时记住证书", "Trust on first use") })
                    .font_size(9.).color(if app.details.pinned { Color::Success } else { Color::Warning }).show(cx);
            });
            column().width_percent(100.).show(cx, |cx| text(if app.details.server.is_empty() { "—" } else { app.details.server.as_str() }).font_size(12.).weight(630).show(cx));
        });
        if let Some(problem) = problem.as_deref() {
            column().padding(12.).gap(4.).radius(10.).background(Color::Control).border(1., Color::Danger).show(cx, |cx| {
                text(tr!(lang, "连接问题", "Connection problem")).font_size(10.).weight(700).color(Color::Danger).show(cx);
                column().width_percent(100.).show(cx, |cx| text(problem).font_size(10.).color(Color::Danger).show(cx));
                column().width_percent(100.).show(cx, |cx| text(tr!(lang, "Airhand 会自动重试，无需反复点击连接。", "Airhand retries automatically; you don't need to reconnect repeatedly.")).font_size(9.).color(Color::Muted).show(cx));
            });
        }
        column().width_percent(100.).show(cx, |cx| text(tr!(lang, "Host 与 Controller 使用同一个连接配置和证书信任记录。", "Host and Controller use the same connection settings and certificate trust record.")).font_size(10.).color(Color::Muted).show(cx));
        if button(tr!(lang, "查看设置", "Open settings")).height(30.).show(cx).clicked() {
            open_settings = true;
        }
    });
    if close {
        app.server_panel_open = false;
        app.request_remote_focus();
    } else if open_settings {
        app.server_panel_open = false;
        app.settings_open = true;
        app.config_path_copy_expires_at = None;
    }
}

/// Transparent click-away target rendered immediately below a popover.
///
/// Keeping this as a real button makes click-away dismissal available to
/// keyboard and accessibility users too, while preventing the dismissing
/// pointer press from leaking into the remote surface.
fn popover_dismiss_layer(cx: &mut Ui, label: &str, top: f64, bottom: f64) -> bool {
    button_base(label)
        .absolute(0., top as f32)
        .width_full()
        .height((cx.viewport_size()[1] - (top + bottom) as f32).max(0.))
        .show_children(cx, |_cx| {})
        .response
        .clicked()
}

#[component]
#[rustfmt::skip]
fn settings_view(cx: &mut Ui, app: &mut Application) {
    let lang = app.details.lang;
    let inset = ((cx.viewport_width() - 680.) * 0.5).max(24.);
    scroll().height(0.).grow(1.).min_height(0.).padding_x(inset).padding_y(28.).show(cx, |cx| {
        column().width_full().gap(16.).show(cx, |cx| {
            column().gap(5.).show(cx, |cx| {
                text(tr!(lang, "设置与关于", "Settings & About")).font_size(24.).weight(730).show(cx);
                text(if cfg!(windows) { tr!(lang, "PlicoAirhand 使用独立的配置、控制码和设备列表", "PlicoAirhand has separate settings, control codes and devices") } else { tr!(lang, "与 Airhand Tauri 版共用连接配置、控制码和“我的设备”", "Uses the same connection settings, control code and My devices as Airhand Tauri") }).font_size(12.).color(Color::Muted).show(cx);
            });

            appearance_settings_card(cx, app);

            if app.mode == AppMode::Controller {
                controller_settings_card(cx, app);
            }

            column().padding(20.).gap(16.).radius(16.).background(Color::Panel).border(1., Color::Border).show(cx, |cx| {
                text(tr!(lang, "本机", "This computer")).font_size(12.).weight(700).color(Color::Muted).show(cx);
                info_line(cx, tr!(lang, "设备名称", "Device name"), if app.details.hostname.is_empty() { tr!(lang, "本机", "This computer") } else { app.details.hostname.as_str() });
                info_line(cx, tr!(lang, "版本", "Version"), if app.details.version.is_empty() { tr!(lang, "开发版本", "Development build") } else { app.details.version.as_str() });
                row().min_height(32.).align(Align::Center).gap(8.).show(cx, |cx| {
                    text(tr!(lang, "界面语言", "Language")).font_size(11.).color(Color::Muted).grow(1.).show(cx);
                    if button("简体中文").height(30.).primary_if(lang == Lang::Zh).show(cx).clicked() { app.set_language(Lang::Zh); }
                    if button("English").height(30.).primary_if(lang == Lang::En).show(cx).clicked() { app.set_language(Lang::En); }
                });
                info_line(cx, tr!(lang, "后台运行", "Background"), if app.tray_available {
                    tr!(lang, "可用 · 关闭窗口后继续", "Available · keeps running after close")
                } else {
                    tr!(lang, "托盘不可用 · 关闭窗口将退出", "Tray unavailable · closing will quit")
                });
                startup_settings_row(cx, app);
            });

            permission_settings_card(cx, app.host.permissions, lang);

            column().padding(20.).gap(14.).radius(16.).background(Color::Panel).border(1., Color::Border).show(cx, |cx| {
                row().align(Align::Center).gap(8.).show(cx, |cx| {
                    text(tr!(lang, "中转服务器", "Relay server")).font_size(12.).weight(700).color(Color::Muted).grow(1.).show(cx);
                    row().height(25.).padding_x(9.).gap(6.).align(Align::Center).radius(13.)
                        .background(if app.details.pinned { Color::Selection } else { Color::Control }).show(cx, |cx| {
                        column().width(6.).height(6.).radius(3.).background(if app.details.pinned { Color::Success } else { Color::Warning }).show(cx, |_| {});
                        text(if app.details.pinned { tr!(lang, "证书已固定", "Certificate pinned") } else { tr!(lang, "首次连接时记住证书", "Trust on first use") })
                            .font_size(9.).color(if app.details.pinned { Color::Success } else { Color::Warning }).show(cx);
                    });
                });
                column().padding(13.).gap(4.).radius(11.).background(Color::Surface).border(1., Color::Border).show(cx, |cx| {
                    text(if app.details.server.is_empty() { "—" } else { app.details.server.as_str() })
                        .font_size(13.).weight(630).show(cx);
                    let (online, status, problem) = relay_server_presentation(app, lang);
                    let color = if online { Color::Success } else if problem.is_some() { Color::Danger } else { Color::Warning };
                    text(status).font_size(11.).color(color).show(cx);
                    if let Some(reason) = problem {
                        column().width_full().show(cx, |cx| text(reason).font_size(11.).color(Color::Muted).show(cx));
                    }
                });
            });

            column().padding(20.).gap(12.).radius(16.).background(Color::Panel).border(1., Color::Border).show(cx, |cx| {
                row().align(Align::Center).gap(10.).show(cx, |cx| {
                    text(tr!(lang, "配置文件", "Config file")).font_size(12.).weight(700).color(Color::Muted).grow(1.).show(cx);
                    if app.details.config_path.is_some()
                        && button(if app.config_path_copy_active() { tr!(lang, "已复制", "Copied") } else { tr!(lang, "复制路径", "Copy path") }).height(30.).show(cx).clicked() {
                        app.copy_config_path();
                    }
                });
                column().padding(13.).gap(5.).radius(11.).background(Color::Surface).border(1., Color::Border).show(cx, |cx| {
                    column().width_percent(100.).show(cx, |cx| text(app.details.config_path.as_deref().unwrap_or(tr!(lang, "当前环境无法保存配置文件", "This environment cannot persist a config file"))).font_size(10.).color(if app.details.config_path.is_some() { Color::Foreground } else { Color::Warning }).show(cx));
                    column().width_percent(100.).show(cx, |cx| text(tr!(lang, "服务器设置、控制码、配对记录和“我的设备”都保存在这里；修改后请重启 Airhand。", "Server settings, control code, pairings and My devices are saved here. Restart Airhand after editing.")).font_size(10.).color(Color::Muted).show(cx));
                });
            });

            macos_uninstall_card(cx, app);
        });
    });
}

#[component]
#[rustfmt::skip]
fn appearance_settings_card(cx: &mut Ui, app: &mut Application) {
    let lang = app.details.lang;
    column().padding(20.).gap(12.).align(Align::Start).radius(16.).background(Color::Panel).border(1., Color::Border).show(cx, |cx| {
        text(tr!(lang, "外观", "Appearance")).font_size(12.).weight(700).show(cx);
        let mut selection = usize::from(app.appearance == Appearance::Dark);
        let labels = [tr!(lang, "浅色", "Light"), tr!(lang, "深色", "Dark")];
        if segmented(&mut selection, &labels).show(cx) {
            app.set_appearance([Appearance::Light, Appearance::Dark][selection]);
            cx.request_rebuild();
        }
        if app.appearance_save_failed {
            text(tr!(lang, "外观已切换，但无法保存选择。", "Appearance changed, but the preference could not be saved."))
                .font_size(11.).color(Color::Warning).show(cx);
        }
    });
}

#[cfg(target_os = "macos")]
#[component]
#[rustfmt::skip]
fn macos_uninstall_card(cx: &mut Ui, app: &mut Application) {
    if !app.uninstall_available {
        return;
    }
    let lang = app.details.lang;
    column().padding(20.).gap(10.).radius(16.).background(Color::Panel).border(1., Color::Border).show(cx, |cx| {
        row().align(Align::Center).gap(14.).show(cx, |cx| {
            column().grow(1.).gap(4.).show(cx, |cx| {
                text(tr!(lang, "卸载", "Uninstall")).font_size(12.).weight(700).color(Color::Danger).show(cx);
                column().width_percent(100.).show(cx, |cx| text(tr!(lang,
                    "仅安装在 .app 中时提供；会删除共享配置和已保存设备，并把 App 移入废纸篓。",
                    "Available only for an installed .app; deletes the shared configuration and saved devices, then moves the app to the Trash."
                )).font_size(10.).color(Color::Muted).show(cx));
            });
            if button(if app.uninstall_pending { tr!(lang, "正在卸载…", "Uninstalling…") } else { tr!(lang, "卸载 Airhand…", "Uninstall Airhand…") })
                .height(34.).disabled(app.uninstall_pending).show(cx).clicked() {
                app.request_uninstall();
            }
        });
    });
}

#[cfg(not(target_os = "macos"))]
fn macos_uninstall_card(_cx: &mut Ui, _app: &mut Application) {}

#[component]
#[rustfmt::skip]
fn controller_settings_card(cx: &mut Ui, app: &mut Application) {
    let lang = app.details.lang;
    let mut switch_to_host = false;
    column().padding(20.).gap(14.).radius(16.).background(Color::Panel).border(1., Color::Border).show(cx, |cx| {
        row().align(Align::Center).gap(12.).show(cx, |cx| {
            column().grow(1.).gap(4.).show(cx, |cx| {
                text(tr!(lang, "控制端", "Controller")).font_size(12.).weight(700).color(Color::Muted).show(cx);
                column().width_percent(100.).show(cx, |cx| text(tr!(lang,
                    "切换后将关闭控制台；仍在连接、等待或重连的会话会先要求确认。",
                    "Switching closes the controller. Active, waiting, or reconnecting sessions require confirmation."
                )).font_size(10.).color(Color::Muted).show(cx));
            });
            if button(tr!(lang, "切换为被控端", "Switch to host")).height(34.).show(cx).clicked() {
                switch_to_host = true;
            }
        });
        column().padding(12.).gap(7.).radius(11.).background(Color::Surface).border(1., Color::Border).show(cx, |cx| {
            text(tr!(lang, "控制台快捷键", "Controller shortcuts")).font_size(10.).weight(700).color(Color::Muted).show(cx);
            settings_shortcut(cx, "Ctrl + T", tr!(lang, "新建连接", "New connection"));
            settings_shortcut(cx, "Ctrl + W", tr!(lang, "关闭当前标签", "Close current tab"));
            settings_shortcut(cx, "Ctrl + Tab", tr!(lang, "切换标签", "Switch tabs"));
            settings_shortcut(cx, "Ctrl + 1–9", tr!(lang, "切换到第 1~9 个标签", "Go to tab 1–9"));
            settings_shortcut(cx, "Ctrl + Shift + T", tr!(lang, "重新打开最近关闭的会话", "Reopen the last closed session"));
            settings_shortcut(cx, "Ctrl + Alt + Shift + M", tr!(lang, "锁定或解除远程鼠标", "Lock or release the remote mouse"));
        });
    });
    if switch_to_host {
        app.settings_open = false;
        app.request_mode(AppMode::Host);
    }
}

#[component]
fn settings_shortcut(cx: &mut Ui, keys: &str, label: &str) {
    row()
        .min_height(22.)
        .align(Align::Center)
        .gap(12.)
        .show(cx, |cx| {
            column().min_width(112.).show(cx, |cx| {
                text(keys)
                    .font_size(10.)
                    .weight(650)
                    .color(Color::Foreground)
                    .show(cx)
            });
            text(label).font_size(10.).color(Color::Muted).show(cx);
        });
}

#[component]
#[rustfmt::skip]
fn permission_settings_card(
    cx: &mut Ui,
    status: airhand_lib::native_frontend::HostPermissionStatus,
    lang: Lang,
) {
    use airhand_lib::native_frontend::{HostPermissionKind, HostPermissionStatus};
    match status {
        HostPermissionStatus::NotRequired => {}
        HostPermissionStatus::Mac { screen, input } => {
            column().padding(20.).gap(12.).radius(16.).background(Color::Panel).border(1., Color::Border).show(cx, |cx| {
                text(tr!(lang, "远程控制权限", "Remote-control permissions")).font_size(12.).weight(700).color(Color::Muted).show(cx);
                permission_line(cx, tr!(lang, "屏幕与系统录音", "Screen & System Audio Recording"), screen, lang);
                if !screen && button(tr!(lang, "打开屏幕录制设置", "Open screen-recording settings")).height(30.).show(cx).clicked() {
                    airhand_lib::native_frontend::open_host_permission_settings(HostPermissionKind::Screen);
                }
                permission_line(cx, tr!(lang, "辅助功能（键盘和鼠标）", "Accessibility (keyboard and pointer)"), input, lang);
                if !input && button(tr!(lang, "打开辅助功能设置", "Open Accessibility settings")).height(30.).show(cx).clicked() {
                    airhand_lib::native_frontend::open_host_permission_settings(HostPermissionKind::Input);
                }
                if screen && input {
                    text(tr!(lang, "本机已经可以共享画面、系统声音并接受远程操作。", "This Mac can share its screen and system audio and accept remote input.")).font_size(10.).color(Color::Success).show(cx);
                } else {
                    text(tr!(lang, "允许后状态会自动更新；macOS 可能要求重新打开 Airhand。", "The status updates automatically after approval; macOS may require reopening Airhand.")).font_size(10.).color(Color::Muted).show(cx);
                }
            });
        }
        HostPermissionStatus::Wayland { denied } => {
            column().padding(20.).gap(10.).radius(16.).background(Color::Panel).border(1., Color::Border).show(cx, |cx| {
                row().align(Align::Center).gap(8.).show(cx, |cx| {
                    text(tr!(lang, "Wayland 屏幕共享与控制", "Wayland screen sharing and control")).font_size(12.).weight(700).color(Color::Muted).grow(1.).show(cx);
                    text(if denied { tr!(lang, "需要重新授权", "Authorization required") } else { tr!(lang, "连接时授权", "Authorized on connection") })
                        .font_size(10.).weight(650).color(if denied { Color::Warning } else { Color::Success }).show(cx);
                });
                column().width_percent(100.).show(cx, |cx| text(if denied {
                    tr!(lang,
                        "请先解锁本机，然后从控制端重新连接。如果系统弹出授权窗口，请选择显示器并允许共享与控制。",
                        "Unlock this desktop, then reconnect from the controller. If the system asks for permission, select a display and allow sharing and control."
                    )
                } else {
                    tr!(lang,
                        "首次连接时，请在系统窗口选择显示器并允许共享与控制。系统允许保存授权时，后续连接可以复用。",
                        "On the first connection, select a display and allow sharing and control in the system dialog. Airhand can reuse the permission if the system saves it."
                    )
                }).font_size(10.).color(if denied { Color::Warning } else { Color::Muted }).show(cx));
            });
        }
    }
}

#[component]
#[rustfmt::skip]
fn startup_settings_row(cx: &mut Ui, app: &mut Application) {
    use airhand_lib::native_frontend::StartupStatus;
    let status = app.host.startup;
    if status == StartupStatus::Unsupported {
        return;
    }
    let lang = app.details.lang;
    let service_mode = app.host.service.is_some();
    let (state, color, detail) = match status {
        StartupStatus::On => (
            tr!(lang, "已开启", "On"),
            Color::Success,
            if service_mode {
                tr!(lang, "Windows 启动时自动运行 PlicoAirhand 系统服务，登录前也可等待远程连接。", "The PlicoAirhand system service starts with Windows and can wait for remote connections before sign-in.")
            } else {
                tr!(lang, "登录桌面后自动启动 Airhand，并在后台等待远程连接。", "Airhand opens after desktop sign-in and waits for remote connections in the background.")
            },
        ),
        StartupStatus::Off => (
            tr!(lang, "已关闭", "Off"),
            Color::Muted,
            if service_mode {
                tr!(lang, "开启后，Windows 启动时即可运行远程访问服务。", "Turn this on to run remote access when Windows starts.")
            } else {
                tr!(lang, "开启后，登录桌面即可远程访问这台电脑。", "Turn this on to make the computer remotely available after desktop sign-in.")
            },
        ),
        StartupStatus::NeedsApproval => (
            tr!(lang, "等待系统允许", "Approval required"),
            Color::Warning,
            tr!(lang, "请在系统设置的“登录项”中允许 Airhand。", "Allow Airhand in the system Login Items settings."),
        ),
        StartupStatus::NotInstalled => (
            tr!(lang, "尚未安装", "Not installed"),
            Color::Warning,
            tr!(lang, "先把 Airhand 拖入“应用程序”文件夹，再重新打开。", "Move Airhand into the Applications folder, then reopen it."),
        ),
        StartupStatus::Unavailable => (
            tr!(lang, "当前不可用", "Unavailable"),
            Color::Warning,
            tr!(lang, "无法读取当前桌面会话的自动启动设置。", "The startup setting is unavailable in this desktop session."),
        ),
        StartupStatus::Unsupported => unreachable!(),
    };
    column().padding(13.).gap(7.).radius(11.).background(Color::Surface).border(1., Color::Border).show(cx, |cx| {
        row().min_height(30.).align(Align::Center).gap(10.).show(cx, |cx| {
            text(if service_mode { tr!(lang, "开机自动运行", "Start with Windows") } else { tr!(lang, "登录时自动启动", "Open after sign-in") }).font_size(11.).weight(650).grow(1.).show(cx);
            text(state).font_size(10.).weight(650).color(color).show(cx);
            if !matches!(status, StartupStatus::NotInstalled | StartupStatus::Unavailable) {
                let label = if app.startup_pending {
                    tr!(lang, "正在更新…", "Updating…")
                } else if status == StartupStatus::On {
                    tr!(lang, "关闭", "Turn off")
                } else if status == StartupStatus::NeedsApproval {
                    tr!(lang, "打开系统设置", "Open settings")
                } else {
                    tr!(lang, "开启", "Turn on")
                };
                if button(label).height(30.).disabled(app.startup_pending).show(cx).clicked() {
                    app.change_startup(status != StartupStatus::On);
                }
            }
        });
        column().width_percent(100.).show(cx, |cx| text(detail).font_size(10.).color(Color::Muted).show(cx));
        if let Some(error) = &app.startup_error {
            column().width_percent(100.).show(cx, |cx| text(tr!(lang, format!("更新失败：{error}"), format!("Couldn't update startup: {error}"))).font_size(10.).color(Color::Danger).show(cx));
        }
    });
}

#[component]
fn permission_line(cx: &mut Ui, label: &str, allowed: bool, lang: Lang) {
    row()
        .min_height(28.)
        .align(Align::Center)
        .gap(12.)
        .show(cx, |cx| {
            text(label).font_size(11.).grow(1.).show(cx);
            text(if allowed {
                tr!(lang, "已允许", "Allowed")
            } else {
                tr!(lang, "未允许", "Not allowed")
            })
            .font_size(10.)
            .weight(650)
            .color(if allowed {
                Color::Success
            } else {
                Color::Warning
            })
            .show(cx);
        });
}

#[component]
fn info_line(cx: &mut Ui, label: &str, value: &str) {
    row()
        .min_height(28.)
        .align(Align::Center)
        .gap(16.)
        .show(cx, |cx| {
            text(label)
                .font_size(11.)
                .color(Color::Muted)
                .grow(1.)
                .show(cx);
            text(value).font_size(12.).weight(620).show(cx);
        });
}

fn confirm_dialog(
    cx: &mut Ui,
    open: &mut bool,
    title: &str,
    message: &str,
    labels: &[&str],
) -> Option<AlertChoice> {
    let buttons = labels
        .iter()
        .map(|label| AlertButton::new(label))
        .collect::<Vec<_>>();
    alert_dialog(cx, open, title, message, &buttons)
}

#[component]
fn to_host_confirmation(cx: &mut Ui, app: &mut Application) {
    let lang = app.details.lang;
    let count = app.to_host_session_count;
    let title = tr!(lang, "切换为被控端？", "Switch to host?");
    let message = tr!(
        lang,
        format!("将断开 {count} 个远程连接并切换到“允许远程访问”。"),
        if count == 1 {
            "This will disconnect 1 remote session and switch to Allow remote access.".into()
        } else {
            format!(
                "This will disconnect {count} remote sessions and switch to Allow remote access."
            )
        }
    );
    let buttons = [
        tr!(lang, "取消", "Cancel"),
        tr!(lang, "断开并切换", "Disconnect and switch"),
    ];
    match confirm_dialog(cx, &mut app.to_host_confirm, title, &message, &buttons) {
        Some(AlertChoice::Action(1)) => app.confirm_switch_to_host(),
        Some(AlertChoice::Action(0) | AlertChoice::Dismissed) => app.cancel_switch_to_host(),
        _ => {}
    }
}

#[component]
fn host_command_confirmation(cx: &mut Ui, app: &mut Application) {
    let Some(command) = app.pending_host_command else {
        return;
    };
    let lang = app.details.lang;
    let (title, message, confirm): (String, String, String) = match command {
        HostDestructiveAction::NewControlCode => (
            tr!(lang, "更换本机控制码？", "Change this computer's control code?").into(),
            tr!(
                lang,
                "旧控制码会立即失效，所有已配对设备也会被忘记。当前控制端可能需要使用新控制码和配对码重新连接。",
                "The old control code will stop working immediately and all paired devices will be forgotten. Controllers may need the new control and pairing codes to reconnect."
            ).into(),
            tr!(lang, "更换控制码", "Change code").into(),
        ),
        HostDestructiveAction::ForgetPaired => (
            tr!(lang, "忘记所有已配对设备？", "Forget all paired devices?").into(),
            tr!(
                lang,
                format!("将忘记 {} 台已配对设备；它们下次连接时必须重新输入配对码。当前会话不会被断开。", app.host.paired),
                format!("{} paired device(s) will be forgotten and must enter the pairing code next time. Current sessions stay connected.", app.host.paired)
            ),
            tr!(lang, "全部忘记", "Forget all").into(),
        ),
    };
    let buttons = [tr!(lang, "取消", "Cancel"), confirm.as_str()];
    match confirm_dialog(
        cx,
        &mut app.host_command_confirm,
        &title,
        &message,
        &buttons,
    ) {
        Some(AlertChoice::Action(1)) => app.execute_host_command(),
        Some(AlertChoice::Action(0) | AlertChoice::Dismissed) => {
            app.pending_host_command = None;
            app.host_command_confirm = false;
        }
        _ => {}
    }
}

#[cfg(target_os = "macos")]
fn uninstall_step_label(step: macos_uninstall::Step, lang: Lang) -> &'static str {
    use macos_uninstall::Step;
    match step {
        Step::Startup => tr!(lang, "关闭登录时自动启动", "Turn off open at login"),
        Step::Permissions => tr!(lang, "清除隐私权限", "Clear privacy permissions"),
        Step::Configuration => tr!(
            lang,
            "删除配置与“我的设备”",
            "Delete configuration and My devices"
        ),
        Step::Caches => tr!(lang, "删除系统缓存", "Delete system caches"),
        Step::CrashReports => tr!(lang, "删除崩溃报告", "Delete crash reports"),
        Step::Preferences => tr!(lang, "删除菜单栏设置", "Delete menu-bar settings"),
        Step::Application => tr!(lang, "移入废纸篓", "Move the app to the Trash"),
    }
}

#[cfg(target_os = "macos")]
#[component]
fn macos_uninstall_confirmation(cx: &mut Ui, app: &mut Application) {
    let lang = app.details.lang;
    let buttons = [tr!(lang, "取消", "Cancel"), tr!(lang, "卸载", "Uninstall")];
    let message = tr!(
        lang,
        "会断开所有远程连接、关闭登录时自动启动，清除 Airhand 的屏幕录制与辅助功能权限，删除共享配置（包括本机控制码和“我的设备”）、缓存与菜单栏设置，然后把这个 App 移到废纸篓。此操作不会清空废纸篓。",
        "This disconnects every remote session, turns off open at login, clears Airhand's Screen Recording and Accessibility permissions, deletes the shared configuration (including this computer's control code and My devices), caches and menu-bar settings, then moves this app to the Trash. It does not empty the Trash."
    );
    match confirm_dialog(
        cx,
        &mut app.uninstall_confirm,
        tr!(lang, "卸载 Airhand？", "Uninstall Airhand?"),
        message,
        &buttons,
    ) {
        Some(AlertChoice::Action(1)) => app.begin_uninstall(),
        Some(AlertChoice::Action(0) | AlertChoice::Dismissed) => app.uninstall_confirm = false,
        _ => {}
    }
}

#[cfg(not(target_os = "macos"))]
fn macos_uninstall_confirmation(_cx: &mut Ui, _app: &mut Application) {}

#[cfg(target_os = "macos")]
#[component]
fn macos_uninstall_result(cx: &mut Ui, app: &mut Application) {
    let Some(failures) = app.uninstall_failures.as_ref() else {
        return;
    };
    let lang = app.details.lang;
    let (title, message) = if failures.is_empty() {
        (
            tr!(lang, "Airhand 已卸载", "Airhand has been uninstalled").to_string(),
            tr!(
                lang,
                "Airhand 已移到废纸篓。关闭此窗口后进程将退出；清空废纸篓才会彻底删除 App。",
                "Airhand is now in the Trash. The process exits after this dialog closes; empty the Trash to delete the app permanently."
            )
            .to_string(),
        )
    } else {
        let list = failures
            .iter()
            .map(|failure| {
                format!(
                    "• {}：{}",
                    uninstall_step_label(failure.step, lang),
                    failure.detail
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        (
            tr!(
                lang,
                "Airhand 没有完全卸载",
                "Airhand wasn't completely uninstalled"
            )
            .to_string(),
            tr!(
                lang,
                format!("以下步骤失败，可以稍后手动完成：\n\n{list}"),
                format!("These steps failed and can be completed manually later:\n\n{list}")
            ),
        )
    };
    let buttons = [tr!(lang, "退出", "Exit")];
    match confirm_dialog(cx, &mut app.uninstall_done, &title, &message, &buttons) {
        Some(AlertChoice::Action(0) | AlertChoice::Dismissed) => app.finish_uninstall(),
        _ => {}
    }
}

#[cfg(not(target_os = "macos"))]
fn macos_uninstall_result(_cx: &mut Ui, _app: &mut Application) {}

const HOME_CARD_WIDTH: f32 = 340.;
const HOME_CARD_GAP: i32 = 16;
const HOME_PADDING: f32 = 28.;

#[component]
#[rustfmt::skip]
fn home_view(cx: &mut Ui, app: &mut Application) {
    let side_by_side = cx.viewport_width() >= 2. * (HOME_CARD_WIDTH + HOME_PADDING) + HOME_CARD_GAP as f32;
    scroll().height(0.).grow(1.).min_height(0.)
        .padding_x(HOME_PADDING).padding_top(28.).padding_bottom(48.).align(Align::Center).show(cx, |cx| {
        column().width_percent(100.).max_width(1024.).gap(32.).show(cx, |cx| {
            (if side_by_side { row() } else { column() })
                .gap(HOME_CARD_GAP as f32).align(Align::Stretch).show(cx, |cx| {
                host_view(cx, app, side_by_side);
                controller_view(cx, app, side_by_side);
            });
            my_devices_view(cx, app);
        });
    });
}

#[component]
#[rustfmt::skip]
fn host_view(cx: &mut Ui, app: &mut Application, side_by_side: bool) {
    let lang = app.details.lang;
    let commands_ready = app.host.service.is_none_or(|service| service.connected);
    let control_code_copied = app.host_copy_feedback.is_some_and(|(kind, _)| kind == HostCopyKind::ControlCode);
    let pairing_code_copied = app.host_copy_feedback.is_some_and(|(kind, _)| kind == HostCopyKind::PairingCode);
    let card = column();
    let card = if side_by_side { card.width(0.).grow(1.) } else { card.width_percent(100.) };
    card
        .padding_x(24.).padding_top(22.).padding_bottom(24.).gap(18.).radius(18.).background(Color::Panel).border(1., Color::Border).show(cx, |cx| {
        row().gap(12.).align(Align::Start).show(cx, |cx| {
            column().width(0.).grow(1.).gap(4.).show(cx, |cx| {
                text(tr!(lang, "本机", "This device")).font_size(11.).weight(600).color(Color::Muted).show(cx);
                text(if app.details.hostname.is_empty() { tr!(lang, "本机", "This computer") } else { app.details.hostname.as_str() })
                    .font_size(18.).weight(650).ellipsis(true).show(cx);
            });
            row().height(26.).padding_x(9.).radius(13.).background(Color::Selection).align(Align::Center).gap(6.).show(cx, |cx| {
                column().width(6.).height(6.).radius(3.).background(if app.host.online { Color::Success } else { Color::Warning }).show(cx, |_| {});
                text(app.host.status_text(lang)).font_size(11.).color(if app.host.online { Color::Success } else { Color::Muted }).show(cx);
            });
        });

        column().padding_x(16.).padding_y(14.).gap(6.).radius(14.).background(Color::Control).border(1., Color::Border).show(cx, |cx| {
            row().min_height(28.).align(Align::Center).gap(4.).show(cx, |cx| {
                text(tr!(lang, "本机控制码", "Control code")).font_size(12.).weight(600).color(Color::Muted).grow(1.).show(cx);
                if app.host.code.is_some() && button(if control_code_copied { tr!(lang, "已复制", "Copied") } else { tr!(lang, "复制", "Copy") })
                    .aria_label(tr!(lang, "复制本机控制码", "Copy control code"))
                    .height(28.).show(cx).clicked() {
                    app.copy_host_code(HostCopyKind::ControlCode);
                }
            });
            text(app.host.code.map(format_code).unwrap_or_else(|| "— — —   — — —".into()))
                .font_size(if app.host.code.is_some() { 44. } else { 29. }).weight(650)
                .color(if app.host.online { Color::Foreground } else { Color::Muted }).show(cx);
        });

        if let Some(pairing) = app.host.pairing.clone() {
            row().padding(14.).align(Align::Center).gap(12.).radius(13.).background(Color::Control).show(cx, |cx| {
                column().grow(1.).gap(3.).show(cx, |cx| {
                    text(if app.host.pairing_locked { tr!(lang, "配对已暂停", "Pairing paused") } else { tr!(lang, "首次连接配对码", "First-connection pairing code") }).font_size(11.).color(if app.host.pairing_locked { Color::Danger } else { Color::Muted }).show(cx);
                    if app.host.pairing_locked {
                        text(tr!(lang, "多次输入错误，请更换配对码后继续", "Too many incorrect attempts; create a new pairing code to continue"))
                            .font_size(10.).color(Color::Muted).show(cx);
                    } else {
                        text(format_pairing(&pairing)).font_size(21.).weight(700).show(cx);
                    }
                });
                if !app.host.pairing_locked && button(if pairing_code_copied { tr!(lang, "已复制", "Copied") } else { tr!(lang, "复制", "Copy") })
                    .aria_label(tr!(lang, "复制配对码", "Copy pairing code"))
                    .height(30.).show(cx).clicked() {
                    app.copy_host_code(HostCopyKind::PairingCode);
                }
                if button(tr!(lang, "换一个", "New code")).disabled(!commands_ready).show(cx).clicked() && let Some(host) = &app.host_backend {
                    host.new_pairing_code();
                }
            });
        }

        row().gap(10.).show(cx, |cx| {
            if button(tr!(lang, "更换控制码", "Change control code")).grow(1.).disabled(!commands_ready).show(cx).clicked() {
                app.request_host_command(HostDestructiveAction::NewControlCode);
            }
            if button(tr!(lang, "忘记已配对设备", "Forget paired devices")).grow(1.).disabled(!commands_ready || app.host.paired == 0).show(cx).clicked() {
                app.request_host_command(HostDestructiveAction::ForgetPaired);
            }
        });

        if app.host.controllers.is_empty() {
            row().padding_x(4.).align(Align::Center).show(cx, |cx| {
                text(tr!(lang, "当前没有人正在控制本机", "Nobody is controlling this computer")).font_size(12.).color(Color::Muted).grow(1.).show(cx);
                text(tr!(lang, format!("已配对 {} 台设备", app.host.paired), format!("{} paired devices", app.host.paired))).font_size(11.).color(Color::Muted).show(cx);
            });
        } else {
            column().gap(9.).show(cx, |cx| {
                row().align(Align::Center).show(cx, |cx| {
                    text(tr!(lang, "正在控制本机", "Controlling this computer")).font_size(13.).weight(680).grow(1.).show(cx);
                    if button(tr!(lang, "全部断开", "Disconnect all")).disabled(!commands_ready).show(cx).clicked() && let Some(host) = &app.host_backend {
                        host.kick_all();
                    }
                });
                for (index, controller) in app.host.controllers.iter().enumerate() {
                    cx.keyed(index, |cx| {
                        row().padding(13.).gap(12.).align(Align::Center).radius(12.).background(Color::Panel).border(1., Color::Border).show(cx, |cx| {
                            column().width(8.).height(8.).radius(4.).background(Color::Success).show(cx, |_| {});
                            column().grow(1.).gap(2.).show(cx, |cx| {
                                text(host_controller_name(&controller.name, lang)).font_size(13.).weight(650).show(cx);
                                text(controller.address.as_str()).font_size(10.).color(Color::Muted).show(cx);
                            });
                            if let Some(label) = host_controller_safety(controller.safety.as_deref(), lang) {
                                text(label).font_size(10.).color(Color::Muted).show(cx);
                            }
                        });
                    });
                }
            });
        }
    });
}

fn host_controller_name(name: &str, lang: Lang) -> &str {
    if name.trim().is_empty() {
        tr!(lang, "未知设备", "Unknown device")
    } else {
        name
    }
}

fn host_controller_safety(safety: Option<&str>, lang: Lang) -> Option<String> {
    safety
        .filter(|value| !value.trim().is_empty())
        .map(|value| {
            tr!(
                lang,
                format!("安全码 {value}"),
                format!("Safety code {value}")
            )
        })
}

#[component]
#[rustfmt::skip]
fn controller_view(cx: &mut Ui, app: &mut Application, side_by_side: bool) {
    let lang = app.details.lang;
    let intent = connect_intent(app.session, &app.remote);
    let target_locked = matches!(intent, ConnectIntent::Busy(reason) if reason != BusyReason::Server);
    let quality_locked = matches!(intent, ConnectIntent::Busy(reason) if !matches!(reason, BusyReason::Server | BusyReason::Remote));
    let needs_pairing = app.remote.problem.as_ref().is_some_and(problem_needs_pairing);
    let heading = match app.remote.phase {
        RemotePhase::Failed => tr!(lang, "连接未建立", "Connection not established"),
        RemotePhase::Waiting => tr!(lang, "等待对方上线", "Waiting for remote computer"),
        RemotePhase::AwaitingApproval => tr!(lang, "等待对方同意", "Waiting for approval"),
        RemotePhase::Reconnecting => tr!(lang, "正在恢复连接", "Restoring connection"),
        RemotePhase::Connecting | RemotePhase::Connected => tr!(lang, "正在连接", "Connecting"),
        RemotePhase::Idle => tr!(lang, "控制远程设备", "Control a remote device"),
    };
    let hint = match app.remote.phase {
        RemotePhase::Failed => tr!(lang, "请根据下面的提示处理后再试", "Follow the guidance below, then try again"),
        RemotePhase::Waiting => tr!(lang, "不用反复重试，对方上线后会自动继续", "It will continue automatically when the remote computer comes online"),
        RemotePhase::AwaitingApproval => tr!(lang, "对方同意后会自动进入远程桌面", "The remote desktop opens automatically after approval"),
        RemotePhase::Reconnecting => tr!(lang, "连接暂时中断，Airhand 正在自动恢复", "The connection was interrupted; Airhand is restoring it"),
        RemotePhase::Connecting | RemotePhase::Connected => tr!(lang, "正在建立端到端加密连接", "Establishing an end-to-end encrypted connection"),
        RemotePhase::Idle => tr!(lang, "输入另一台设备显示的 6 位控制码", "Enter the 6-digit control code shown on the other device"),
    };
    let card = column();
    let card = if side_by_side { card.width(0.).grow(1.) } else { card.width_percent(100.) };
    card.padding_x(24.).padding_top(22.).padding_bottom(24.).gap(18.).radius(18.).background(Color::Panel).border(1., Color::Border).show(cx, |cx| {
        column().gap(4.).show(cx, |cx| {
            text(tr!(lang, "建立连接", "New connection")).font_size(11.).weight(600).color(Color::Muted).show(cx);
            text(heading).font_size(18.).weight(650).show(cx);
        });


        let previous_code = app.code.clone();
        let mut response = TextInputResponse::default();
        let mut clear_draft = false;
        column().gap(7.).show(cx, |cx| {
            row().min_height(28.).align(Align::Center).gap(8.).show(cx, |cx| {
                text(tr!(lang, "控制码", "Control code")).font_size(11.).weight(650).color(Color::Muted).grow(1.).show(cx);
                if !app.code.is_empty() && !target_locked
                    && button(tr!(lang, "清空", "Clear"))
                        .aria_label(tr!(lang, "清空连接信息", "Clear connection details"))
                        .height(28.).show(cx)
                        .clicked()
                {
                    clear_draft = true;
                }
            });
            response = text_input(tr!(lang, "控制码", "Control code"), &mut app.code).placeholder("000 000")
                .autofocus(!needs_pairing && app.editing_device.is_none())
                .navigation(app.server_panel_open)
                .disabled(target_locked)
                .width_percent(100.).radius(14.).font_size(26.).height(58.).show(cx);
            column().width_percent(100.).show(cx, |cx| text(hint).font_size(12.).color(if app.remote.phase == RemotePhase::Failed { Color::Danger } else { Color::Muted }).show(cx));
            if app.remote.phase == RemotePhase::Idle {
                column().width_percent(100.).show(cx, |cx| text(tr!(lang,
                    "在远端电脑上右键 Windows 托盘里的 Airhand 图标，或点击 macOS 菜单栏图标，即可查看 6 位控制码",
                    "Open the Airhand icon menu on the remote computer—right-click it in the Windows system tray or click it in the macOS menu bar—to find its 6-digit control code"
                )).font_size(11.).color(Color::Muted).show(cx));
            }
        });
        let mut submit_requested = response.submitted();
        if response.navigation() == Some(InputNavigation::Cancel) && app.server_panel_open {
            app.server_panel_open = false;
        } else if clear_draft {
            app.reset_connection_draft();
            submit_requested = false;
        } else if response.changed() {
            let (code, pairing) = parse_control_code_input(&app.code);
            app.code = code;
            if let Some(pairing) = pairing {
                app.pairing = pairing;
            }
            app.clear_stale_connection_target(&previous_code);
        }
        let known_device = app.saved_devices.iter().find(|device| device.code == app.code)
            .map(device_title);
        if let Some(name) = &known_device {
            text(tr!(lang, format!("我的设备：{name}"), format!("My devices: {name}"))).font_size(10.).color(Color::AccentHover).show(cx);
        }

        if !app.pairing.is_empty() || needs_pairing {
            column().width_percent(100.).show(cx, |cx| text(tr!(lang, "对方当前的配对码", "Current pairing code")).font_size(11.).weight(650).color(Color::Muted).show(cx));
            let pairing = text_input(tr!(lang, "对方当前的配对码", "Current pairing code"), &mut app.pairing)
                .placeholder("000 000").autofocus(needs_pairing).disabled(target_locked)
                .width_percent(100.).font_size(18.).height(48.).show(cx);
            if pairing.changed() { app.pairing = sanitize_code(&app.pairing); }
            submit_requested |= pairing.submitted();
            column().width_percent(100.).show(cx, |cx| text(tr!(lang,
                "输入远端电脑 Airhand 菜单中当前显示的 6 位配对码；配对成功后，对方会记住这台电脑",
                "Enter the current 6-digit pairing code from the Airhand menu on the remote computer. After pairing, it remembers this computer"
            )).font_size(9.).color(Color::Muted).show(cx));
        }

        column().gap(9.).show(cx, |cx| {
            text(tr!(lang, "画质", "Quality")).font_size(11.).weight(650).color(Color::Muted).show(cx);
            row().padding(3.).gap(2.).radius(10.).background(Color::Surface).border(1., Color::Border).show(cx, |cx| {
                let selected = Quality::from_settings(&app.quality);
                for quality in [Quality::Saver, Quality::Balanced, Quality::Smooth, Quality::Hd, Quality::Native] {
                    let label = quality.label(lang);
                    cx.keyed(label, |cx| {
                        let active = selected == Some(quality);
                        if button_base(label).width(0.).grow(1.).height(28.).radius(7.).selected(active)
                            .background(if active { Color::Selection } else { Color::Surface }).hover_background(Color::Control)
                            .disabled(quality_locked)
                            .show_children(cx, |cx| {
                                row().width_percent(100.).height_percent(100.).align(Align::Center)
                                    .justify(Justify::Center).show(cx, |cx| {
                                    text(label).font_size(12.).color(if active { Color::Foreground } else { Color::Muted }).show(cx);
                                });
                            }).response.clicked() {
                            app.set_quality(quality.apply(app.quality));
                        }
                    });
                }
            });
            text(quality_summary(&app.quality, lang)).font_size(10.).color(Color::Muted).show(cx);
        });

        if let Some(problem) = &app.remote.problem {
            let failed = app.remote.phase == RemotePhase::Failed;
            row().min_height(44.).padding_x(12.).padding_y(9.).gap(10.).align(Align::Center)
                .radius(11.).background(Color::Control).border(1., if failed { Color::Danger } else { Color::Warning }).show(cx, |cx| {
                text(if failed { tr!(lang, "连接提示", "Connection") } else { tr!(lang, "正在恢复", "Recovering") }).font_size(10.).weight(680)
                    .color(if failed { Color::Danger } else { Color::Warning }).show(cx);
                column().width(0.).grow(1.).show(cx, |cx| text(connection_problem_text(problem, lang)).font_size(10.).color(if failed { Color::Danger } else { Color::Warning }).show(cx));
            });
        }

        if !app.remote.server_online && let Some(problem) = &app.remote.server_problem {
            row().min_height(44.).padding_x(12.).padding_y(9.).gap(10.).align(Align::Center)
                .radius(11.).background(Color::Control).border(1., Color::Warning).show(cx, |cx| {
                text(tr!(lang, "中转服务器", "Relay server")).font_size(10.).weight(680).color(Color::Warning).show(cx);
                column().width(0.).grow(1.).gap(2.).show(cx, |cx| {
                    column().width_percent(100.).show(cx, |cx| text(connection_problem_text(problem, lang)).font_size(10.).color(Color::Warning).show(cx));
                    column().width_percent(100.).show(cx, |cx| text(tr!(lang, "Airhand 正在自动重试，无需反复点击连接", "Airhand is retrying automatically; you don't need to click Connect repeatedly")).font_size(9.).color(Color::Muted).show(cx));
                });
            });
        }

        let disabled = !valid_control_code(&app.code)
            || !app.remote.server_online
            || matches!(intent, ConnectIntent::Busy(_))
            || (intent == ConnectIntent::Pair && app.pairing.len() != 6);
        row().gap(10.).show(cx, |cx| {
            let clicked = button(intent.label(lang)).primary().grow(1.).height(48.).disabled(disabled).show(cx).clicked();
            if clicked || (submit_requested && !disabled) {
                app.start_connection();
            }
            let terminal_disabled = disabled || app.controller_hub.is_none();
            if button(tr!(lang, "终端", "Terminal")).icon(&TERMINAL_ICON).height(48.).disabled(terminal_disabled).show(cx).clicked() {
                let code = app.code.clone();
                let pairing = (!app.pairing.is_empty()).then(|| app.pairing.clone());
                app.start_terminal_for(&code, pairing);
                cx.request_rebuild();
            }
        });
    });
}

#[component]
fn home_icon_button(cx: &mut Ui, label: &str, icon: &'static SvgAsset) -> bool {
    button_base(label)
        .width(28.)
        .height(28.)
        .radius(8.)
        .hover_background(Color::Selection)
        .show_children(cx, |cx| {
            row()
                .width_percent(100.)
                .height_percent(100.)
                .align(Align::Center)
                .justify(Justify::Center)
                .show(cx, |cx| {
                    svg(icon).size(15., 15.).color(Color::Foreground).show(cx);
                });
        })
        .response
        .clicked()
}

#[component]
#[rustfmt::skip]
fn my_devices_view(cx: &mut Ui, app: &mut Application) {
    let lang = app.details.lang;
    enum DeviceAction {
        Connect(String),
        Open(String),
        Terminal(String),
        BeginRename(String),
        CommitRename,
        CancelRename,
        Remove(String),
        UndoRemove,
    }
    let mut device_action = None;
    let mut rename_blurred = false;
    let devices = app.saved_devices.iter()
        .filter(|device| device_matches(device, &app.device_query))
        .cloned().collect::<Vec<_>>();
    let devices_now_ms = unix_time_ms();
    let grid_width = (cx.viewport_width() - 2. * HOME_PADDING).min(1024.);
    let columns = ((grid_width + 10.) / 270.).floor().max(1.) as usize;
    let removed_name = app
        .removed_device
        .as_ref()
        .map(|removed| device_title(&removed.device));
    column().gap(9.).show(cx, |cx| {
        row().height(38.).align(Align::Center).gap(10.).show(cx, |cx| {
            text(tr!(lang, "我的设备", "My devices")).font_size(16.).weight(650).show(cx);
            if !app.saved_devices.is_empty() {
                text(app.saved_devices.len().to_string()).font_size(10.).color(Color::Muted).show(cx);
            }
            row().grow(1.).show(cx, |_| {});
            if app.saved_devices.len() >= 7 {
                column().width(230.).show(cx, |cx| {
                    device_search_field(cx, &mut app.device_query, lang);
                });
            } else if !app.saved_devices.is_empty() {
                text(tr!(lang, "连接过的电脑会自动保存在这里", "Computers you connect to are saved here")).font_size(10.).color(Color::Muted).show(cx);
            }
        });
        if let Some(error) = &app.device_error {
            row().min_height(36.).padding_x(12.).padding_y(8.).gap(10.).align(Align::Center)
                .radius(10.).background(Color::Control).border(1., Color::Danger).show(cx, |cx| {
                column().width(0.).grow(1.).show(cx, |cx| text(error.as_str()).font_size(10.).color(Color::Danger).show(cx));
            });
        }
        if let Some(name) = &removed_name {
            row().height(38.).padding_x(12.).gap(10.).align(Align::Center)
                .radius(10.).background(Color::Selection).border(1., Color::AccentHover).show(cx, |cx| {
                column().width(0.).grow(1.).show(cx, |cx| text(tr!(lang, format!("已移除 {name}"), format!("Removed {name}"))).font_size(11.).show(cx));
                if button(tr!(lang, "撤销", "Undo")).height(28.).show(cx).clicked() {
                    device_action = Some(DeviceAction::UndoRemove);
                }
            });
        }
        if app.saved_devices.is_empty() {
            row().min_height(54.).padding(14.).align(Align::Center).justify(Justify::Center)
                .radius(12.).background(Color::Panel).border(1., Color::Border).show(cx, |cx| {
                text(tr!(lang, "连接过的电脑会出现在这里，下次点一下就能连接", "Computers you connect to appear here, so next time it is one click")).font_size(11.).color(Color::Muted).show(cx);
            });
        } else if devices.is_empty() {
            row().min_height(54.).align(Align::Center).justify(Justify::Center).show(cx, |cx| {
                text(tr!(lang, "没有匹配的设备", "No matching devices")).font_size(11.).color(Color::Muted).show(cx);
            });
        } else {
            grid().grid_columns(vec![Track::Fr(1.); columns]).gap(10.).show(cx, |cx| {
                for (index, device) in devices.iter().enumerate() {
                    let editing = app.editing_device.as_deref() == Some(device.code.as_str());
                    let open_session = open_device_session(app, &device.code, lang);
                    let metadata = saved_device_metadata(device, open_session.as_ref(), devices_now_ms, lang);
                    let key = device.code.parse::<usize>().unwrap_or(index);
                    cx.keyed(key, |cx| {
                        row().min_width(0.).height(62.).padding_x(10.).gap(5.).align(Align::Center)
                            .radius(14.).background(Color::Panel).border(1., if editing { Color::AccentHover } else { Color::Border }).show(cx, |cx| {
                            column().width(30.).height(30.).radius(10.).background(Color::Selection)
                                .align(Align::Center).justify(Justify::Center).show(cx, |cx| {
                                text(device_title(device).chars().next().unwrap_or('远').to_uppercase().to_string())
                                    .font_size(12.).weight(750).color(Color::AccentHover).show(cx);
                            });
                            if editing {
                                let response = text_input(tr!(lang, format!("{} 的名称", device.code), format!("Name for {}", device.code)), &mut app.device_name_buffer)
                                    .placeholder(device.name.as_str()).height(36.).width(0.).grow(1.)
                                    .autofocus(true).navigation(true).rebuild_on_focus(true).show(cx);
                                rename_blurred |= app.device_rename_blurred(response.focused);
                                if response.submitted() {
                                    device_action = Some(DeviceAction::CommitRename);
                                } else if response.navigation() == Some(InputNavigation::Cancel) {
                                    device_action = Some(DeviceAction::CancelRename);
                                }
                                if home_icon_button(cx, tr!(lang, "保存", "Save"), &SAVE_ICON) {
                                    device_action = Some(DeviceAction::CommitRename);
                                }
                                if home_icon_button(cx, tr!(lang, "取消", "Cancel"), &CANCEL_ICON) {
                                    device_action = Some(DeviceAction::CancelRename);
                                }
                            } else {
                                let unavailable = open_session.is_none()
                                    && (!app.remote.server_online || app.session == SessionState::Connecting);
                                let action_label = if open_session.is_some() {
                                    tr!(lang, format!("打开 {}", device_title(device)), format!("Open {}", device_title(device)))
                                } else {
                                    tr!(lang, format!("连接 {}", device_title(device)), format!("Connect to {}", device_title(device)))
                                };
                                let response = button_base(action_label)
                                    .width(0.).grow(1.).height(48.).padding_x(7.).gap(2.)
                                    .radius(8.).hover_background(Color::Control).pressed_background(Color::Selection)
                                    .disabled(unavailable)
                                    .show_children(cx, |cx| {
                                        column().width_percent(100.).gap(2.).clip(true).show(cx, |cx| {
                                            text(device_title(device)).font_size(13.).weight(650).ellipsis(true).show(cx);
                                            row().align(Align::Center).gap(5.).clip(true).show(cx, |cx| {
                                                if let Some(session) = &open_session {
                                                    column().width(6.).height(6.).radius(3.)
                                                        .background(session_phase_color(session.phase)).shrink(0.).show(cx, |_| {});
                                                }
                                                text(metadata.as_str()).font_size(10.).color(Color::Muted).ellipsis(true).show(cx);
                                            });
                                        });
                                    });
                                if response.response.clicked() {
                                    device_action = Some(if open_session.is_some() {
                                        DeviceAction::Open(device.code.clone())
                                    } else {
                                        DeviceAction::Connect(device.code.clone())
                                    });
                                }
                                let terminal_unavailable = !app.terminal.borrow().has_session(&device.code)
                                    && (app.controller_hub.is_none() || !app.remote.server_online);
                                let terminal_label = tr!(lang,
                                    format!("打开 {} 的终端", device_title(device)),
                                    format!("Open terminal for {}", device_title(device)));
                                if button("").icon(&TERMINAL_ICON).aria_label(terminal_label)
                                    .ghost().width(28.).height(28.).disabled(terminal_unavailable).show(cx).clicked() {
                                    device_action = Some(DeviceAction::Terminal(device.code.clone()));
                                }
                                if home_icon_button(cx, tr!(lang, "改名", "Rename"), &RENAME_ICON) {
                                    device_action = Some(DeviceAction::BeginRename(device.code.clone()));
                                }
                                if home_icon_button(cx, tr!(lang, "移除", "Remove"), &REMOVE_ICON) {
                                    device_action = Some(DeviceAction::Remove(device.code.clone()));
                                }
                            }
                        });
                    });
                }
            });
        }
    });
    // Match the Tauri editor's onBlur behavior. If the same click also starts
    // another action, persist the old name first and then honor that action.
    if rename_blurred
        && !matches!(
            &device_action,
            Some(DeviceAction::CommitRename | DeviceAction::CancelRename)
        )
    {
        app.commit_device_rename();
    }
    match device_action {
        Some(DeviceAction::Connect(code)) => app.connect_saved(code),
        Some(DeviceAction::Open(code)) => app.connect_saved(code),
        Some(DeviceAction::Terminal(code)) => {
            app.start_terminal_for(&code, None);
            cx.request_rebuild();
        }
        Some(DeviceAction::BeginRename(code)) => app.begin_device_rename(&code),
        Some(DeviceAction::CommitRename) => app.commit_device_rename(),
        Some(DeviceAction::CancelRename) => app.cancel_device_rename(),
        Some(DeviceAction::Remove(code)) => app.remove_device(&code),
        Some(DeviceAction::UndoRemove) => app.undo_remove_device(),
        None => {}
    }
}

const SESSION_BAR_HEIGHT: f32 = 46.;
const SESSION_POPOVER_TOP: f32 = TITLE_BAR_HEIGHT + SESSION_BAR_HEIGHT + 4.;

#[component]
#[rustfmt::skip]
fn remote_view(cx: &mut Ui, app: &mut Application) {
    let bar = appearance::chrome(*cx.theme());
    let lang = app.details.lang;
    let compact = cx.viewport_width() < 1_280.;
    // Immersive chrome is capped at 1100 px like Tauri's floating toolbar,
    // so choose its labels from that available width rather than the wider screen.
    // Keep panel layout tied to the viewport: conflating the two made a wide
    // fullscreen quality panel disappear behind the native video surface.
    let toolbar_compact = remote_toolbar_compact(cx.viewport_width(), app.fullscreen);
    let short_labels = toolbar_compact || cx.viewport_width() < 1_440.;
    let displays = app.remote.displays.clone();
    if displays.len() < 2 {
        app.displays_open = false;
    }
    let fullscreen_sessions = if app.fullscreen {
        fullscreen_session_choices(app)
    } else {
        Vec::new()
    };
    if fullscreen_sessions.len() < 2 {
        app.sessions_open = false;
    }
    if toolbar_compact || app.remote.phase != RemotePhase::Connected {
        app.connection_open = false;
    }
    let session_position = (fullscreen_sessions.len() >= 2)
        .then(|| {
            fullscreen_sessions
                .iter()
                .position(|session| session.active)
                .map(|position| (position + 1, fullscreen_sessions.len()))
        })
        .flatten();
    let panel_open = app.quality_open
        || app.shortcuts_open
        || app.displays_open
        || app.clipboard_open
        || app.audio_open
        || app.mic_open
        || app.sessions_open
        || app.connection_open;
    let pointer_y = cx.pointer_position().map(|p| p.y);
    let viewport_height = cx.viewport_size()[1];
    let chrome_visible = remote_chrome_visible(
        app.fullscreen,
        app.remote.phase,
        panel_open,
        app.remote.notice.is_some(),
        pointer_y,
        app.remote.pointer_buttons,
        viewport_height,
    );
    if !app.fullscreen {
        column().height(SESSION_BAR_HEIGHT).shrink(0.).show(cx, |_| {});
    }
    column().width_percent(100.).height(0.).grow(1.)
        .min_height(if app.quality_open { 180. } else if panel_open { 220. } else { 320. })
        .background(Color::Literal(0x000000)).clip(true).show(cx, |cx| {
        column().key("video").width_percent(100.).height_percent(100.)
            .background(Color::Literal(0x000000)).show(cx, |cx| { if let Some(surface) = &app.surface { hosted(surface).width_full().height_full().show(cx); } });
        if app.remote.phase != RemotePhase::Connected {
            remote_session_overlay(cx, app);
        }
    });
    if !chrome_visible {
        if app.mouse_lock_hint_visible() {
            remote_mouse_lock_hint(cx, lang);
        }
        return;
    }
    let mut selected_display = None;
    let mut quality_settings = None;
    let mut enhance_setting = None;
    let mut local_cursor_setting = None;
    let mut toggle_view_mode = false;
    let mut type_clipboard = false;
    let mut toggle_mouse_lock = false;
    let mut toggle_fullscreen = false;
    let mut close_session = false;
    let mut dismiss_notice = false;
    let mut selected_session = None;
    let show_mouse_lock = cx.viewport_width() >= 900.;
    let mut shortcut_command = None;
    let mut clipboard_setting = None;
    let mut audio_setting = None;
    let mut av_sync_setting = None;
    let mut mic_setting = None;
    if let Some(notice) = &app.remote.notice {
        let _ = row().min_height(44.).shrink(0.)
            .padding_x(14.).padding_y(7.).gap(10.).align(Align::Center)
            .background(Color::Panel).border(1., Color::Warning).show(cx, |cx| {
            text(tr!(lang, "远端提示", "Remote notice")).font_size(10.).color(Color::Warning).show(cx);
            column().width(0.).grow(1.).show(cx, |cx| text(notice.text(lang)).font_size(10.).color(Color::Warning).show(cx));
            if button(tr!(lang, "关闭", "Dismiss"))
                .aria_label(tr!(lang, "关闭远端提示", "Dismiss remote notice"))
                .height(28.).show(cx).clicked() {
                dismiss_notice = true;
            }
        });
    }
    if dismiss_notice {
        app.remote.notice = None;
        if let Some(backend) = &app.controller_backend {
            backend.dismiss_notice();
        }
    }
    let mut dismiss_panel = false;
    if panel_open {
        dismiss_panel = popover_dismiss_layer(
            cx,
            tr!(lang, "关闭远程菜单", "Close remote menu"),
            if app.fullscreen { 54. } else { f64::from(SESSION_POPOVER_TOP) },
            0.,
        );
    }
    if app.displays_open {
        selected_display = display_panel(
            cx,
            &displays,
            app.remote.current_display,
            compact,
            app.fullscreen,
            lang,
        );
    }
    if app.shortcuts_open {
        shortcut_command = shortcut_panel(
            cx,
            app.remote.platform,
            &app.remote.host_os,
            &app.remote.actions,
            compact,
            app.fullscreen,
            lang,
        );
    }
    if app.quality_open {
        (quality_settings, enhance_setting, local_cursor_setting) = quality_panel(
            cx,
            app.quality,
            app.enhance,
            app.local_cursor,
            app.enhance_error
                .as_deref()
                .or(app.local_cursor_error.as_deref()),
            &app.remote,
            PanelContext {
                fullscreen: app.fullscreen,
                lang,
            },
        );
    }
    if app.sessions_open {
        selected_session = fullscreen_session_panel(cx, &fullscreen_sessions, app.fullscreen, lang);
    }
    if app.clipboard_open {
        (clipboard_setting, type_clipboard) =
            clipboard_panel(cx, app.clipboard_sync, app.fullscreen, lang);
    }
    if app.audio_open {
        (audio_setting, av_sync_setting) = audio_panel(
            cx,
            app.audio_enabled,
            app.av_sync_enabled,
            &app.remote,
            app.fullscreen,
            lang,
        );
    }
    if app.mic_open {
        mic_setting = mic_panel(cx, app.mic_enabled, &app.remote, app.fullscreen, lang);
    }
    if app.connection_open {
        connection_panel(cx, &app.remote, app.fullscreen, lang);
    }
    let floating_bar = app.fullscreen;
    let (floating_left, floating_width) = immersive_toolbar_geometry(cx.viewport_width());
    let control_bar = row().height(if floating_bar { 38. } else { SESSION_BAR_HEIGHT }).shrink(0.)
        .padding_x(if toolbar_compact { 8. } else { 14. })
        .gap(if toolbar_compact { 6. } else { 10. })
        .align(Align::Center).background(bar);
    let control_bar = if floating_bar {
        control_bar.absolute(floating_left,8.).width(floating_width).radius(14.)
            .border(1., Color::Border).elevation(Elevation::PANEL)
    } else {
        control_bar.absolute(0.,TITLE_BAR_HEIGHT)
            .width_percent(100.).border(1., Color::Border)
    };
    control_bar.show(cx, |cx| {
        let local_error = app.remote.mic_error.as_deref().or(app.remote.audio_error.as_deref());
        let remote_mic_error = app.mic_enabled.then_some(app.remote.mic_detail.as_deref()).flatten();
        let visible_error = local_error.or(remote_mic_error);
        let title = controller_session_title(&app.code, &app.remote, &app.saved_devices, lang);
        session_stats(cx, &app.remote, &title, visible_error, lang);
        if let Some((position, count)) = session_position {
            let label = if toolbar_compact {
                format!("▦ {position}/{count}")
            } else {
                tr!(lang, format!("会话 {position}/{count}"), format!("Session {position}/{count}"))
            };
            if button(label).height(28.).primary_if(app.sessions_open).show(cx).clicked() {
                app.sessions_open = !app.sessions_open;
                app.quality_open = false;
                app.shortcuts_open = false;
                app.displays_open = false;
                app.clipboard_open = false;
                app.audio_open = false;
                app.mic_open = false;
                app.connection_open = false;
            }
        }
        if displays.len() > 1 {
            let current = displays
                .iter()
                .find(|display| display.index == app.remote.current_display);
            let label = current.map_or_else(
                || tr!(lang, "切换屏幕", "Displays").into(),
                |display| {
                    if toolbar_compact || display.name.is_empty() {
                        tr!(lang, format!("屏幕 {}", display.index + 1), format!("Display {}", display.index + 1))
                    } else {
                        display.name.clone()
                    }
                },
            );
            if button(label).height(28.).primary_if(app.displays_open).show(cx).clicked() {
                app.displays_open = !app.displays_open;
                app.quality_open = false;
                app.shortcuts_open = false;
                app.clipboard_open = false;
                app.audio_open = false;
                app.mic_open = false;
                app.sessions_open = false;
                app.connection_open = false;
            }
        }
        let preset = Quality::from_settings(&app.quality);
        let quality_name = preset.map(|preset| preset.label(lang)).unwrap_or(tr!(lang, "自定义", "Custom"));
        let quality_label = if short_labels { tr!(lang, "画质", "Quality").into() } else { tr!(lang, format!("画质：{quality_name}"), format!("Quality: {quality_name}")) };
        if button(quality_label).height(28.).primary_if(app.quality_open).show(cx).clicked() {
            app.quality_open = !app.quality_open;
            app.shortcuts_open = false;
            app.displays_open = false;
            app.clipboard_open = false;
            app.audio_open = false;
            app.mic_open = false;
            app.sessions_open = false;
            app.connection_open = false;
        }
        let view_label = match app.view_mode {
            ViewMode::Fit => tr!(lang, "适应", "Fit"),
            ViewMode::Original => "100%",
        };
        if button(view_label).height(28.).primary_if(app.view_mode == ViewMode::Original).show(cx).clicked() {
            dismiss_panel = true;
            toggle_view_mode = true;
        }
        let clipboard_label = if short_labels { tr!(lang, "剪贴板", "Clipboard") } else if app.clipboard_sync { tr!(lang, "剪贴板：同步", "Clipboard: Sync") } else { tr!(lang, "剪贴板：关闭", "Clipboard: Off") };
        if button(clipboard_label)
            .height(28.).primary_if(app.clipboard_open).show(cx).clicked() {
            app.clipboard_open = !app.clipboard_open;
            app.quality_open = false;
            app.shortcuts_open = false;
            app.displays_open = false;
            app.audio_open = false;
            app.mic_open = false;
            app.sessions_open = false;
            app.connection_open = false;
        }
        if button(tr!(lang, "快捷键", "Shortcuts")).height(28.).primary_if(app.shortcuts_open).show(cx).clicked() {
            app.shortcuts_open = !app.shortcuts_open;
            app.quality_open = false;
            app.displays_open = false;
            app.clipboard_open = false;
            app.audio_open = false;
            app.mic_open = false;
            app.sessions_open = false;
            app.connection_open = false;
        }
        let audio_has_error = app.remote.audio_error.is_some() || app.remote.remote_audio_error.is_some();
        let audio_label = audio_button_label(
            app.audio_enabled,
            audio_has_error,
            app.remote.audio_target_ms,
            toolbar_compact,
            lang,
        );
        if button(audio_label)
            .height(28.).primary_if(app.audio_open).show(cx).clicked() {
            app.audio_open = !app.audio_open;
            app.quality_open = false;
            app.shortcuts_open = false;
            app.displays_open = false;
            app.clipboard_open = false;
            app.mic_open = false;
            app.sessions_open = false;
            app.connection_open = false;
        }
        if let Some(mic_label) = microphone_button_label(
            app.remote.mic_state,
            app.mic_enabled,
            app.remote.mic_error.is_some(),
            toolbar_compact,
            lang,
        ) && button(mic_label)
            .height(28.).primary_if(app.mic_open).show(cx).clicked() {
            app.mic_open = !app.mic_open;
            app.quality_open = false;
            app.shortcuts_open = false;
            app.displays_open = false;
            app.clipboard_open = false;
            app.audio_open = false;
            app.sessions_open = false;
            app.connection_open = false;
        }
        if show_mouse_lock && app.remote.platform != Some(Platform::Android) {
            let mouse_label = if app.remote.mouse_locked {
                tr!(lang, "解除锁鼠", "Unlock mouse")
            } else {
                tr!(lang, "锁定鼠标", "Lock mouse")
            };
            if button(mouse_label)
                .height(28.)
                .primary_if(app.remote.mouse_locked).show(cx)
                .clicked()
            {
                dismiss_panel = true;
                toggle_mouse_lock = true;
            }
        }
        if button(if app.fullscreen { tr!(lang, "退出全屏", "Exit full screen") } else { tr!(lang, "全屏", "Full screen") })
            .height(28.).primary_if(app.fullscreen).show(cx).clicked() {
            dismiss_panel = true;
            toggle_fullscreen = true;
        }
        if button(if toolbar_compact { "⏻" } else { tr!(lang, "断开", "Disconnect") })
            .aria_label(tr!(lang, "断开并关闭当前会话", "Disconnect and close this session"))
            .height(28.).show(cx).clicked() {
            dismiss_panel = true;
            close_session = true;
        }
        if !toolbar_compact && app.remote.phase == RemotePhase::Connected {
            if cx.viewport_width() >= 1_440. {
                text(format!("{} × {}", app.remote.width, app.remote.height)).font_size(10.).color(Color::Muted).show(cx);
            }
            let route = if app.remote.direct { tr!(lang, "直连", "Direct") } else { tr!(lang, "中转", "Relayed") };
            let label = tr!(lang,
                format!("{route} · {}", app.remote.safety),
                format!("{route} · {}", app.remote.safety)
            );
            let accessibility_label = tr!(lang,
                format!("连接详情：{route}，安全码 {}", app.remote.safety),
                format!("Connection details: {route}, safety code {}", app.remote.safety)
            );
            if button(label).aria_label(accessibility_label)
                .height(28.).primary_if(app.connection_open).show(cx).clicked() {
                app.connection_open = !app.connection_open;
                app.quality_open = false;
                app.shortcuts_open = false;
                app.displays_open = false;
                app.clipboard_open = false;
                app.audio_open = false;
                app.mic_open = false;
                app.sessions_open = false;
            }
        }
    });
    if app.mouse_lock_hint_visible() {
        remote_mouse_lock_hint(cx, lang);
    }
    if dismiss_panel {
        app.close_session_panel();
    }
    if close_session {
        app.close_tab(app.active_tab_id);
        return;
    }
    if let Some(id) = selected_session {
        app.select_tab(id);
        return;
    }
    if let Some(index) = selected_display {
        app.displays_open = false;
        app.request_remote_focus();
        if let Some(backend) = &app.controller_backend {
            backend.select_display(index);
        }
    }
    if let Some(settings) = quality_settings {
        app.set_quality(settings);
    }
    if let Some(level) = enhance_setting {
        app.set_enhance(level);
    }
    if let Some(enabled) = local_cursor_setting {
        app.set_local_cursor(enabled);
    }
    if toggle_view_mode {
        app.toggle_view_mode();
    }
    if clipboard_setting.is_some_and(|enabled| enabled != app.clipboard_sync) {
        app.toggle_clipboard_sync();
    }
    if type_clipboard {
        app.clipboard_open = false;
        app.type_clipboard();
        app.request_remote_focus();
    }
    if audio_setting.is_some_and(|enabled| enabled != app.audio_enabled) {
        app.toggle_audio();
    }
    if av_sync_setting.is_some_and(|enabled| enabled != app.av_sync_enabled) {
        app.toggle_av_sync();
    }
    if mic_setting.is_some_and(|enabled| enabled != app.mic_enabled) {
        app.toggle_mic();
    }
    if toggle_mouse_lock
        && let Some(backend) = &app.controller_backend
    {
        backend.toggle_mouse_lock();
    }
    if toggle_fullscreen {
        app.toggle_fullscreen();
    }
    if let Some(command) = shortcut_command {
        app.shortcuts_open = false;
        app.request_remote_focus();
        if let Some(backend) = &app.controller_backend {
            match command {
                ShortcutCommand::Combo(keys) => backend.send_combo(keys),
                ShortcutCommand::System(action) => backend.send_system(action),
            }
        }
    }
}

#[component]
#[rustfmt::skip]
fn remote_mouse_lock_hint(cx: &mut Ui, lang: Lang) {
    row().absolute_bottom_right(0.,54.).width_full()
        .padding_x(16.).justify(Justify::Center)
        .elevation(Elevation::PANEL).show(cx, |cx| {
        column().width_percent(100.).max_width(650.).padding_x(16.).padding_y(10.).radius(10.).background(Color::Panel).border(1., Color::Border).show(cx, |cx| text(tr!(lang,
            "鼠标已锁定在画面上，长按 Esc 或按 Ctrl + Alt + Shift + M 解除",
            "The mouse is locked to the picture. Hold Esc or press Ctrl + Alt + Shift + M to unlock"
        )).font_size(12.).weight(650).show(cx));
    });
}

#[component]
#[rustfmt::skip]
fn connection_panel(cx: &mut Ui, remote: &RemoteSnapshot, fullscreen: bool, lang: Lang) {
    let route = if remote.direct { tr!(lang, "直连", "Direct") } else { tr!(lang, "中转", "Relayed") };
    let width = (cx.viewport_width() - 16.).min(430.);
    let right = remote_panel_right(cx.viewport_width(), fullscreen);
    let panel = scroll().absolute_right(right, if fullscreen {54.} else {SESSION_POPOVER_TOP});
    let _ = panel
        .width(width).height(256.).padding(14.).gap(12.).radius(14.)
        .background(Color::Panel).border(1., Color::Border).elevation(Elevation::PANEL).show(cx, |cx| {
            column().width_percent(100.).show(cx, |cx| text(tr!(lang, "连接与安全", "Connection & security")).font_size(12.).weight(720).show(cx));
            column().width_percent(100.).gap(5.).show(cx, |cx| {
                row().width_percent(100.).align(Align::Center).gap(8.).show(cx, |cx| {
                    text(tr!(lang, "画面路径", "Video route")).font_size(10.).color(Color::Muted).grow(1.).show(cx);
                    text(route).font_size(11.).weight(700).color(if remote.direct { Color::Success } else { Color::Warning }).show(cx);
                });
                column().width_percent(100.).show(cx, |cx| text(tr!(lang,
                    "直连表示两台设备直接传输、不经过服务器；中转表示画面经过服务器。两条路径都可用时，Airhand 自动选择延迟更低的一条。",
                    "Direct sends video between the two devices without going through the server. Relayed sends it through the server. When both paths work, Airhand automatically uses the one with lower latency."
                )).font_size(10.).color(Color::Muted).show(cx));
            });
            column().width_percent(100.).gap(5.).show(cx, |cx| {
                row().width_percent(100.).align(Align::Center).gap(8.).show(cx, |cx| {
                    text(tr!(lang, "安全码", "Safety code")).font_size(10.).color(Color::Muted).grow(1.).show(cx);
                    text(remote.safety.as_str()).font_size(12.).weight(720).show(cx);
                });
                column().width_percent(100.).show(cx, |cx| text(remote_safety_hint(lang)).font_size(10.).color(Color::Muted).show(cx));
            });
        });
}

fn remote_safety_hint(lang: Lang) -> &'static str {
    tr!(
        lang,
        "端到端加密。对方电脑 Airhand 菜单里显示的安全码相同，就说明中间没有人。",
        "End-to-end encrypted. If the Airhand menu on the remote computer shows the same safety code, nobody is in between."
    )
}

#[component]
#[rustfmt::skip]
fn remote_session_overlay(cx: &mut Ui, app: &mut Application) {
    let lang = app.details.lang;
    let phase = app.remote.phase;
    let problem = app.remote.problem.clone();
    let needs_pairing = problem.as_ref().is_some_and(problem_needs_pairing);
    let approval_title = (phase == RemotePhase::AwaitingApproval).then(|| {
        let name = controller_session_title(
            &app.code,
            &app.remote,
            &app.saved_devices,
            lang,
        );
        tr!(lang,
            format!("等待 {name} 同意"),
            format!("Waiting for {name} to accept")
        )
    });
    let (title, hint) = match phase {
        RemotePhase::Waiting => (
            tr!(lang, "等待对方重新上线", "Waiting for the remote computer"),
            tr!(lang, "无需反复操作；对方上线后会自动继续。", "No action is needed. The session will continue automatically when it comes online."),
        ),
        RemotePhase::AwaitingApproval => (
            tr!(lang, "等待对方同意", "Waiting for approval"),
            tr!(lang, "对方设备上已经弹出连接请求，同意后会自动开始。", "A request appeared on the other device; the session starts automatically once it is accepted."),
        ),
        RemotePhase::Connecting => (
            tr!(lang, "正在连接", "Connecting"),
            tr!(lang, "Airhand 正在安全地连接这台设备。", "Airhand is securely connecting to this computer."),
        ),
        RemotePhase::Reconnecting => (
            tr!(lang, "正在恢复连接", "Restoring connection"),
            tr!(lang, "Airhand 正在安全地重新连接这台设备。", "Airhand is securely reconnecting to this computer."),
        ),
        RemotePhase::Failed => (
            if app.retry_count > 0 {
                tr!(lang, "无法重新连接", "Couldn't reconnect")
            } else {
                tr!(lang, "连接已中断", "Connection lost")
            },
            tr!(lang, "检查下面的原因，然后重新连接或关闭会话。", "Review the reason below, then reconnect or close the session."),
        ),
        RemotePhase::Idle | RemotePhase::Connected => (
            tr!(lang, "远程会话已结束", "Remote session ended"),
            tr!(lang, "可以重新连接或关闭这个会话。", "You can reconnect or close this session."),
        ),
    };
    let title = approval_title.as_deref().unwrap_or(title);
    let failed = matches!(phase, RemotePhase::Failed | RemotePhase::Idle);
    let mut retry = false;
    let mut close = false;

    column().absolute(0.,0.).width_full().height_full()
        .background(Color::Surface).opacity(0.78).show(cx, |_| {});
    column().absolute(0.,0.).width_full().height_full()
        .padding(24.).align(Align::Center).justify(Justify::Center).show(cx, |cx| {
        column().width_percent(100.).max_width(440.).padding(22.).gap(13.)
            .radius(18.).background(Color::Panel).border(1., if failed { Color::Danger } else { Color::Border })
            .elevation(Elevation::PANEL).show(cx, |cx| {
            row().align(Align::Center).gap(11.).show(cx, |cx| {
                if failed {
                    column().width(30.).height(30.).radius(10.).background(Color::Control)
                        .align(Align::Center).justify(Justify::Center).show(cx, |cx| {
                        text("!").font_size(16.).weight(800).color(Color::Danger).show(cx);
                    });
                } else {
                    column().width(30.).height(30.).align(Align::Center).justify(Justify::Center).show(cx, |cx| {
                        spinner(cx,18.);
                    });
                }
                column().width(0.).grow(1.).gap(3.).show(cx, |cx| {
                    text(title).font_size(17.).weight(700).show(cx);
                    column().width_percent(100.).show(cx, |cx| text(hint).font_size(10.).color(Color::Muted).show(cx));
                });
            });
            if let Some(problem) = &problem {
                column().width_percent(100.).padding(11.).radius(10.).background(Color::Surface).show(cx, |cx| text(connection_problem_text(problem, lang)).font_size(10.).color(if failed { Color::Danger } else { Color::Warning }).show(cx));
            }
            if phase == RemotePhase::Reconnecting && app.retry_count > 0 {
                column().width_percent(100.).show(cx, |cx| text(tr!(lang,
                    format!("第 {} 次尝试", app.retry_count),
                    format!("Attempt {}", app.retry_count)
                )).font_size(10.).color(Color::Muted).show(cx));
            }
            if phase == RemotePhase::AwaitingApproval && !app.remote.safety.trim().is_empty() {
                column().width_percent(100.).gap(3.).show(cx, |cx| {
                    column().width_percent(100.).show(cx, |cx| text(tr!(lang,
                        format!("安全码 {}", app.remote.safety),
                        format!("Safety code {}", app.remote.safety)
                    )).font_size(11.).weight(680).show(cx));
                    column().width_percent(100.).show(cx, |cx| text(remote_safety_hint(lang)).font_size(9.).color(Color::Muted).show(cx));
                });
            }
            if failed && needs_pairing {
                let response = text_input(tr!(lang, "对方当前的配对码", "Current pairing code"), &mut app.pairing)
                    .placeholder("000 000").font_size(18.).height(46.).autofocus(true).show(cx);
                if response.changed() { app.pairing = sanitize_code(&app.pairing); }
                if response.submitted() && app.pairing.len() == 6 { retry = true; }
            }
            row().justify(Justify::End).gap(9.).wrap(true).show(cx, |cx| {
                if button(tr!(lang, "关闭会话", "Close session")).height(34.).show(cx).clicked() {
                    close = true;
                }
                if failed && button(if needs_pairing { tr!(lang, "配对并重新连接", "Pair and reconnect") } else { tr!(lang, "重新连接", "Reconnect") })
                    .height(34.).primary().disabled(needs_pairing && app.pairing.len() != 6).show(cx).clicked() {
                    retry = true;
                }
            });
        });
    });
    if close {
        app.close_tab(app.active_tab_id);
    } else if retry {
        app.retry_at = None;
        app.retry_count = 0;
        app.retry_signal_seen = app.remote.retry_signal;
        app.connect_attempt();
    }
}

#[rustfmt::skip]
fn fullscreen_session_panel(
    cx: &mut Ui,
    sessions: &[FullscreenSessionChoice],
    fullscreen: bool,
    lang: Lang,
) -> Option<u64> {
    let mut selected = None;
    let width = (cx.viewport_width() - 16.).min(420.);
    let right = remote_panel_right(cx.viewport_width(), fullscreen);
    let panel = scroll().absolute_right(right, if fullscreen {54.} else {SESSION_POPOVER_TOP});
    let _ = panel
        .width(width).height(300.)
        .padding(12.).gap(7.).radius(14.)
        .background(Color::Panel).border(1., Color::Border).elevation(Elevation::PANEL).show(cx, |cx| {
            let _ = row().align(Align::Center).gap(8.).show(cx, |cx| {
                text(tr!(lang, "切换远程会话", "Switch remote session"))
                    .font_size(11.).weight(700).grow(1.).show(cx);
                text(format!("{}", sessions.len())).font_size(10.).color(Color::Muted).show(cx);
            });
            for session in sessions {
                cx.keyed(session.id as usize, |cx| {
                    let marker = match session.phase {
                        RemotePhase::Connected => "●",
                        RemotePhase::Failed | RemotePhase::Idle => "⚠",
                        _ => "◌",
                    };
                    let current = if session.active { tr!(lang, "当前 · ", "Current · ") } else { "" };
                    let label = format!("{marker} {current}{}    {}", session.title, session.detail);
                    if button(label).width_percent(100.).height(34.)
                        .primary_if(session.active).show(cx).clicked() {
                        selected = Some(session.id);
                    }
                });
            }
    });
    selected
}

#[rustfmt::skip]
fn display_panel(
    cx: &mut Ui,
    displays: &[DisplayInfo],
    current: u8,
    compact: bool,
    fullscreen: bool,
    lang: Lang,
) -> Option<u8> {
    let mut selected = None;
    let width = (cx.viewport_width() - 16.).min(if compact { 360. } else { 660. });
    let right = remote_panel_right(cx.viewport_width(), fullscreen);
    let panel = scroll().absolute_right(right, if fullscreen {54.} else {SESSION_POPOVER_TOP});
    let _ = panel
        .width(width).height(if compact { 230. } else { 180. })
        .padding_x(14.).padding_y(10.).gap(7.).radius(14.)
        .background(Color::Panel).border(1., Color::Border).elevation(Elevation::PANEL).show(cx, |cx| {
        let _ = row().min_height(18.).align(Align::Center).gap(8.).show(cx, |cx| {
            text(tr!(lang, "切换显示器", "Switch display")).font_size(10.).weight(700).show(cx);
            column().width(0.).grow(1.).show(cx, |cx| text(tr!(lang, "选择后立即切换远端画面", "Select a display to switch the remote picture immediately")).font_size(9.).color(Color::Muted).ellipsis(true).show(cx));
        });
        let _ = row().gap(6.).wrap(true).show(cx, |cx| {
            for display in displays {
                cx.keyed(display.index as usize, |cx| {
                    let active = display.index == current;
                    let name = if display.name.is_empty() {
                        tr!(lang, format!("屏幕 {}", display.index + 1), format!("Display {}", display.index + 1))
                    } else {
                        display.name.clone()
                    };
                    let primary = if display.primary { tr!(lang, " · 主屏", " · Primary") } else { "" };
                    let accessible = tr!(
                        lang,
                        format!("{name}{primary}，{} × {}", display.width, display.height),
                        format!("{name}{primary}, {} × {}", display.width, display.height)
                    );
                    let response = button_base(accessible)
                        .width(if compact { 155. } else { 190. }).height(48.)
                        .padding_x(11.).padding_y(6.).align(Align::Center).radius(10.)
                        .background(if active { Color::Selection } else { Color::Control })
                        .border(1., if active { Color::AccentHover } else { Color::Border })
                        .selected(active)
                        .show_children(cx, |cx| {
                            let _ = column().width(0.).grow(1.).gap(2.).show(cx, |cx| {
                                column().width_percent(100.).show(cx, |cx| text(format!("{name}{primary}")).font_size(10.).weight(650).ellipsis(true).show(cx));
                                text(format!("{} × {}", display.width, display.height)).font_size(9.).color(Color::Muted).show(cx);
                            });
                        });
                    if response.response.clicked() {
                        selected = Some(display.index);
                    }
                });
            }
        });
    });
    selected
}

#[rustfmt::skip]
fn clipboard_panel(
    cx: &mut Ui,
    current: bool,
    fullscreen: bool,
    lang: Lang,
) -> (Option<bool>, bool) {
    let mut next = current;
    let mut type_clipboard = false;
    let width = (cx.viewport_width() - 16.).min(360.);
    let right = remote_panel_right(cx.viewport_width(), fullscreen);
    let panel = column().absolute_right(right, if fullscreen {54.} else {SESSION_POPOVER_TOP});
    let _ = panel
        .width(width).padding(10.).gap(7.).radius(14.)
        .background(Color::Panel).border(1., Color::Border).elevation(Elevation::PANEL).show(cx, |cx| {
        let _ = row().min_height(44.).align(Align::Center).gap(10.).padding_x(4.).show(cx, |cx| {
            let _ = column().width(0.).grow(1.).gap(2.).show(cx, |cx| {
                text(tr!(lang, "同步剪贴板", "Clipboard sync")).font_size(11.).weight(680).show(cx);
                column().width_percent(100.).show(cx, |cx| text(tr!(lang,
                    "自动在本机与远端之间同步文本剪贴板",
                    "Automatically sync text clipboard between this device and the remote"
                )).font_size(9.).color(Color::Muted).show(cx));
            });
            switch(tr!(lang, "同步剪贴板", "Clipboard sync"), &mut next).show(cx);
        });
        if button(tr!(lang, "把本机剪贴板输入远端", "Type local clipboard on remote"))
            .aria_label(tr!(lang, "把本机剪贴板文本输入远端", "Type local clipboard text on the remote"))
            .width_percent(100.).height(34.).show(cx).clicked() {
            type_clipboard = true;
        }
        column().padding_x(4.).show(cx, |cx| text(tr!(lang,
            "适合密码框或不允许直接粘贴的应用",
            "Useful for password fields and apps that block paste"
        )).font_size(9.).color(Color::Muted).show(cx));
    });
    ((next != current).then_some(next), type_clipboard)
}

fn audio_panel_hint(remote: &RemoteSnapshot, enabled: bool, lang: Lang) -> String {
    if !enabled {
        return tr!(lang, "远端声音已静音", "Remote sound is muted").into();
    }
    if let Some(error) = remote.audio_error.as_deref() {
        return tr!(
            lang,
            format!("本机播放失败：{error}"),
            format!("Local playback failed: {error}")
        );
    }
    if let Some(error) = remote.remote_audio_error.as_deref() {
        return tr!(
            lang,
            format!("远端采集失败：{error}"),
            format!("Remote capture failed: {error}")
        );
    }
    let target = if remote.audio_target_ms == 0 {
        60
    } else {
        remote.audio_target_ms
    };
    tr!(
        lang,
        format!("自适应抖动缓冲 · 当前目标 {target} ms"),
        format!("Adaptive jitter buffer · current target {target} ms")
    )
}

#[rustfmt::skip]
fn audio_panel(
    cx: &mut Ui,
    current_audio: bool,
    current_sync: bool,
    remote: &RemoteSnapshot,
    fullscreen: bool,
    lang: Lang,
) -> (Option<bool>, Option<bool>) {
    let mut next_audio = current_audio;
    let mut next_sync = current_sync;
    let width = (cx.viewport_width() - 16.).min(390.);
    let right = remote_panel_right(cx.viewport_width(), fullscreen);
    let panel = column().absolute_right(right, if fullscreen {54.} else {SESSION_POPOVER_TOP});
    let _ = panel
        .width(width).padding(10.).gap(7.).radius(14.)
        .background(Color::Panel).border(1., Color::Border).elevation(Elevation::PANEL).show(cx, |cx| {
        let _ = row().min_height(48.).align(Align::Center).gap(10.).padding_x(4.).show(cx, |cx| {
            let _ = column().width(0.).grow(1.).gap(2.).show(cx, |cx| {
                text(tr!(lang, "播放远端声音", "Play remote sound")).font_size(11.).weight(680).show(cx);
                column().width_percent(100.).show(cx, |cx| text(audio_panel_hint(remote, next_audio, lang)).font_size(9.).color(if remote.audio_error.is_some() || remote.remote_audio_error.is_some() { Color::Danger } else { Color::Muted }).show(cx));
            });
            switch(tr!(lang, "播放远端声音", "Play remote sound"), &mut next_audio).show(cx);
        });
        row().height(1.).background(Color::Border).show(cx, |_| {});
        let _ = row().min_height(52.).align(Align::Center).gap(10.).padding_x(4.).show(cx, |cx| {
            let _ = column().width(0.).grow(1.).gap(2.).show(cx, |cx| {
                text(tr!(lang, "自适应音画同步", "Adaptive A/V sync")).font_size(11.).weight(680)
                    .color(if next_audio { Color::Foreground } else { Color::Muted }).show(cx);
                column().width_percent(100.).show(cx, |cx| text(av_sync_button_label(next_audio, next_sync, remote, false, lang)).font_size(9.).color(Color::Muted).show(cx));
            });
            switch(tr!(lang, "自适应音画同步", "Adaptive A/V sync"), &mut next_sync)
                .disabled(!next_audio).show(cx);
        });
    });
    (
        (next_audio != current_audio).then_some(next_audio),
        (next_sync != current_sync).then_some(next_sync),
    )
}

fn mic_panel_hint(remote: &RemoteSnapshot, enabled: bool, lang: Lang) -> String {
    if let Some(error) = remote.mic_error.as_deref() {
        return tr!(
            lang,
            format!("本机麦克风失败：{error}"),
            format!("Local microphone failed: {error}")
        );
    }
    match remote.mic_state {
        Some(MicState::NoDevice) => tr!(
            lang,
            "远端没有可用的虚拟麦克风",
            "The remote has no virtual microphone"
        )
        .into(),
        Some(MicState::Busy) => tr!(
            lang,
            "远端麦克风正被另一控制端使用",
            "The remote microphone is in use by another controller"
        )
        .into(),
        Some(MicState::Failed) => tr!(
            lang,
            format!(
                "远端麦克风打开失败：{}",
                remote.mic_detail.as_deref().unwrap_or("—")
            ),
            format!(
                "Remote microphone failed: {}",
                remote.mic_detail.as_deref().unwrap_or("—")
            )
        ),
        Some(MicState::Ready) if enabled && remote.mic_enabled => tr!(
            lang,
            "正在把本机麦克风发送到远端",
            "Sending this microphone to the remote"
        )
        .into(),
        Some(MicState::Ready) => tr!(
            lang,
            "远端已准备接收麦克风",
            "The remote is ready to receive microphone audio"
        )
        .into(),
        _ => tr!(
            lang,
            "远端暂不支持麦克风输入",
            "The remote does not currently support microphone input"
        )
        .into(),
    }
}

#[rustfmt::skip]
fn mic_panel(
    cx: &mut Ui,
    current: bool,
    remote: &RemoteSnapshot,
    fullscreen: bool,
    lang: Lang,
) -> Option<bool> {
    let mut next = current;
    let width = (cx.viewport_width() - 16.).min(390.);
    let unavailable = remote.mic_state != Some(MicState::Ready);
    let right = remote_panel_right(cx.viewport_width(), fullscreen);
    let panel = column().absolute_right(right, if fullscreen {54.} else {SESSION_POPOVER_TOP});
    let _ = panel
        .width(width).padding(10.).gap(7.).radius(14.)
        .background(Color::Panel).border(1., Color::Border).elevation(Elevation::PANEL).show(cx, |cx| {
        let _ = row().min_height(52.).align(Align::Center).gap(10.).padding_x(4.).show(cx, |cx| {
            let _ = column().width(0.).grow(1.).gap(2.).show(cx, |cx| {
                text(tr!(lang, "发送本机麦克风", "Send this microphone")).font_size(11.).weight(680).show(cx);
                column().width_percent(100.).show(cx, |cx| text(mic_panel_hint(remote, next, lang)).font_size(9.).color(if remote.mic_error.is_some() || (next && unavailable) { Color::Danger } else { Color::Muted }).show(cx));
            });
            switch(tr!(lang, "发送本机麦克风", "Send this microphone"), &mut next)
                .disabled(unavailable).show(cx);
        });
    });
    (next != current).then_some(next)
}

const QUALITY_MIN_KBPS: f64 = 500.;
const QUALITY_MAX_KBPS: f64 = 50_000.;

fn bitrate_slider_position(kbps: u32) -> f64 {
    let kbps = f64::from(kbps).clamp(QUALITY_MIN_KBPS, QUALITY_MAX_KBPS);
    (kbps / QUALITY_MIN_KBPS).ln() / (QUALITY_MAX_KBPS / QUALITY_MIN_KBPS).ln() * 100.
}

fn bitrate_from_slider(position: f64) -> u32 {
    let position = position.clamp(0., 100.);
    let kbps = QUALITY_MIN_KBPS * (QUALITY_MAX_KBPS / QUALITY_MIN_KBPS).powf(position / 100.);
    if kbps >= 10_000. {
        (kbps / 1_000.).round() as u32 * 1_000
    } else {
        (kbps / 100.).round() as u32 * 100
    }
}

fn quality_bitrate_label(kbps: u32) -> String {
    if kbps >= 10_000 {
        format!("{} Mbps", kbps / 1_000)
    } else if kbps >= 1_000 {
        format!("{:.1} Mbps", f64::from(kbps) / 1_000.)
    } else {
        format!("{kbps} kbps")
    }
}

#[derive(Clone, Copy)]
struct PanelContext {
    fullscreen: bool,
    lang: Lang,
}

#[rustfmt::skip]
fn quality_panel(
    cx: &mut Ui,
    current: QualitySettings,
    current_enhance: EnhanceLevel,
    current_local_cursor: bool,
    display_error: Option<&str>,
    remote: &RemoteSnapshot,
    panel: PanelContext,
) -> (Option<QualitySettings>, Option<EnhanceLevel>, Option<bool>) {
    let PanelContext { fullscreen, lang } = panel;
    let mut next = current;
    let active_codec = active_quality_codec(current.codec, remote.encoder_codec);
    let mut next_enhance = current_enhance;
    let mut next_local_cursor = current_local_cursor;
    let supported = video_decoder::supported_codecs()
        .into_iter()
        .filter(|codec| !remote.unusable_codecs.contains(codec))
        .collect::<Vec<_>>();
    let width = (cx.viewport_width() - 16.).min(620.);
    let height = (cx.viewport_size()[1] - 100.).clamp(220., 396.);
    let right = remote_panel_right(cx.viewport_width(), fullscreen);
    let panel = scroll().absolute_right(right, if fullscreen {54.} else {SESSION_POPOVER_TOP});
    let _ = panel
        .width(width).height(height)
        .padding_x(14.).padding_y(9.).gap(8.).radius(14.)
        .background(Color::Panel).border(1., Color::Border).elevation(Elevation::PANEL).show(cx, |cx| {
        let _ = row().min_height(22.).align(Align::Center).gap(10.).show(cx, |cx| {
            text(tr!(lang, "画质设置", "Quality settings")).font_size(11.).weight(700).show(cx);
            column().width(0.).grow(1.).show(cx, |cx| text(tr!(lang, "只改变远端编码；100% 显示在底栏单独设置", "Controls remote encoding; 100% view remains a separate toolbar setting")).font_size(9.).color(Color::Muted).ellipsis(true).show(cx));
            if !remote.codec.is_empty() {
                let kind = match remote.encoder_hardware {
                    Some(true) => tr!(lang, "硬件编码", "Hardware"),
                    Some(false) => tr!(lang, "软件编码", "Software"),
                    None => "",
                };
                let size = (remote.encoder_width > 0 && remote.encoder_height > 0)
                    .then(|| format!("{} × {}", remote.encoder_width, remote.encoder_height));
                let detail = match (kind.is_empty(), size) {
                    (true, None) => remote.codec.clone(),
                    (false, None) => format!("{} · {kind}", remote.codec),
                    (true, Some(size)) => format!("{} · {size}", remote.codec),
                    (false, Some(size)) => format!("{} · {kind} · {size}", remote.codec),
                };
                column().max_width(230.).show(cx, |cx| text(detail).font_size(9.).color(Color::Muted).ellipsis(true).show(cx));
            }
        });

        let _ = row().min_height(32.).align(Align::Center).gap(8.).show(cx, |cx| {
            column().width(70.).show(cx, |cx| text(tr!(lang, "预设", "Preset")).font_size(10.).color(Color::Muted).show(cx));
            for preset in [Quality::Saver, Quality::Balanced, Quality::Smooth, Quality::Hd, Quality::Native] {
                cx.keyed(preset.label(lang), |cx| {
                    if button(preset.label(lang)).height(28.).grow(1.)
                        .primary_if(Quality::from_settings(&next) == Some(preset)).show(cx).clicked() {
                        next = preset.apply(next);
                    }
                });
            }
        });

        let _ = row().min_height(32.).align(Align::Center).gap(8.).show(cx, |cx| {
            column().width(70.).show(cx, |cx| text(tr!(lang, "分辨率", "Resolution")).font_size(10.).color(Color::Muted).show(cx));
            for (value, label) in [(720, "720p"), (1080, "1080p"), (1440, "1440p"), (2160, "4K"), (0, tr!(lang, "原画", "Native"))] {
                cx.keyed(value as usize, |cx| {
                    if button(label).height(28.).primary_if(next.max_short == value).show(cx).clicked() {
                        next.max_short = value;
                    }
                });
            }
        });
        let _ = row().min_height(32.).align(Align::Center).gap(8.).show(cx, |cx| {
            text(tr!(lang, "帧率", "Frame rate")).font_size(10.).color(Color::Muted).show(cx);
            for value in [15, 24, 30, 60, 90, 120] {
                cx.keyed(10_000 + value as usize, |cx| {
                    if button(format!("{value}")).height(28.).primary_if(next.fps == value).show(cx).clicked() {
                        next.fps = value;
                    }
                });
            }
        });

        let _ = row().min_height(34.).align(Align::Center).gap(10.).clip(true).show(cx, |cx| {
            column().width(70.).show(cx, |cx| text(tr!(lang, "码率上限", "Bitrate cap")).font_size(10.).color(Color::Muted).show(cx));
            // Plico normalizes controlled sliders during declaration. Feed it
            // an already quantized position so a custom bitrate does not ask
            // for another rebuild on every settling pass.
            let mut slider_position = (bitrate_slider_position(next.bitrate_kbps) * 2.).round() / 2.;
            if slider(tr!(lang, "码率上限", "Bitrate cap"), &mut slider_position, 0.0..=100.0).step(0.5).width(220.).show(cx).changed() {
                next.bitrate_kbps = bitrate_from_slider(slider_position);
            }
            column().width(74.).show(cx, |cx| text(quality_bitrate_label(next.bitrate_kbps)).font_size(10.).weight(650).show(cx));
            switch(tr!(lang, "自适应网络", "Adaptive"), &mut next.adaptive).show(cx);
        });

        let _ = row().min_height(32.).align(Align::Center).gap(8.).show(cx, |cx| {
            column().width(70.).show(cx, |cx| text(tr!(lang, "编码", "Codec")).font_size(10.).color(Color::Muted).show(cx));
            for (index, (codec, label)) in [(Codec::AV1, "AV1"), (Codec::H265, "H.265 / HEVC"), (Codec::H264, "H.264"), (Codec::AV1High, "AV1 4:4:4")].into_iter().enumerate() {
                cx.keyed(20_000 + index, |cx| {
                    if button(label).height(28.)
                        .disabled(!remote::codec_supported_by_both(codec, &supported, &remote.host_codecs))
                        .primary_if(active_codec == codec).show(cx).clicked() {
                        next.codec = codec;
                    }
                });
            }
        });
        row().height(1.).shrink(0.).background(Color::Border).show(cx, |_| {});
        let _ = row().min_height(18.).align(Align::Center).gap(8.).show(cx, |cx| {
            text(tr!(lang, "本机显示", "On this device")).font_size(10.).weight(700).show(cx);
            column().width(0.).grow(1.).show(cx, |cx| text(tr!(lang, "由本机 GPU 放大并锐化，不增加网络带宽", "GPU upscale and sharpening; no extra network bandwidth")).font_size(9.).color(Color::Muted).ellipsis(true).show(cx));
        });
        let _ = row().min_height(32.).align(Align::Center).gap(8.).show(cx, |cx| {
            column().width(70.).show(cx, |cx| text(tr!(lang, "画面增强", "Enhancement")).font_size(10.).color(Color::Muted).show(cx));
            for (index, level) in EnhanceLevel::ALL.into_iter().enumerate() {
                cx.keyed(40_000 + index, |cx| {
                    if button(level.label(lang)).height(28.).grow(1.)
                        .primary_if(next_enhance == level).show(cx).clicked() {
                        next_enhance = level;
                    }
                });
            }
        });
        let _ = row().min_height(32.).align(Align::Center).gap(8.).show(cx, |cx| {
            column().width(70.).show(cx, |cx| text(tr!(lang, "本地光标", "Local cursor")).font_size(10.).color(Color::Muted).show(cx));
            column().width(0.).grow(1.).show(cx, |cx| text(tr!(lang,
                "画面含光标时仍显示跟手的本机光标",
                "Keep the responsive local cursor when it is also in the frame"
            )).font_size(9.).color(Color::Muted).ellipsis(true).show(cx));
            switch(tr!(lang, "本地光标", "Local cursor"), &mut next_local_cursor).show(cx);
        });
        if let Some(error) = display_error {
            text(error).font_size(9.).color(Color::Danger).show(cx);
        }
    });
    (
        (next != current).then_some(next),
        (next_enhance != current_enhance).then_some(next_enhance),
        (next_local_cursor != current_local_cursor).then_some(next_local_cursor),
    )
}

fn active_quality_codec(requested: Codec, encoder: Option<Codec>) -> Codec {
    encoder.unwrap_or(requested)
}

#[rustfmt::skip]
fn shortcut_panel(
    cx: &mut Ui,
    platform: Option<Platform>,
    os: &str,
    actions: &[SystemAction],
    compact: bool,
    fullscreen: bool,
    lang: Lang,
) -> Option<ShortcutCommand> {
    let mut selected = None;
    let title = if actions.is_empty() { tr!(lang, "远端快捷键", "Remote shortcuts") } else { tr!(lang, "远端系统操作", "Remote system actions") };
    let width = (cx.viewport_width() - 16.).min(if compact { 360. } else { 720. });
    let right = remote_panel_right(cx.viewport_width(), fullscreen);
    let panel = scroll().absolute_right(right, if fullscreen {54.} else {SESSION_POPOVER_TOP});
    let _ = panel
        .width(width).height(if compact { 260. } else { 190. })
        .padding_x(14.).padding_y(9.).gap(6.).radius(14.)
        .background(Color::Panel).border(1., Color::Border).elevation(Elevation::PANEL).show(cx, |cx| {
        let _ = row().height(16.).align(Align::Center).show(cx, |cx| {
            text(title).font_size(10.).color(Color::Muted).show(cx);
            row().grow(1.).show(cx, |_| {});
            text(tr!(lang, "选择后立即发送；组合键会自动释放", "Sent immediately; key combinations are released automatically")).font_size(9.).color(Color::Muted).show(cx);
        });
        let _ = row().grow(1.).gap(6.).wrap(true).clip(true).show(cx, |cx| {
            if actions.is_empty() {
                for (index, shortcut) in shortcuts_for(platform, os).iter().enumerate() {
                    cx.keyed(index, |cx| {
                        if button(shortcut.label(lang)).height(26.).show(cx).clicked() {
                            selected = Some(ShortcutCommand::Combo(shortcut.keys));
                        }
                    });
                }
            } else {
                for (index, action) in actions.iter().copied().enumerate() {
                    cx.keyed(index, |cx| {
                        if button(system_action_label(action, lang)).height(26.).show(cx).clicked() {
                            selected = Some(ShortcutCommand::System(action));
                        }
                    });
                }
            }
        });
    });
    selected
}

#[component]
#[rustfmt::skip]
fn session_stats(cx: &mut Ui, remote: &RemoteSnapshot, title: &str, error: Option<&str>, lang: Lang) {
    let wide = cx.viewport_width() >= 1_440.;
    row().width(0.).grow(1.).height(30.).padding_x(8.).gap(7.).align(Align::Center)
        .radius(15.).background(Color::Panel).clip(true).show(cx, |cx| {
        let live = remote.phase == RemotePhase::Connected;
        column().width(6.).height(6.).shrink(0.).radius(3.).background(if live { Color::Success } else if remote.phase == RemotePhase::Failed { Color::Danger } else { Color::Warning }).show(cx, |_| {});
        column().width(0.).grow(1.).show(cx, |cx| text(title).font_size(11.).weight(650).ellipsis(true).show(cx));
        if let Some(error) = error {
            if wide {
                column().max_width(180.).show(cx, |cx| text(i18n::runtime_text(lang, error)).font_size(10.).color(Color::Danger).ellipsis(true).show(cx));
            }
        } else if live && wide {
            text(format!("{:.0} fps", remote.fps)).font_size(10.).color(Color::Muted).show(cx);
            text(format_bitrate(remote.kbps)).font_size(10.).color(Color::Muted).show(cx);
            text(remote.rtt_ms.map(|v| format!("{v:.0} ms")).unwrap_or_else(|| "— ms".into())).font_size(10.).color(Color::Muted).show(cx);
        } else if !live {
            let label = match remote.phase {
                RemotePhase::Waiting => tr!(lang, "等待上线", "Waiting"),
                RemotePhase::AwaitingApproval => tr!(lang, "等待同意", "Approval"),
                RemotePhase::Connecting => tr!(lang, "正在连接", "Connecting"),
                RemotePhase::Reconnecting => tr!(lang, "正在重连", "Reconnecting"),
                RemotePhase::Failed | RemotePhase::Idle => tr!(lang, "已中断", "Interrupted"),
                RemotePhase::Connected => unreachable!(),
            };
            text(label).font_size(10.).weight(650).color(if remote.phase == RemotePhase::Failed { Color::Danger } else { Color::Warning }).show(cx);
        }
    });
}

fn format_bitrate(kbps: f32) -> String {
    if !kbps.is_finite() || kbps <= 0. {
        return "— kbps".into();
    }
    if kbps >= 1_000. {
        format!("{:.1} Mbps", kbps / 1_000.)
    } else {
        format!("{kbps:.0} kbps")
    }
}

fn audio_button_label(
    enabled: bool,
    has_error: bool,
    target_ms: u32,
    compact: bool,
    lang: Lang,
) -> String {
    if compact && !enabled {
        tr!(lang, "声音", "Sound").into()
    } else if compact {
        tr!(lang, "静音", "Muted").into()
    } else if !enabled {
        tr!(lang, "声音：关", "Sound: Off").into()
    } else if has_error {
        tr!(lang, "声音：异常", "Sound: Problem").into()
    } else {
        let target_ms = if target_ms == 0 { 60 } else { target_ms };
        tr!(
            lang,
            format!("声音：{target_ms} ms"),
            format!("Sound: {target_ms} ms")
        )
    }
}

fn av_sync_button_label(
    audio_enabled: bool,
    sync_enabled: bool,
    remote: &RemoteSnapshot,
    compact: bool,
    lang: Lang,
) -> String {
    if !audio_enabled || !sync_enabled {
        return if compact {
            "A/V".into()
        } else {
            tr!(lang, "音画同步", "A/V sync").into()
        };
    }
    if remote.av_skew_ms.is_none() {
        return if compact {
            "A/V·…".into()
        } else {
            tr!(lang, "音画同步 · 等待时钟", "A/V sync · Waiting").into()
        };
    }
    if remote.av_extra_audio_ms > 0 {
        return if compact {
            format!("A/V·A+{}", remote.av_extra_audio_ms)
        } else {
            tr!(
                lang,
                format!("音画同步 · 音频 +{} ms", remote.av_extra_audio_ms),
                format!("A/V sync · Audio +{} ms", remote.av_extra_audio_ms)
            )
        };
    }
    let video_delay = remote.av_video_delay_ms.max(0.).round() as u32;
    if video_delay >= 5 {
        return if compact {
            format!("A/V·V+{video_delay}")
        } else {
            tr!(
                lang,
                format!("音画同步 · 视频 +{video_delay} ms"),
                format!("A/V sync · Video +{video_delay} ms")
            )
        };
    }
    if compact {
        "A/V·OK".into()
    } else {
        tr!(lang, "音画同步 · 已同步", "A/V sync · Synced").into()
    }
}

fn sanitize_code(value: &str) -> String {
    value.chars().filter(char::is_ascii_digit).take(6).collect()
}

fn valid_control_code(code: &str) -> bool {
    code.len() == 6
        && !code.starts_with('0')
        && code.chars().all(|character| character.is_ascii_digit())
}

fn remote_credentials_for_code(
    code: &str,
    remote: &RemoteSnapshot,
) -> (Option<airhand_proto::signal::ResumeToken>, Option<String>) {
    let Some(code) = code.parse::<u32>().ok() else {
        return (None, None);
    };
    if Some(code) == remote.target_code {
        (remote.resume, remote.host_key.clone())
    } else {
        (None, None)
    }
}

fn known_remote_identity(remote: &RemoteSnapshot, saved: Option<&Device>) -> (String, String) {
    let known = |current: &str, saved: Option<&str>| {
        if current.trim().is_empty() {
            saved.unwrap_or_default().trim().to_owned()
        } else {
            current.trim().to_owned()
        }
    };
    (
        known(&remote.host_name, saved.map(|device| device.name.as_str())),
        known(&remote.host_os, saved.map(|device| device.os.as_str())),
    )
}

fn connection_credentials_for_code(
    code: &str,
    remote: &RemoteSnapshot,
    saved: Option<&Device>,
) -> (Option<airhand_proto::signal::ResumeToken>, Option<String>) {
    let (remote_resume, remote_host_key) = remote_credentials_for_code(code, remote);
    let target = code.parse::<u32>().ok();
    let resume_invalidated = target == remote.target_code
        && matches!(
            remote.problem.as_ref(),
            Some(Problem::Kicked | Problem::CodeChanged)
        );
    let resume = if resume_invalidated {
        None
    } else {
        remote_resume.or_else(|| saved.and_then(|device| device.resume))
    };
    let host_key = remote_host_key.or_else(|| saved.and_then(|device| device.host_key.clone()));
    (resume, host_key)
}

fn parse_control_code_input(value: &str) -> (String, Option<String>) {
    let digits: String = value.chars().filter(char::is_ascii_digit).collect();
    let code = digits.chars().take(6).collect();
    let remainder: String = digits.chars().skip(6).collect();
    let pairing = (remainder.len() == 6).then_some(remainder);
    (code, pairing)
}

fn format_code(code: u32) -> String {
    let code = format!("{code:06}");
    format!("{}   {}", &code[..3], &code[3..])
}

fn grid_session_label(
    code: &str,
    remote: &RemoteSnapshot,
    session: SessionState,
    lang: Lang,
) -> String {
    let name = if remote.host_name.is_empty() {
        code.parse::<u32>()
            .map(format_code)
            .unwrap_or_else(|_| code.to_owned())
    } else {
        remote.host_name.clone()
    };
    let state = session_state_label(remote, session, lang);
    format!("{name} · {state}")
}

fn session_state_label(remote: &RemoteSnapshot, session: SessionState, lang: Lang) -> &'static str {
    match remote.phase {
        RemotePhase::Connected => tr!(lang, "在线", "Live"),
        RemotePhase::Connecting => tr!(lang, "正在连接", "Connecting"),
        RemotePhase::AwaitingApproval => tr!(lang, "等待同意", "Awaiting approval"),
        RemotePhase::Waiting => tr!(lang, "等待上线", "Waiting for remote"),
        RemotePhase::Reconnecting => tr!(lang, "正在重连", "Reconnecting"),
        RemotePhase::Failed => tr!(lang, "连接中断", "Interrupted"),
        RemotePhase::Idle if session == SessionState::Connecting || remote.retryable => {
            tr!(lang, "等待重连", "Waiting")
        }
        RemotePhase::Idle => tr!(lang, "已断开", "Disconnected"),
    }
}

fn controller_session_title(
    code: &str,
    remote: &RemoteSnapshot,
    devices: &[Device],
    lang: Lang,
) -> String {
    if let Some(device) = devices.iter().find(|device| device.code == code) {
        return device_title(device);
    }
    if !remote.host_name.trim().is_empty() {
        return remote.host_name.clone();
    }
    if !code.is_empty() {
        return code
            .parse::<u32>()
            .map(format_code)
            .unwrap_or_else(|_| code.to_owned());
    }
    tr!(lang, "新连接", "New connection").into()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FullscreenSessionChoice {
    id: u64,
    title: String,
    detail: String,
    phase: RemotePhase,
    active: bool,
}

fn fullscreen_session_choices(app: &Application) -> Vec<FullscreenSessionChoice> {
    app.tab_order
        .iter()
        .filter_map(|id| {
            if *id == app.active_tab_id {
                return controller_workspace_visible(&app.code, app.session, &app.remote).then(
                    || FullscreenSessionChoice {
                        id: *id,
                        title: controller_session_title(
                            &app.code,
                            &app.remote,
                            &app.saved_devices,
                            app.details.lang,
                        ),
                        detail: if app.remote.phase == RemotePhase::Connected {
                            app.code
                                .parse::<u32>()
                                .map(format_code)
                                .unwrap_or_else(|_| app.code.clone())
                        } else {
                            session_state_label(&app.remote, app.session, app.details.lang).into()
                        },
                        phase: app.remote.phase,
                        active: true,
                    },
                );
            }
            let tab = app.controller_tabs.iter().find(|tab| tab.id == *id)?;
            controller_workspace_visible(&tab.code, tab.session, &tab.remote).then(|| {
                FullscreenSessionChoice {
                    id: *id,
                    title: controller_session_title(
                        &tab.code,
                        &tab.remote,
                        &app.saved_devices,
                        app.details.lang,
                    ),
                    detail: if tab.remote.phase == RemotePhase::Connected {
                        tab.code
                            .parse::<u32>()
                            .map(format_code)
                            .unwrap_or_else(|_| tab.code.clone())
                    } else {
                        session_state_label(&tab.remote, tab.session, app.details.lang).into()
                    },
                    phase: tab.remote.phase,
                    active: false,
                }
            })
        })
        .collect()
}

fn session_tab_prefix(session: SessionState, phase: RemotePhase) -> &'static str {
    match phase {
        RemotePhase::Connected => "● ",
        RemotePhase::Connecting
        | RemotePhase::AwaitingApproval
        | RemotePhase::Waiting
        | RemotePhase::Reconnecting => "◌ ",
        RemotePhase::Failed => "⚠ ",
        RemotePhase::Idle if session == SessionState::Connecting => "◌ ",
        RemotePhase::Idle => "",
    }
}

fn session_tab_target_label(title: &str, code: &str) -> String {
    if code.is_empty() {
        return title.into();
    }
    let formatted = code
        .parse::<u32>()
        .map(format_code)
        .unwrap_or_else(|_| code.to_owned());
    format!("{title} · {formatted}")
}

fn session_tab_accessibility_label(title: &str, code: &str, state: &str, draft: bool) -> String {
    let target = session_tab_target_label(title, code);
    if draft {
        target
    } else {
        format!("{target} · {state}")
    }
}

fn session_tab_close_accessibility_label(
    title: &str,
    code: &str,
    draft: bool,
    lang: Lang,
) -> String {
    if draft {
        return tr!(
            lang,
            "关闭新建连接（Ctrl+W）",
            "Close new connection (Ctrl+W)"
        )
        .into();
    }
    let target = session_tab_target_label(title, code);
    tr!(
        lang,
        format!("断开 {target}（Ctrl+W）"),
        format!("Disconnect {target} (Ctrl+W)")
    )
}

fn format_pairing(code: &str) -> String {
    if code.len() == 6 {
        format!("{} {}", &code[..3], &code[3..])
    } else {
        code.into()
    }
}

fn controller_session_active(
    code: &str,
    session: SessionState,
    remote: &RemoteSnapshot,
    retry_at: Option<std::time::Instant>,
) -> bool {
    code.len() == 6 && (session != SessionState::Idle || remote.retryable || retry_at.is_some())
}

fn controller_workspace_is_draft(
    code: &str,
    session: SessionState,
    remote: &RemoteSnapshot,
) -> bool {
    !controller_workspace_visible(code, session, remote)
}

fn controller_workspace_visible(
    code: &str,
    session: SessionState,
    remote: &RemoteSnapshot,
) -> bool {
    code.len() == 6 && (session == SessionState::Connected || !remote.host_name.trim().is_empty())
}

fn immersive_remote_visible(app: &Application) -> bool {
    app.fullscreen
        && app.mode == AppMode::Controller
        && !app.settings_open
        && !app.grid_open
        && controller_workspace_visible(&app.code, app.session, &app.remote)
}

fn immersive_toolbar_geometry(viewport_width: f32) -> (f32, f32) {
    let width = (viewport_width - 40.).clamp(0., 1_100.);
    ((viewport_width - width) / 2., width)
}

fn remote_toolbar_compact(viewport_width: f32, fullscreen: bool) -> bool {
    viewport_width < 1_280. || fullscreen
}

fn remote_panel_right(viewport_width: f32, fullscreen: bool) -> f32 {
    if fullscreen {
        ((viewport_width - 1_100.) / 2.).max(20.)
    } else {
        8.
    }
}

fn remote_chrome_visible(
    fullscreen: bool,
    phase: RemotePhase,
    panel_open: bool,
    has_notice: bool,
    pointer_y: Option<f64>,
    pointer_buttons: u32,
    _viewport_height: f32,
) -> bool {
    // Tauri reveals from a 6 px top edge and keeps the toolbar visible while
    // the pointer remains near it. This renderer has no persistent hover
    // latch, so one 80 px top region covers the edge, the inset toolbar, and
    // the same small travel margin without revealing on ordinary remote use.

    if !fullscreen || phase != RemotePhase::Connected || panel_open || has_notice {
        return true;
    }
    pointer_buttons == 0 && pointer_y.is_some_and(|y| (0.0..=TOP_REVEAL_REGION).contains(&y))
}

fn remote_pointer_locked(remote: &RemoteSnapshot) -> bool {
    remote.phase == RemotePhase::Connected && (remote.mouse_locked || !remote.cursor.visible)
}

fn problem_needs_pairing(problem: &Problem) -> bool {
    matches!(
        problem,
        Problem::HostKeyChanged
            | Problem::PairingRequired
            | Problem::PairingFailed
            | Problem::PairingUnavailable
    )
}

fn microphone_button_label(
    state: Option<MicState>,
    enabled: bool,
    local_error: bool,
    compact: bool,
    lang: Lang,
) -> Option<String> {
    let state = state?;
    if state == MicState::Unsupported || matches!(state, MicState::Unknown(_)) {
        return None;
    }
    if local_error {
        return Some(tr!(lang, "麦克风：本机异常", "Mic: Local problem").into());
    }
    Some(match state {
        MicState::Ready if compact && !enabled => tr!(lang, "麦克风", "Mic").into(),
        MicState::Ready if enabled => tr!(lang, "麦克风：开", "Mic: On").into(),
        MicState::Ready => tr!(lang, "麦克风：关", "Mic: Off").into(),
        MicState::NoDevice => tr!(lang, "麦克风：对方无设备", "Mic: No remote device").into(),
        MicState::Busy => tr!(lang, "麦克风：占用", "Mic: Busy").into(),
        MicState::Preparing => tr!(lang, "麦克风：对方正在准备", "Mic: Preparing on remote").into(),
        MicState::SteamMissing | MicState::NoDriver => tr!(
            lang,
            "麦克风：对方缺少驱动",
            "Mic: Driver missing on remote"
        )
        .into(),
        MicState::Failed | MicState::SetupFailed => {
            tr!(lang, "麦克风：对方异常", "Mic: Remote problem").into()
        }
        MicState::Unsupported | MicState::Unknown(_) => unreachable!(),
    })
}

fn connection_problem_text(problem: &Problem, lang: Lang) -> String {
    match problem {
        Problem::ServerUnreachable { detail } if detail == "server handshake timed out" => tr!(lang,
            "已建立加密连接，但中转服务器未及时响应握手请求。",
            "The encrypted connection succeeded, but the relay handshake timed out."
        ).into(),
        Problem::ServerUnreachable { detail } if detail.starts_with("timed out connecting to ") || detail == "timed out" => tr!(lang,
            "连接中转服务器超时，请检查网络是否允许访问该地址的 UDP 端口。",
            "The relay connection timed out. Check UDP access to the relay address and port."
        ).into(),
        Problem::ServerUnreachable { detail } => tr!(lang, format!("无法连接中转服务器：{detail}"), format!("Can't connect to the relay server: {detail}")),
        Problem::CertMismatch => tr!(lang,
            "中转服务器的安全证书发生变化。为防止连接被冒充，Airhand 已停止连接；请核对服务器指纹后再更新配置",
            "The relay server certificate changed. Airhand stopped connecting to prevent impersonation; verify the server fingerprint before updating the config"
        ).into(),
        Problem::Incompatible { server, client } if server > client => {
            tr!(lang, "中转服务器版本较新，请更新本机 Airhand", "The relay server is newer; update Airhand on this computer").into()
        }
        Problem::Incompatible { .. } => tr!(lang, "中转服务器版本较旧，请更新服务器", "The relay server is older; update the server").into(),
        Problem::ServerLost { detail } => tr!(lang, format!("与中转服务器的连接已断开：{detail}"), format!("Lost connection to the relay server: {detail}")),
        Problem::NotConnected => tr!(lang, "尚未连接到中转服务器，请稍候重试", "Not connected to the relay server yet; try again shortly").into(),
        Problem::InvalidCode => tr!(lang, "控制码应为 6 位数字", "The control code must be 6 digits").into(),
        Problem::CodeNotFound => tr!(lang, "找不到这个控制码，或者对方当前不在线", "Control code not found, or the remote computer is offline").into(),
        Problem::RateLimited => tr!(lang, "尝试过于频繁，请稍后再试", "Too many attempts; try again later").into(),
        Problem::HostBusy => tr!(lang, "对方当前连接数已满，请稍后再试", "The remote computer has reached its session limit").into(),
        Problem::ServerTimeout => tr!(lang, "中转服务器没有及时回应，请检查网络后重试", "The relay server did not respond in time; check the network and retry").into(),
        Problem::HostOffline => tr!(lang, "对方已离线，Airhand 会在它上线后自动连接", "The remote computer is offline; Airhand will connect when it comes online").into(),
        Problem::HostKeyChanged => tr!(lang,
            "对方的安全身份与上次不同。可能是对方重装了 Airhand，也可能有人在冒充它；请先向对方确认，再输入对方当前显示的配对码",
            "The remote computer's identity differs from the last connection. It may have reinstalled Airhand, or someone may be impersonating it. Confirm this with its user, then enter its current pairing code"
        ).into(),
        Problem::PairingRequired => tr!(lang, "第一次连接这台设备，需要输入对方 Airhand 显示的配对码", "First connection to this computer: enter the pairing code shown by Airhand there").into(),
        Problem::PairingFailed => tr!(lang, "配对码不正确，请核对对方 Airhand 当前显示的配对码", "Wrong pairing code; check the current code shown by Airhand on the remote computer").into(),
        Problem::PairingUnavailable => tr!(lang, "对方暂时停止接受配对。请让对方换一个配对码，然后再试", "The remote computer paused pairing. Ask its user for a new pairing code, then retry").into(),
        Problem::PeerIncompatible { peer, ours } if peer > ours => {
            tr!(lang, "对方 Airhand 版本较新，请更新本机 Airhand", "The remote Airhand is newer; update Airhand on this computer").into()
        }
        Problem::PeerIncompatible { .. } => tr!(lang, "对方 Airhand 版本较旧，请让对方更新", "The remote Airhand is older; ask its user to update").into(),
        Problem::TerminalUnavailable => tr!(lang, "对方未提供远程终端", "Remote terminal unavailable").into(),
        Problem::HostEnded => tr!(lang, "对方结束了远程会话", "The remote computer ended the session").into(),
        Problem::HostUnresponsive => tr!(lang, "对方电脑长时间没有响应", "The remote computer stopped responding").into(),
        Problem::Kicked => tr!(lang, "对方断开了你的连接；旧重连凭证已作废，手动重试会重新请求连接", "The remote user disconnected you; the old reconnect credential was discarded, so a manual retry will request a new connection").into(),
        Problem::CodeChanged => tr!(lang, "对方已经更换控制码，请输入新的控制码", "The remote user changed the control code; enter the new code").into(),
        Problem::SessionEnded => tr!(lang, "远程会话已经结束", "Session ended").into(),
        Problem::NoSession => tr!(lang, "远程会话已经不存在", "Session not found").into(),
        Problem::NoClipboardText => tr!(lang, "本机剪贴板里没有文本", "No text on the local clipboard").into(),
        Problem::ApplicationUnavailable => tr!(lang, "远端应用不可用", "The remote application is unavailable").into(),
        Problem::ExtensionUnavailable => tr!(lang, "远端无法提供扩展屏", "The remote host cannot provide an extended display").into(),
        Problem::Failed { detail } => tr!(lang, format!("连接出错：{detail}"), format!("Connection error: {detail}")),
    }
}

fn connect_intent(session: SessionState, remote: &RemoteSnapshot) -> ConnectIntent {
    if !remote.server_online {
        return ConnectIntent::Busy(BusyReason::Server);
    }
    match remote.phase {
        RemotePhase::AwaitingApproval => ConnectIntent::Busy(BusyReason::Approval),
        RemotePhase::Waiting => ConnectIntent::Busy(BusyReason::Remote),
        RemotePhase::Reconnecting => ConnectIntent::Busy(BusyReason::Reconnecting),
        RemotePhase::Connecting | RemotePhase::Connected => {
            ConnectIntent::Busy(BusyReason::Connecting)
        }
        RemotePhase::Failed => {
            if remote.problem.as_ref().is_some_and(problem_needs_pairing) {
                ConnectIntent::Pair
            } else {
                ConnectIntent::Retry
            }
        }
        RemotePhase::Idle if session == SessionState::Connecting => {
            ConnectIntent::Busy(BusyReason::Connecting)
        }
        RemotePhase::Idle => ConnectIntent::Start,
    }
}

fn device_title(device: &Device) -> String {
    device
        .alias
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .or_else(|| (!device.name.trim().is_empty()).then_some(device.name.as_str()))
        .map(str::to_owned)
        .unwrap_or_else(|| format_pairing(&device.code))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OpenDeviceSession {
    active: bool,
    phase: RemotePhase,
    label: String,
}

fn open_device_session(app: &Application, code: &str, lang: Lang) -> Option<OpenDeviceSession> {
    if app.code == code && !controller_workspace_is_draft(&app.code, app.session, &app.remote) {
        return Some(OpenDeviceSession {
            active: true,
            phase: app.remote.phase,
            label: if app.remote.phase == RemotePhase::Connected {
                tr!(lang, "已打开", "Open").into()
            } else {
                session_state_label(&app.remote, app.session, lang).into()
            },
        });
    }
    app.controller_tabs
        .iter()
        .find(|tab| {
            tab.code == code && !controller_workspace_is_draft(&tab.code, tab.session, &tab.remote)
        })
        .map(|tab| OpenDeviceSession {
            active: false,
            phase: tab.remote.phase,
            label: if tab.remote.phase == RemotePhase::Connected {
                tr!(lang, "已打开", "Open").into()
            } else {
                session_state_label(&tab.remote, tab.session, lang).into()
            },
        })
}

fn session_phase_color(phase: RemotePhase) -> Color {
    match phase {
        RemotePhase::Connected => Color::Success,
        RemotePhase::Failed | RemotePhase::Idle => Color::Danger,
        RemotePhase::Connecting
        | RemotePhase::AwaitingApproval
        | RemotePhase::Reconnecting
        | RemotePhase::Waiting => Color::Warning,
    }
}

fn saved_device_metadata(
    device: &Device,
    session: Option<&OpenDeviceSession>,
    now_ms: i64,
    lang: Lang,
) -> String {
    let mut parts = vec![format_pairing(&device.code)];
    if let Some(session) = session {
        parts.push(session.label.clone());
    } else {
        let relative = relative_time(device.last_used, now_ms, lang);
        if !relative.is_empty() {
            parts.push(relative);
        }
        if let Some(settings) = device.quality {
            parts.push(
                Quality::from_settings(&settings)
                    .map(|quality| quality.label(lang))
                    .unwrap_or(tr!(lang, "自定义画质", "Custom quality"))
                    .into(),
            );
        }
    }
    parts.join("  ·  ")
}

fn relative_time(last_used_ms: i64, now_ms: i64, lang: Lang) -> String {
    if last_used_ms <= 0 {
        return String::new();
    }
    let seconds = now_ms.saturating_sub(last_used_ms).max(0) / 1_000;
    if seconds < 60 {
        return tr!(lang, "现在", "now").into();
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return tr!(
            lang,
            format!("{minutes}分钟前"),
            english_ago(minutes, "minute")
        );
    }
    let hours = minutes / 60;
    if hours < 24 {
        return tr!(lang, format!("{hours}小时前"), english_ago(hours, "hour"));
    }
    let days = hours / 24;
    if days < 30 {
        if days == 1 {
            return tr!(lang, "昨天", "yesterday").into();
        }
        return tr!(lang, format!("{days}天前"), english_ago(days, "day"));
    }
    localized_date(last_used_ms, lang, &jiff::tz::TimeZone::system()).unwrap_or_default()
}

fn english_ago(value: i64, unit: &str) -> String {
    let suffix = if value == 1 { "" } else { "s" };
    format!("{value} {unit}{suffix} ago")
}

fn localized_date(last_used_ms: i64, lang: Lang, time_zone: &jiff::tz::TimeZone) -> Option<String> {
    let date = jiff::Timestamp::from_millisecond(last_used_ms)
        .ok()?
        .to_zoned(time_zone.clone());
    Some(tr!(
        lang,
        format!("{}/{}/{}", date.year(), date.month(), date.day()),
        format!("{}/{}/{}", date.month(), date.day(), date.year())
    ))
}

fn unix_time_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or_default()
}

#[component]
#[rustfmt::skip]
fn device_search_field(cx: &mut Ui, query: &mut String, lang: Lang) {
    let mut clear = false;
    row().height(34.).padding_x(8.).gap(6.).align(Align::Center).radius(9.).background(Color::Surface).border(1., Color::Border).show(cx, |cx| {
        let response = text_input(tr!(lang, "搜索我的设备", "Search My devices"), query)
            .placeholder(tr!(lang, "搜索名称或控制码", "Search by name or code"))
            .navigation(true).borderless().padding_zero().height(28.).width(0.).grow(1.).show(cx);
        if response.navigation() == Some(InputNavigation::Cancel) {
            clear = true;
        }
        if !query.is_empty() && button("×")
            .aria_label(tr!(lang, "清空设备搜索", "Clear device search"))
            .width(26.).height(26.).show(cx).clicked() {
            clear = true;
        }
    });
    if clear {
        query.clear();
    }
}

fn device_matches(device: &Device, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return true;
    }
    let digits = query
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect::<String>();
    device_title(device).to_lowercase().contains(&query)
        || device.name.to_lowercase().contains(&query)
        || (!digits.is_empty()
            && digits.chars().all(|character| character.is_ascii_digit())
            && device.code.contains(&digits))
}

fn renamed_devices(devices: &[Device], code: &str, name: &str) -> Vec<Device> {
    let mut renamed = devices.to_vec();
    let Some(device) = renamed.iter_mut().find(|device| device.code == code) else {
        return renamed;
    };
    // Keep the native frontend and Tauri on the same persisted-data boundary.
    // `airhand::devices` normalizes all user-visible text to 200 Unicode scalar
    // values before writing config.toml; applying a smaller UI-only limit here
    // made aliases silently shrink when edited in Plico.
    let name = name.trim().chars().take(200).collect::<String>();
    device.alias = (!name.is_empty() && name != device.name).then_some(name);
    renamed
}

fn restored_devices(devices: &[Device], removed: &Device) -> Vec<Device> {
    let mut restored = devices
        .iter()
        .filter(|device| device.code != removed.code)
        .cloned()
        .collect::<Vec<_>>();
    restored.push(removed.clone());
    restored.sort_by_key(|device| std::cmp::Reverse(device.last_used));
    restored
}

fn move_ordered_id(order: &mut [u64], id: u64, direction: i8) -> bool {
    let Some(index) = order.iter().position(|candidate| *candidate == id) else {
        return false;
    };
    let target = if direction < 0 {
        index.checked_sub(1)
    } else if direction > 0 && index + 1 < order.len() {
        Some(index + 1)
    } else {
        None
    };
    let Some(target) = target else {
        return false;
    };
    order.swap(index, target);
    true
}

fn shortcut_tab_index(code: &str, tab_count: usize) -> Option<usize> {
    let number = code.strip_prefix("Digit")?.parse::<usize>().ok()?;
    if !(1..=9).contains(&number) || tab_count == 0 {
        return None;
    }
    let index = if number == 9 {
        tab_count - 1
    } else {
        number - 1
    };
    (index < tab_count).then_some(index)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ControllerShortcutView {
    Grid,
    Tab(u64),
}

fn controller_shortcut_views(tab_ids: &[u64], show_grid: bool) -> Vec<ControllerShortcutView> {
    let mut views = Vec::with_capacity(tab_ids.len() + usize::from(show_grid));
    if show_grid {
        views.push(ControllerShortcutView::Grid);
    }
    views.extend(tab_ids.iter().copied().map(ControllerShortcutView::Tab));
    views
}

trait ButtonSelectionExt: Sized {
    fn primary_if(self, selected: bool) -> Self;
}

impl<'t> ButtonSelectionExt for plico_tree::widgets::Button<'t> {
    fn primary_if(self, selected: bool) -> Self {
        if selected { self.primary() } else { self }
    }
}

impl Application {
    fn on_unhandled_key(&mut self, key: &plico_renderer::KeyEvent) -> bool {
        if key.phase == plico_renderer::KeyPhase::Down
            && !key.repeat
            && key.key_without_modifiers.eq_ignore_ascii_case("escape")
            && self.close_session_panel()
        {
            return true;
        }
        if key.phase != plico_renderer::KeyPhase::Down
            || key.repeat
            || !key.modifiers.primary_shortcut()
            || self.to_host_confirm
            || self.host_command_confirm
            // A live remote surface owns the keyboard, but the device grid does
            // not. Match the Tauri console: tab shortcuts remain available while
            // the grid is visible even when the selected session is connected.
            || (self.session == SessionState::Connected && !self.grid_open)
            || self.settings_open
        {
            return false;
        }
        #[cfg(target_os = "macos")]
        if self.uninstall_confirm {
            return false;
        }
        let name = key.key_without_modifiers.to_ascii_lowercase();
        match name.as_str() {
            "," if !key.modifiers.shift() => {
                self.close_app_menu();
                self.server_panel_open = false;
                self.config_path_copy_expires_at = None;
                self.settings_open = true;
            }
            "t" if key.modifiers.shift() => self.reopen_last_tab(),
            "t" => self.new_tab(),
            // The grid is a pinned view rather than a remote-session tab. Like
            // Tauri, Ctrl+W on it is consumed without disconnecting a session.
            "w" if !key.modifiers.shift() && !self.grid_open => self.close_tab(self.active_tab_id),
            "w" if !key.modifiers.shift() => {}
            "pageup" if key.modifiers.shift() && !self.grid_open => {
                self.move_tab(self.active_tab_id, -1)
            }
            "pagedown" if key.modifiers.shift() && !self.grid_open => {
                self.move_tab(self.active_tab_id, 1)
            }
            "tab" => self.cycle_tab(key.modifiers.shift()),
            "pagedown" => self.cycle_tab(key.modifiers.shift()),
            "pageup" => self.cycle_tab(true),
            _ if !key.modifiers.shift() => {
                let views = self.ordered_shortcut_views();
                let Some(index) = shortcut_tab_index(&key.code, views.len()) else {
                    return false;
                };
                let Some(view) = views.get(index).copied() else {
                    return false;
                };
                self.select_shortcut_view(view);
            }
            _ => return false,
        }
        true
    }

    fn take_host_action(&mut self) -> Option<HostAction> {
        let action = self.pending_host_actions.pop_front();
        // An old exit notification must not undo a new fullscreen request.
        if matches!(
            action,
            Some(HostAction::Window(WindowCommand::SetFullscreen(false)))
        ) {
            self.native_fullscreen_seen = false;
        }
        action
    }
}

impl TreeView for Application {
    fn on_unhandled_key(&mut self, key: &plico_renderer::KeyEvent, _: std::time::Duration) -> bool {
        Application::on_unhandled_key(self, key)
    }
    fn take_effect(&mut self) -> Option<plico_renderer::EffectRequest> {
        let payload = match self.take_host_action()? {
            HostAction::Window(command) => EffectPayload::window(command),
            HostAction::SetClipboard(text) => EffectPayload::ClipboardWrite { text },
        };
        self.effects.push(payload);
        self.effects.pop()
    }
    fn set_wake_callback(&mut self, wake: plico_renderer::WakeCallback) {
        self.ui_wake = wake.clone();
        if let Some(activation_wake) = &self.activation_wake {
            *activation_wake.lock().unwrap() = Some(wake.clone());
        }
        if let Some(backend) = &self.controller_backend {
            backend.set_wake_callback(wake.clone());
        }
        for tab in &self.controller_tabs {
            tab.backend.set_wake_callback(wake.clone());
        }
        if let Some(host) = &self.host_backend {
            host.set_wake_callback(wake);
        }
    }

    fn poll_updates(&mut self) -> bool {
        let (mut changed, authenticated) = {
            let mut terminal = self.terminal.borrow_mut();
            (
                terminal.poll(self.details.lang),
                terminal.take_authenticated_devices(),
            )
        };
        self.remember_terminal_devices(authenticated);
        let desktop_events = self
            .desktop
            .as_ref()
            .map(|desktop| std::iter::from_fn(|| desktop.try_recv()).collect::<Vec<_>>())
            .unwrap_or_default();
        for event in desktop_events {
            changed |= self.handle_desktop_event(event);
        }
        let grid_action = self
            .surface_selector
            .as_ref()
            .and_then(RemoteSurfaceSelector::take_grid_action);
        if let Some(action) = grid_action {
            self.apply_grid_action(action);
            changed = true;
        }
        let show_forwarded_launch = self.single_instance.as_mut().is_some_and(|single| {
            single
                .drain()
                .iter()
                .any(|activation| !activation_requests_background(activation))
        });
        if show_forwarded_launch {
            self.pending_host_actions
                .push_back(HostAction::Window(WindowCommand::Show));
            changed = true;
        }
        if self
            .removed_device
            .as_ref()
            .is_some_and(|removed| std::time::Instant::now() >= removed.expires_at)
        {
            self.removed_device = None;
            changed = true;
        }
        if self
            .mouse_lock_hint
            .is_some_and(|hint| std::time::Instant::now() >= hint.expires_at)
        {
            self.mouse_lock_hint = None;
            changed = true;
        }
        if self
            .host_copy_feedback
            .is_some_and(|(_, expires_at)| std::time::Instant::now() >= expires_at)
        {
            self.host_copy_feedback = None;
            changed = true;
        }
        if self
            .config_path_copy_expires_at
            .is_some_and(|expires_at| std::time::Instant::now() >= expires_at)
        {
            self.config_path_copy_expires_at = None;
            changed = true;
        }
        if let Some(host) = &mut self.host_backend
            && host.poll()
        {
            self.host = host.snapshot();
            changed = true;
        }
        while let Ok(result) = self.startup_rx.try_recv() {
            self.startup_pending = false;
            match result {
                Ok(status) => {
                    self.host.startup = status;
                    self.startup_error = None;
                }
                Err(error) => self.startup_error = Some(error),
            }
            changed = true;
        }
        #[cfg(target_os = "macos")]
        while let Ok(failures) = self.uninstall_rx.try_recv() {
            self.uninstall_pending = false;
            self.uninstall_failures = Some(failures);
            self.uninstall_done = true;
            changed = true;
        }
        if let Some(backend) = &self.controller_backend {
            let snapshot = backend.snapshot();
            if snapshot != self.remote {
                let was_pointer_locked = remote_pointer_locked(&self.remote);
                self.remote = snapshot;
                self.quality = self.remote.quality;
                self.mic_enabled = self.remote.mic_enabled;
                self.av_sync_enabled = self.remote.av_sync_enabled;
                self.session = match self.remote.phase {
                    RemotePhase::Connected => SessionState::Connected,
                    RemotePhase::Connecting
                    | RemotePhase::AwaitingApproval
                    | RemotePhase::Reconnecting
                    | RemotePhase::Waiting => SessionState::Connecting,
                    RemotePhase::Idle | RemotePhase::Failed => SessionState::Idle,
                };
                clear_remembered_session_while_disconnected(
                    &mut self.remembered_session,
                    self.remote.phase,
                );
                if self.remote.phase == RemotePhase::Connected {
                    self.retry_at = None;
                    self.retry_count = 0;
                    self.pairing.clear();
                } else if self.remote.retryable {
                    if self.remote.retry_signal != self.retry_signal_seen {
                        self.retry_signal_seen = self.remote.retry_signal;
                        self.retry_at = Some(std::time::Instant::now());
                    } else {
                        self.schedule_retry();
                    }
                } else {
                    self.retry_at = None;
                }
                self.maybe_show_mouse_lock_hint(was_pointer_locked);
                changed = true;
            }
        }
        let mut background_devices = Vec::new();
        for tab in &mut self.controller_tabs {
            changed |= tab.poll();
            if tab.session == SessionState::Connected
                && let (Some(resume), Some(host_key)) =
                    (tab.remote.resume, tab.remote.host_key.clone())
            {
                let marker = RememberedSession {
                    code: tab.code.clone(),
                    host_key: host_key.clone(),
                    quality: tab.quality,
                    resume,
                };
                if tab.remembered_session.as_ref() != Some(&marker) {
                    tab.remembered_session = Some(marker);
                    background_devices.push((
                        tab.code.clone(),
                        tab.remote.clone(),
                        tab.quality,
                        ConnectedCredentials { resume, host_key },
                        tab.preferences(),
                    ));
                }
            }
        }
        for (code, remote, quality, credentials, preferences) in background_devices {
            self.persist_connected_device(code, remote, quality, credentials, preferences);
        }
        if self
            .retry_at
            .is_some_and(|at| std::time::Instant::now() >= at)
        {
            self.retry_connection();
            changed = true;
        }
        if self.session == SessionState::Connected {
            self.remember_connected_device();
        }
        changed
    }

    fn show(&mut self, cx: &mut Ui<'_>) {
        self.show_content(cx);
    }

    fn theme(&self) -> Theme {
        Application::theme(self)
    }
}

#[cfg(windows)]
fn tray_image() -> TrayImage {
    TrayImage {
        rgba: include_bytes!(concat!(env!("OUT_DIR"), "/icon.rgba")).to_vec(),
        width: 32,
        height: 32,
        macos_template: false,
    }
}

#[cfg(not(windows))]
fn tray_image() -> TrayImage {
    const SIZE: u32 = 32;
    let mut rgba = vec![0; (SIZE * SIZE * 4) as usize];
    let cursor = [
        (15.1, 12.8),
        (15.1, 24.5),
        (18.2, 21.9),
        (20.2, 26.4),
        (22.1, 25.6),
        (20.2, 21.1),
        (24.1, 21.1),
    ];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let edge_x = px.min(SIZE as f32 - px);
            let edge_y = py.min(SIZE as f32 - py);
            let corner_dx = (7.0 - edge_x).max(0.0);
            let corner_dy = (7.0 - edge_y).max(0.0);
            if corner_dx * corner_dx + corner_dy * corner_dy > 36.0 {
                continue;
            }
            let t = (px + py) / (SIZE as f32 * 2.0);
            let color = [
                (123.0 + (18.0 - 123.0) * t) as u8,
                (92.0 + (211.0 - 92.0) * t) as u8,
                (255.0 + (238.0 - 255.0) * t) as u8,
                255,
            ];
            let offset = ((y * SIZE + x) * 4) as usize;
            rgba[offset..offset + 4].copy_from_slice(&color);

            let dx = px - 15.1;
            let dy = py - 12.8;
            let distance = (dx * dx + dy * dy).sqrt();
            let inner_arc = dx <= 0.0 && dy <= 0.0 && (distance - 4.8).abs() < 0.9;
            let outer_arc = dx <= 0.0 && dy <= 0.0 && (distance - 8.1).abs() < 0.85;
            if inner_arc || outer_arc || point_in_polygon(px, py, &cursor) {
                rgba[offset..offset + 4].copy_from_slice(&[
                    255,
                    255,
                    255,
                    if outer_arc { 180 } else { 245 },
                ]);
            }
        }
    }
    TrayImage {
        rgba,
        width: SIZE,
        height: SIZE,
        macos_template: false,
    }
}

#[cfg(not(windows))]
fn point_in_polygon(x: f32, y: f32, polygon: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let mut previous = polygon.len() - 1;
    for current in 0..polygon.len() {
        let (xi, yi) = polygon[current];
        let (xj, yj) = polygon[previous];
        if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            inside = !inside;
        }
        previous = current;
    }
    inside
}

fn desktop_options(lang: Lang) -> DesktopOptions {
    #[allow(unused_mut)]
    let mut menu = vec![
        TrayItem::Action {
            id: "open".into(),
            label: tr!(lang, "打开 Airhand", "Open Airhand").into(),
            action: MenuAction::ShowWindow,
        },
        TrayItem::Separator,
        TrayItem::Action {
            id: "to_host".into(),
            label: tr!(lang, "允许远程访问", "Allow remote access").into(),
            action: MenuAction::Emit,
        },
        TrayItem::Action {
            id: "to_controller".into(),
            label: tr!(lang, "控制远程设备", "Control remote device").into(),
            action: MenuAction::Emit,
        },
        TrayItem::Action {
            id: "copy_code".into(),
            label: tr!(lang, "复制本机控制码", "Copy control code").into(),
            action: MenuAction::Emit,
        },
        TrayItem::Action {
            id: "copy_pairing".into(),
            label: tr!(lang, "复制配对码", "Copy pairing code").into(),
            action: MenuAction::Emit,
        },
        TrayItem::Action {
            id: "new_code".into(),
            label: tr!(
                lang,
                "更换控制码（旧码和所有配对立即失效）",
                "Change control code (old code and all pairings stop working)"
            )
            .into(),
            action: MenuAction::Emit,
        },
        TrayItem::Action {
            id: "new_pairing".into(),
            label: tr!(lang, "更换配对码", "Change pairing code").into(),
            action: MenuAction::Emit,
        },
        TrayItem::Action {
            id: "forget_paired".into(),
            label: tr!(lang, "忘记所有已配对设备", "Forget all paired devices").into(),
            action: MenuAction::Emit,
        },
        TrayItem::Action {
            id: "kick_all".into(),
            label: tr!(lang, "断开所有控制端", "Disconnect all controllers").into(),
            action: MenuAction::Emit,
        },
        TrayItem::Separator,
        TrayItem::Action {
            id: "settings".into(),
            label: tr!(lang, "设置与关于", "Settings & About").into(),
            action: MenuAction::Emit,
        },
        TrayItem::Action {
            id: "lang_zh".into(),
            label: "简体中文".into(),
            action: MenuAction::Emit,
        },
        TrayItem::Action {
            id: "lang_en".into(),
            label: "English".into(),
            action: MenuAction::Emit,
        },
        TrayItem::Separator,
        TrayItem::Action {
            id: "quit".into(),
            label: tr!(lang, "退出", "Quit").into(),
            action: MenuAction::Exit,
        },
    ];
    #[cfg(target_os = "macos")]
    {
        let quit_separator = menu.len() - 2;
        menu.insert(quit_separator, TrayItem::Separator);
        menu.insert(
            quit_separator + 1,
            TrayItem::Action {
                id: "uninstall".into(),
                label: tr!(lang, "卸载 Airhand…", "Uninstall Airhand…").into(),
                action: MenuAction::Emit,
            },
        );
    }
    DesktopOptions {
        app_id: "app.airhand.plico".into(),
        title: APP_NAME.into(),
        window: plico_desktop::initial_window_resource_key(0),
        image: tray_image(),
        menu,
        close_to_tray: true,
        notifications_enabled: false,
    }
}

struct GridPreview {
    surface: std::rc::Rc<std::cell::RefCell<SwitchingRemoteSurface>>,
    count: usize,
}

struct FullscreenSwitcherPreview {
    lang: Lang,
}

impl TreeView for FullscreenSwitcherPreview {
    fn show(&mut self, cx: &mut Ui<'_>) {
        let bar = appearance::chrome(*cx.theme());
        let sessions = vec![
            FullscreenSessionChoice {
                id: 1,
                title: tr!(self.lang, "工作室主机", "Studio workstation").into(),
                detail: "482   913".into(),
                phase: RemotePhase::Connected,
                active: true,
            },
            FullscreenSessionChoice {
                id: 2,
                title: tr!(self.lang, "客厅电脑", "Living room PC").into(),
                detail: tr!(self.lang, "正在重连", "Reconnecting").into(),
                phase: RemotePhase::Reconnecting,
                active: false,
            },
            FullscreenSessionChoice {
                id: 3,
                title: tr!(self.lang, "测试服务器", "Test server").into(),
                detail: tr!(self.lang, "连接中断", "Interrupted").into(),
                phase: RemotePhase::Failed,
                active: false,
            },
        ];
        let _ = column()
            .width_percent(100.)
            .height_percent(100.)
            .background(Color::Literal(0x000000))
            .show(cx, |cx| {
                row().height(0.).grow(1.).show(cx, |_| {});
                let _ = fullscreen_session_panel(cx, &sessions, false, self.lang);
                let _ = row()
                    .height(38.)
                    .shrink(0.)
                    .padding_x(14.)
                    .gap(10.)
                    .justify(Justify::End)
                    .align(Align::Center)
                    .background(bar)
                    .show(cx, |cx| {
                        button("▦ 1/3").height(28.).primary().show(cx);
                        button(tr!(self.lang, "退出全屏", "Exit full screen"))
                            .height(28.)
                            .primary()
                            .show(cx);
                    });
            });
    }

    fn theme(&self) -> Theme {
        Application::default().theme()
    }
}

impl TreeView for GridPreview {
    fn show(&mut self, cx: &mut Ui<'_>) {
        let bar = appearance::chrome(*cx.theme());
        let sessions = (0..self.count.max(1))
            .map(|index| {
                (
                    index as u64 + 1,
                    format!(
                        "{} · Live",
                        ["Studio", "Laptop", "Server", "Lab"][index % 4]
                    ),
                )
            })
            .collect::<Vec<_>>();
        let _ = column()
            .width_percent(100.)
            .height_percent(100.)
            .background(Color::Surface)
            .show(cx, |cx| {
                let _ = row()
                    .height(50.)
                    .shrink(0.)
                    .padding_x(16.)
                    .align(Align::Center)
                    .gap(10.)
                    .background(bar)
                    .border(1., Color::Border)
                    .show(cx, |cx| {
                        svg(&LOGO).size(28., 28.).show(cx);
                        text(APP_NAME).font_size(17.).weight(700).show(cx);
                        text("／").font_size(13.).color(Color::Muted).show(cx);
                        text("设备总览").font_size(13.).weight(600).show(cx);
                    });
                let _ = row()
                    .height(42.)
                    .shrink(0.)
                    .padding_x(18.)
                    .align(Align::Center)
                    .gap(10.)
                    .background(bar)
                    .show(cx, |cx| {
                        text(format!("{} 台设备", self.count))
                            .font_size(12.)
                            .weight(680)
                            .show(cx);
                        text("点击画面进入控制")
                            .font_size(10.)
                            .color(Color::Muted)
                            .show(cx);
                    });
                let _ = column()
                    .key("video")
                    .width_percent(100.)
                    .height(0.)
                    .grow(1.)
                    .padding(10.)
                    .background(Color::Panel)
                    .clip(true)
                    .position(Position::Relative)
                    .show(cx, |cx| {
                        hosted(&self.surface).width_full().height_full().show(cx);
                        let _ = grid_action_overlay(cx, &sessions, Lang::Zh);
                    });
            });
    }

    fn theme(&self) -> Theme {
        Application::default().theme()
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let exe = std::env::current_exe()?;
        let dir = exe.parent().ok_or("missing executable directory")?;
        #[cfg(target_os = "macos")]
        let dir = dir.join("../Frameworks");
        let plugins = dir.join("gstreamer-1.0");
        if plugins.is_dir() {
            // Before the platform CLI, Tokio or any other app thread starts.
            unsafe {
                std::env::set_var("GST_PLUGIN_SYSTEM_PATH_1_0", plugins);
                std::env::set_var("GST_PLUGIN_PATH_1_0", "");
                std::env::set_var("GST_REGISTRY_FORK", "no");
            }
        }
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--check-video")
    {
        return Ok(video_decoder::check_plugins()?);
    }
    if let Some(code) = airhand_lib::native_frontend::platform_cli() {
        std::process::exit(code);
    }
    if let Some(path) = std::env::args().nth(1).filter(|arg| arg.ends_with(".png")) {
        if path.contains("fullscreen-switcher-preview") {
            let lang = if path.contains("english") {
                Lang::En
            } else {
                Lang::Zh
            };
            let scenario: plico_desktop::PreviewScenario<()> = plico_desktop::PreviewScenario {
                viewport: plico_desktop::PreviewViewport {
                    width: if path.contains("wide") {
                        1_280
                    } else if path.contains("compact") {
                        720
                    } else {
                        980
                    },
                    height: 720,
                    scale: 1.,
                },
                ..Default::default()
            };
            scenario
                .render_source(|(), _clock| TreeSource::new(FullscreenSwitcherPreview { lang }))?
                .write_png(path)?;
            return Ok(());
        }
        if path.contains("enhance-surface") {
            let level = if path.contains("off") {
                EnhanceLevel::Off
            } else {
                EnhanceLevel::High
            };
            let scenario: plico_desktop::PreviewScenario<()> = plico_desktop::PreviewScenario {
                viewport: plico_desktop::PreviewViewport {
                    width: 720,
                    height: 540,
                    scale: 1.,
                },
                ..Default::default()
            };
            scenario
                .render_source(|(), _clock| {
                    TreeSource::new(GridPreview {
                        count: 1,
                        surface: std::rc::Rc::new(std::cell::RefCell::new(
                            remote::SwitchingRemoteSurface::preview_enhanced(level),
                        )),
                    })
                })?
                .write_png(path)?;
            return Ok(());
        }
        if path.contains("grid-preview") {
            let count = if path.contains("ten") { 10 } else { 4 };
            let scenario: plico_desktop::PreviewScenario<()> = plico_desktop::PreviewScenario {
                viewport: plico_desktop::PreviewViewport {
                    width: if path.contains("compact") { 720 } else { 980 },
                    height: 720,
                    scale: 1.,
                },
                ..Default::default()
            };
            scenario
                .render_source(|(), _clock| {
                    TreeSource::new(GridPreview {
                        count,
                        surface: std::rc::Rc::new(std::cell::RefCell::new(
                            remote::SwitchingRemoteSurface::preview_grid(count),
                        )),
                    })
                })?
                .write_png(path)?;
            return Ok(());
        }
        let mut state = Application {
            details: AppDetails {
                version: env!("CARGO_PKG_VERSION").into(),
                server: "39.105.40.56:4433".into(),
                pinned: true,
                hostname: if path.contains("long-content") {
                    "WORKSTATION-WITH-A-VERY-LONG-UNBROKEN-DEVICE-NAME-1234567890".into()
                } else {
                    "thinkstation".into()
                },
                config_path: Some(if path.contains("long-content") {
                    "/home/user/.config/airhand/a-very-long-unbroken-directory-name-1234567890/config.toml".into()
                } else {
                    "/home/user/.config/airhand/config.toml".into()
                }),
                lang: if path.contains("english") {
                    Lang::En
                } else {
                    Lang::Zh
                },
            },
            settings_open: path.contains("settings"),
            appearance: if path.contains("-light") {
                Appearance::Light
            } else {
                Appearance::Dark
            },
            app_menu_open: path.contains("app-menu"),
            ..Application::default()
        };
        if path.contains("connected") {
            state.mode = AppMode::Controller;
            state.session = SessionState::Connected;
            state.code = "482913".into();
            state.fullscreen = path.contains("fullscreen");
            state.shortcuts_open = path.contains("shortcuts");
            state.quality_open = path.contains("quality");
            state.clipboard_open = path.contains("clipboard-menu");
            state.audio_open = path.contains("audio-menu");
            state.mic_open = path.contains("mic-menu");
            state.connection_open = path.contains("connection-info");
            if path.contains("enhance") {
                state.enhance = EnhanceLevel::Medium;
            }
            state.remote = RemoteSnapshot {
                server_online: true,
                phase: RemotePhase::Connected,
                host_name: "工作室主机".into(),
                host_os: "Linux".into(),
                safety: "981-561".into(),
                status: "远程桌面实时画面".into(),
                codec: "H.264 · OpenH264".into(),
                encoder_hardware: Some(false),
                width: 1920,
                height: 1080,
                fps: 60.,
                kbps: 8_120.,
                rtt_ms: Some(18.),
                direct: true,
                audio_target_ms: 128,
                displays: if path.contains("displays") {
                    vec![
                        DisplayInfo {
                            index: 0,
                            name: "Studio 4K".into(),
                            x: 0,
                            y: 0,
                            width: 3840,
                            height: 2160,
                            primary: true,
                        },
                        DisplayInfo {
                            index: 1,
                            name: "Portrait".into(),
                            x: 3840,
                            y: 0,
                            width: 1440,
                            height: 2560,
                            primary: false,
                        },
                        DisplayInfo {
                            index: 2,
                            name: "Projector".into(),
                            x: -1920,
                            y: 0,
                            width: 1920,
                            height: 1080,
                            primary: false,
                        },
                        DisplayInfo {
                            index: 3,
                            name: "Tablet display".into(),
                            x: 0,
                            y: 2160,
                            width: 2560,
                            height: 1600,
                            primary: false,
                        },
                    ]
                } else {
                    vec![DisplayInfo {
                        index: 0,
                        name: "Studio 4K".into(),
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                        primary: true,
                    }]
                },
                mic_state: Some(MicState::Ready),
                platform: Some(if path.contains("android") {
                    Platform::Android
                } else {
                    Platform::Linux
                }),
                actions: if path.contains("android") {
                    SystemAction::KNOWN.to_vec()
                } else {
                    Vec::new()
                },
                notice: path
                    .contains("notice")
                    .then_some(RemoteNoticeState::Wayland),
                mouse_locked: path.contains("mouse-locked") || path.contains("mouse-lock-hint"),
                ..Default::default()
            };
            if path.contains("mouse-lock-hint") {
                state.mouse_lock_hinted_tabs.insert(state.active_tab_id);
                state.mouse_lock_hint = Some(MouseLockHint {
                    tab_id: state.active_tab_id,
                    expires_at: std::time::Instant::now() + std::time::Duration::from_secs(60),
                });
            }
            state.displays_open = path.contains("displays-open");
            if path.contains("sync") {
                state.av_sync_enabled = true;
                state.remote.av_sync_enabled = true;
                state.remote.av_skew_ms = Some(-72.);
                state.remote.av_video_delay_ms = 72.;
                if path.contains("sync-audio") {
                    state.remote.av_skew_ms = Some(45.);
                    state.remote.av_video_delay_ms = 0.;
                    state.remote.av_extra_audio_ms = 45;
                }
            }
            if path.contains("approving") {
                state.session = SessionState::Connecting;
                state.remote.phase = RemotePhase::AwaitingApproval;
                state.remote.status = "等待远端用户同意".into();
            } else if path.contains("reconnecting") {
                state.session = SessionState::Connecting;
                state.remote.phase = RemotePhase::Reconnecting;
                state.remote.problem = Some(Problem::ServerLost {
                    detail: "relay connection interrupted".into(),
                });
                state.remote.retryable = true;
                state.remote.status = "连接暂时中断，准备自动恢复".into();
            } else if path.contains("session-failed") {
                state.session = SessionState::Idle;
                state.remote.phase = RemotePhase::Failed;
                state.retry_count = if path.contains("retried") { 4 } else { 0 };
                state.remote.problem = Some(if path.contains("pairing") {
                    Problem::PairingRequired
                } else if path.contains("retried") {
                    Problem::HostUnresponsive
                } else {
                    Problem::HostEnded
                });
                state.remote.status = "远程会话已结束".into();
            }
            if path.contains("confirm-host") {
                state.to_host_session_count = 2;
                state.to_host_confirm = true;
            }
        } else if path.contains("controller") {
            state.mode = AppMode::Controller;
            state.remote.server_online = true;
            let count = if path.contains("devices") { 8 } else { 1 };
            let preview_now = unix_time_ms();
            state.saved_devices = (0..count)
                .map(|index| Device {
                    server: state.details.server.clone(),
                    code: (482_913 + index * 10_001).to_string(),
                    alias: (index == 0).then(|| "设计工作站 · 超长名称也不会挤坏操作按钮".into()),
                    name: format!("thinkstation-{index}"),
                    os: if index % 2 == 0 {
                        "Linux".into()
                    } else {
                        "Windows".into()
                    },
                    resume: Some([7; 16]),
                    host_key: Some("ab".repeat(32)),
                    last_used: preview_now - (index as i64 + 1) * 7 * 60 * 1_000,
                    quality: Some(
                        [
                            Quality::Balanced,
                            Quality::Smooth,
                            Quality::Hd,
                            Quality::Saver,
                            Quality::Native,
                        ][index % 5]
                            .settings(),
                    ),
                    mouse: None,
                    swap_ctrl_command: false,
                    auto_privacy: false,
                    auto_host_mute: false,
                    view_style: None,
                    virtual_display: None,
                    clipboard_sync: true,
                    audio_enabled: true,
                    mic_enabled: false,
                    av_sync_enabled: false,
                    view_original: false,
                })
                .collect();
            if path.contains("filled") {
                state.code = "482913".into();
            }
            if path.contains("editing") {
                let code = state.saved_devices[0].code.clone();
                state.begin_device_rename(&code);
            }
            if path.contains("server-error") {
                state.remote.server_online = false;
                state.remote.server_problem = Some(Problem::CertMismatch);
            } else if path.contains("pairing") {
                state.code = state.saved_devices[0].code.clone();
                state.remote.phase = RemotePhase::Failed;
                state.remote.problem = Some(Problem::HostKeyChanged);
                state.remote.status = "连接已结束".into();
            } else if path.contains("offline") {
                state.code = state.saved_devices[0].code.clone();
                state.session = SessionState::Connecting;
                state.remote.phase = RemotePhase::Waiting;
                state.remote.problem = Some(Problem::HostOffline);
                state.remote.status = "等待远端上线".into();
            } else if path.contains("rate-limited") {
                state.code = state.saved_devices[0].code.clone();
                state.remote.phase = RemotePhase::Failed;
                state.remote.problem = Some(Problem::RateLimited);
                state.remote.status = "连接已结束".into();
            }
        }
        if !path.contains("controller") && !path.contains("connected") || path.contains("home") {
            state.host = HostSnapshot {
                online: true,
                server: HostServerState::Connected,
                code: Some(582104),
                pairing: Some("469971".into()),
                pairing_locked: path.contains("pairing-locked"),
                paired: 2,
                ..Default::default()
            };
            if path.contains("copy-feedback") {
                state.host_copy_feedback = Some((
                    HostCopyKind::PairingCode,
                    std::time::Instant::now() + std::time::Duration::from_secs(60),
                ));
            }
            if path.contains("confirm-new-code") {
                state.open_host_command_confirmation(HostDestructiveAction::NewControlCode);
            } else if path.contains("confirm-forget") {
                state.open_host_command_confirmation(HostDestructiveAction::ForgetPaired);
            }
        }
        if path.contains("wayland-permission") {
            state.host.permissions = airhand_lib::native_frontend::HostPermissionStatus::Wayland {
                denied: path.contains("denied"),
            };
        } else if path.contains("mac-permission") {
            state.host.permissions = airhand_lib::native_frontend::HostPermissionStatus::Mac {
                screen: false,
                input: true,
            };
        }
        if path.contains("startup") {
            state.host.startup = if path.contains("approval") {
                airhand_lib::native_frontend::StartupStatus::NeedsApproval
            } else if path.contains("unavailable") {
                airhand_lib::native_frontend::StartupStatus::Unavailable
            } else if path.contains("on") {
                airhand_lib::native_frontend::StartupStatus::On
            } else {
                airhand_lib::native_frontend::StartupStatus::Off
            };
        }
        if path.contains("server-panel") {
            state.server_panel_open = true;
        }
        let scenario: plico_desktop::PreviewScenario<Application> =
            plico_desktop::PreviewScenario {
                viewport: plico_desktop::PreviewViewport {
                    width: if path.contains("wide") {
                        1_280
                    } else if path.contains("compact") {
                        720
                    } else {
                        980
                    },
                    height: if path.contains("tall") {
                        1_080
                    } else if path.contains("short") {
                        560
                    } else {
                        720
                    },
                    scale: 1.,
                },
                state,
                // Modal previews start at opacity zero. Advance the virtual clock so
                // confirmation screenshots capture the settled dialog, not its first
                // animation frame.
                time_ms: if path.contains("confirm-host")
                    || path.contains("confirm-new-code")
                    || path.contains("confirm-forget")
                {
                    180
                } else {
                    0
                },
                ..Default::default()
            };
        scenario.render_tree(|app| app)?.write_png(path)?;
        return Ok(());
    }

    #[cfg(all(target_os = "linux", feature = "gpu-video"))]
    if std::env::var_os("WGPU_BACKEND").is_none() {
        // This runs before the interactive renderer or any of its worker threads.
        // The libmpv external-texture bridge shares the renderer's EGL context.
        // Deterministic offscreen previews above keep Plico's primary backend.
        unsafe { std::env::set_var("WGPU_BACKEND", "gl") };
    }

    let activation_wake: ActivationWake = std::sync::Arc::new(std::sync::Mutex::new(None));
    let activation_callback = {
        let activation_wake = activation_wake.clone();
        std::sync::Arc::new(move || {
            if let Some(wake) = activation_wake.lock().ok().and_then(|slot| slot.clone()) {
                wake();
            }
        }) as plico_renderer::WakeCallback
    };
    let activation = AppActivation::current();
    let single_instance =
        match SingleInstance::acquire("app.airhand.plico", &activation, activation_callback)? {
            SingleInstanceOutcome::Primary(instance) => instance,
            SingleInstanceOutcome::Secondary => return Ok(()),
        };
    let details: AppDetails = airhand_lib::native_frontend::app_info().into();
    let (desktop, desktop_extension) = integration(desktop_options(details.lang))?;
    let link = airhand_lib::native_frontend::link_config();
    let host = HostBackend::new(link.clone());
    let controller_hub = ControllerHub::new(link.clone(), host.controller_identity())?;
    let cursor_extension =
        native_cursor::NativeCursorExtension::new(controller_hub.cursor_visibility());
    let controller = controller_hub.open_session()?;
    let (surface, surface_selector) = SwitchingRemoteSurface::new(controller.surface());
    let mut application = Application::native(
        ControllerFrontend {
            hub: controller_hub,
            backend: controller,
            surface_selector,
        },
        host,
        details,
        desktop,
        single_instance,
        activation_wake,
    );
    apply_initial_activation(&mut application, &activation);
    let window = plico_desktop::WindowOptions::new()
        .title(APP_NAME)
        .initial_inner_size(980, 720)
        .min_inner_size(720, 560);
    #[cfg(windows)]
    let window = window.icon(plico_desktop::WindowIcon::Rgba {
        size: 32,
        pixels: tray_image().rgba,
    });
    plico_desktop::run_windows(
        vec![(
            Box::new(CloseAwareSurfaceSource::new(application, surface)),
            window,
        )],
        plico_desktop::EventLoopOptions {
            extensions: vec![Box::new(desktop_extension), Box::new(cursor_extension)],
            ..Default::default()
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    trait TestFrame: plico_renderer::FrameSource {
        fn build_frame(&mut self, text: &mut plico_renderer::TextContext, width: u32, height: u32) {
            self.set_semantics_enabled(true);
            self.render_frame(&mut plico_renderer::Scene::new(), text, (width, height), 1.)
                .unwrap();
        }
    }
    impl<T: plico_renderer::FrameSource> TestFrame for T {}

    fn saved_device(code: &str, name: &str, last_used: i64) -> Device {
        Device {
            server: String::new(),
            code: code.into(),
            alias: None,
            name: name.into(),
            os: "Linux".into(),
            resume: Some([7; 16]),
            host_key: Some("ab".repeat(32)),
            last_used,
            quality: Some(Quality::Balanced.settings()),
            mouse: None,
            swap_ctrl_command: false,
            auto_privacy: false,
            auto_host_mute: false,
            view_style: None,
            virtual_display: None,
            clipboard_sync: true,
            audio_enabled: true,
            mic_enabled: false,
            av_sync_enabled: false,
            view_original: false,
        }
    }

    #[test]
    fn connected_device_uses_its_own_session_preferences() {
        let mut existing = saved_device("482913", "studio", 1);
        existing.alias = Some("workstation".into());
        existing.os = "Linux".into();
        existing.auto_privacy = true;
        existing.auto_host_mute = true;
        existing.virtual_display = Some(Default::default());
        let quality = QualitySettings {
            fps: 60,
            ..Quality::Balanced.settings()
        };
        let preferences = SessionPreferences {
            clipboard_sync: false,
            audio_enabled: false,
            mic_enabled: true,
            av_sync_enabled: true,
            view_mode: ViewMode::Original,
        };
        let remembered = connected_device(
            Some(&existing),
            "482913".into(),
            &RemoteSnapshot {
                host_name: "   ".into(),
                host_os: String::new(),
                ..Default::default()
            },
            quality,
            ConnectedCredentials {
                resume: [9; 16],
                host_key: "cd".repeat(32),
            },
            preferences,
            42,
        );

        assert_eq!(remembered.alias.as_deref(), Some("workstation"));
        assert_eq!(remembered.name, "studio");
        assert_eq!(remembered.os, "Linux");
        assert!(remembered.auto_privacy);
        assert!(remembered.auto_host_mute);
        assert_eq!(remembered.virtual_display, existing.virtual_display);
        assert_eq!(remembered.quality, Some(quality));
        assert!(!remembered.clipboard_sync);
        assert!(!remembered.audio_enabled);
        assert!(remembered.mic_enabled);
        assert!(remembered.av_sync_enabled);
        assert!(remembered.view_original);
        assert_eq!(remembered.last_used, 42);
    }

    #[test]
    fn every_successful_reconnect_can_refresh_the_saved_resume_token() {
        let quality = Quality::Balanced.settings();
        let mut remembered = Some(RememberedSession {
            code: "482913".into(),
            host_key: "ab".repeat(32),
            quality,
            resume: [7; 16],
        });

        clear_remembered_session_while_disconnected(&mut remembered, RemotePhase::Reconnecting);
        assert!(remembered.is_none());

        let old = RememberedSession {
            code: "482913".into(),
            host_key: "ab".repeat(32),
            quality,
            resume: [7; 16],
        };
        let refreshed = RememberedSession {
            resume: [8; 16],
            ..old.clone()
        };
        assert_ne!(old, refreshed);
    }

    #[test]
    fn reopening_a_tab_keeps_its_quality_and_consumes_old_retry_signals() {
        let quality = QualitySettings {
            fps: 90,
            bitrate_kbps: 12_000,
            ..Quality::Balanced.settings()
        };
        let mut app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            quality,
            retry_signal_seen: 1,
            remote: RemoteSnapshot {
                retry_signal: 9,
                ..Default::default()
            },
            ..Application::default()
        };
        app.start_connection_with_current_preferences();

        assert_eq!(app.quality, quality);
        assert_eq!(app.retry_signal_seen, 9);
    }

    #[test]
    fn formats_control_codes() {
        assert_eq!(sanitize_code(" 12a 34-5678 "), "123456");
        assert!(valid_control_code("482913"));
        assert!(!valid_control_code("082913"));
        assert!(!valid_control_code("48291"));
        assert!(!valid_control_code("48291x"));
        assert_eq!(
            parse_control_code_input("482 913 706-547"),
            ("482913".into(), Some("706547".into()))
        );
        assert_eq!(parse_control_code_input("482 913"), ("482913".into(), None));
        assert_eq!(
            parse_control_code_input("48291370654"),
            ("482913".into(), None)
        );
        assert_eq!(
            parse_control_code_input("4829137065478"),
            ("482913".into(), None)
        );
        assert_eq!(format_code(582104), "582   104");
        assert_eq!(format_pairing("469971"), "469 971");
        assert_eq!(format_bitrate(8_120.), "8.1 Mbps");
        assert_eq!(format_bitrate(640.), "640 kbps");
        assert_eq!(format_bitrate(0.), "— kbps");
    }

    #[test]
    fn editing_a_failed_target_clears_only_the_old_connection_identity() {
        let quality = QualitySettings {
            fps: 60,
            ..preferred_quality_settings()
        };
        let mut app = Application {
            mode: AppMode::Controller,
            code: "731205".into(),
            pairing: "706547".into(),
            quality,
            remote: RemoteSnapshot {
                server_online: true,
                server_problem: Some(Problem::ServerLost {
                    detail: "previous relay warning".into(),
                }),
                phase: RemotePhase::Failed,
                problem: Some(Problem::PairingRequired),
                resume: Some([7; 16]),
                host_key: Some("ab".repeat(32)),
                target_code: Some(482_913),
                retryable: true,
                quality,
                ..Default::default()
            },
            retry_at: Some(std::time::Instant::now()),
            retry_count: 4,
            retry_signal_seen: 9,
            ..Application::default()
        };

        app.clear_stale_connection_target("482913");

        assert_eq!(app.code, "731205");
        assert_eq!(app.pairing, "706547");
        assert_eq!(app.quality, quality);
        assert!(app.remote.server_online);
        assert!(app.remote.server_problem.is_some());
        assert_eq!(app.remote.phase, RemotePhase::Idle);
        assert_eq!(app.remote.problem, None);
        assert_eq!(app.remote.resume, None);
        assert_eq!(app.remote.host_key, None);
        assert_eq!(app.remote.target_code, None);
        assert_eq!(app.retry_at, None);
        assert_eq!(app.retry_count, 0);
        assert_eq!(app.retry_signal_seen, 0);
    }

    #[test]
    fn selecting_another_saved_device_cannot_reuse_the_failed_targets_identity() {
        let target = saved_device("731205", "Laptop", 20);
        let target_quality = target.quality.expect("fixture quality");
        let mut app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            pairing: "706547".into(),
            remote: RemoteSnapshot {
                server_online: true,
                phase: RemotePhase::Failed,
                problem: Some(Problem::HostKeyChanged),
                resume: Some([9; 16]),
                host_key: Some("cd".repeat(32)),
                target_code: Some(482_913),
                ..Default::default()
            },
            saved_devices: vec![target],
            ..Application::default()
        };

        app.connect_saved("731205".into());

        assert_eq!(app.code, "731205");
        assert!(app.pairing.is_empty());
        assert_eq!(app.remote.problem, None);
        assert_eq!(app.remote.resume, None);
        assert_eq!(app.remote.host_key, None);
        assert_eq!(app.remote.target_code, None);
        assert_eq!(app.quality, target_quality);
    }

    #[test]
    fn remote_credentials_are_scoped_to_their_control_code() {
        let remote = RemoteSnapshot {
            target_code: Some(482_913),
            resume: Some([7; 16]),
            host_key: Some("ab".repeat(32)),
            ..Default::default()
        };
        assert_eq!(
            remote_credentials_for_code("482913", &remote),
            (Some([7; 16]), Some("ab".repeat(32)))
        );
        assert_eq!(remote_credentials_for_code("731205", &remote), (None, None));
        assert_eq!(remote_credentials_for_code("", &remote), (None, None));
    }

    #[test]
    fn saved_identity_fills_only_missing_remote_metadata() {
        let saved = saved_device("482913", "Saved Studio", 20);
        assert_eq!(
            known_remote_identity(&RemoteSnapshot::default(), Some(&saved)),
            ("Saved Studio".into(), "Linux".into())
        );
        assert_eq!(
            known_remote_identity(
                &RemoteSnapshot {
                    host_name: "Live Studio".into(),
                    host_os: "Windows".into(),
                    ..Default::default()
                },
                Some(&saved),
            ),
            ("Live Studio".into(), "Windows".into())
        );
    }

    #[test]
    fn invalidated_resume_is_not_reintroduced_from_saved_devices() {
        let saved = saved_device("482913", "Studio", 20);
        let invalidated = RemoteSnapshot {
            target_code: Some(482_913),
            resume: Some([9; 16]),
            host_key: Some("cd".repeat(32)),
            problem: Some(Problem::Kicked),
            ..Default::default()
        };
        assert_eq!(
            connection_credentials_for_code("482913", &invalidated, Some(&saved)),
            (None, Some("cd".repeat(32)))
        );

        let transient = RemoteSnapshot {
            target_code: Some(482_913),
            problem: Some(Problem::HostUnresponsive),
            ..Default::default()
        };
        assert_eq!(
            connection_credentials_for_code("482913", &transient, Some(&saved)),
            (Some([7; 16]), Some("ab".repeat(32)))
        );
    }

    #[test]
    fn mouse_lock_hint_appears_once_and_expires_without_changing_focus() {
        let mut app = Application {
            mode: AppMode::Controller,
            session: SessionState::Connected,
            remote: RemoteSnapshot {
                phase: RemotePhase::Connected,
                mouse_locked: true,
                ..Default::default()
            },
            ..Application::default()
        };
        assert!(remote_pointer_locked(&app.remote));
        app.maybe_show_mouse_lock_hint(false);
        assert!(app.mouse_lock_hint_visible());
        assert!(app.mouse_lock_hinted_tabs.contains(&app.active_tab_id));

        app.mouse_lock_hint.as_mut().unwrap().expires_at = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_millis(1))
            .unwrap();
        assert!(app.poll_updates());
        assert!(!app.mouse_lock_hint_visible());

        app.maybe_show_mouse_lock_hint(false);
        assert!(!app.mouse_lock_hint_visible());

        app.remote.mouse_locked = false;
        app.remote.cursor.visible = false;
        assert!(remote_pointer_locked(&app.remote));
        app.remote.phase = RemotePhase::Failed;
        assert!(!remote_pointer_locked(&app.remote));
    }

    #[test]
    fn av_sync_control_reports_waiting_and_the_active_compensation() {
        let mut remote = RemoteSnapshot::default();
        assert_eq!(
            av_sync_button_label(true, false, &remote, true, Lang::Zh),
            "A/V"
        );
        assert_eq!(
            av_sync_button_label(true, true, &remote, false, Lang::En),
            "A/V sync · Waiting"
        );

        remote.av_skew_ms = Some(-72.);
        remote.av_video_delay_ms = 72.4;
        assert_eq!(
            av_sync_button_label(true, true, &remote, true, Lang::Zh),
            "A/V·V+72"
        );
        assert_eq!(
            av_sync_button_label(true, true, &remote, false, Lang::En),
            "A/V sync · Video +72 ms"
        );

        remote.av_extra_audio_ms = 45;
        assert_eq!(
            av_sync_button_label(true, true, &remote, true, Lang::En),
            "A/V·A+45"
        );
        assert_eq!(
            av_sync_button_label(true, true, &remote, false, Lang::Zh),
            "音画同步 · 音频 +45 ms"
        );
    }

    #[test]
    fn fullscreen_is_immersive_but_keeps_a_recoverable_control_edge() {
        use plico_renderer::{SemanticRole, TextContext};

        let mut device = saved_device("482913", "studio", 1);
        device.alias = Some("剪辑主机".into());
        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connected,
            remote: RemoteSnapshot {
                phase: RemotePhase::Connected,
                host_name: "studio".into(),
                ..Default::default()
            },
            saved_devices: vec![device],
            fullscreen: true,
            ..Application::default()
        };
        assert!(immersive_remote_visible(&app));
        let choices = fullscreen_session_choices(&app);
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].title, "剪辑主机");
        assert_eq!(choices[0].detail, "482   913");
        assert!(choices[0].active);
        assert_eq!(immersive_toolbar_geometry(720.), (20., 680.));
        assert_eq!(remote_panel_right(720., true), 20.);
        assert_eq!(immersive_toolbar_geometry(1_280.), (90., 1_100.));
        assert_eq!(remote_panel_right(1_280., true), 90.);
        assert_eq!(remote_panel_right(1_280., false), 8.);
        assert!(remote_toolbar_compact(1_280., true));
        assert!(!remote_toolbar_compact(1_280., false));
        assert_eq!(
            session_state_label(
                &RemoteSnapshot {
                    phase: RemotePhase::Reconnecting,
                    ..Default::default()
                },
                SessionState::Connecting,
                Lang::En,
            ),
            "Reconnecting"
        );
        assert!(!remote_chrome_visible(
            true,
            RemotePhase::Connected,
            false,
            false,
            Some(400.),
            0,
            720.,
        ));
        assert!(remote_chrome_visible(
            true,
            RemotePhase::Connected,
            false,
            false,
            Some(10.),
            0,
            720.,
        ));
        assert!(!remote_chrome_visible(
            true,
            RemotePhase::Connected,
            false,
            false,
            Some(700.),
            0,
            720.,
        ));
        assert!(!remote_chrome_visible(
            true,
            RemotePhase::Connected,
            false,
            false,
            Some(4.),
            1,
            720.,
        ));
        assert!(remote_chrome_visible(
            true,
            RemotePhase::Connected,
            true,
            false,
            None,
            0,
            720.,
        ));
        assert!(remote_chrome_visible(
            true,
            RemotePhase::Failed,
            false,
            false,
            None,
            0,
            720.,
        ));

        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 980, 720);
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Button, "设置", None)
                .is_none()
        );
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Button, "退出全屏", None)
                .is_none()
        );
        source.update(|app| app.quality_open = true);
        source.build_frame(&mut text, 980, 720);
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Button, "退出全屏", None)
                .is_some()
        );

        source.update(|app| app.settings_open = true);
        assert!(!immersive_remote_visible(source.view()));
    }

    #[test]
    fn remote_notice_can_be_dismissed_without_ending_the_session() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connected,
            remote: RemoteSnapshot {
                phase: RemotePhase::Connected,
                host_name: "studio".into(),
                notice: Some(RemoteNoticeState::Wayland),
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 720, 720);
        let dismiss = source
            .semantics()
            .node_by_role(SemanticRole::Button, "关闭远端提示", None)
            .expect("remote notice has an accessible dismiss action")
            .id;

        assert!(source.handle_semantic_action(SemanticAction::Click { target: dismiss }));
        source.build_frame(&mut text, 720, 720);

        assert!(source.view().remote.notice.is_none());
        assert_eq!(source.view().session, SessionState::Connected);
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Button, "关闭远端提示", None)
                .is_none()
        );
    }

    #[test]
    fn closed_session_history_deduplicates_and_is_bounded() {
        let closed = |code: String| ClosedTab {
            code,
            quality: QualitySettings::default(),
            resume: None,
            host_key: None,
            clipboard_sync: true,
            audio_enabled: true,
            mic_enabled: false,
            av_sync_enabled: false,
            view_mode: ViewMode::Fit,
        };
        let mut app = Application::default();
        app.remember_closed(closed("bad".into()));
        assert!(app.closed_tabs.is_empty());
        for value in 100_000..100_010 {
            app.remember_closed(closed(value.to_string()));
        }
        assert_eq!(app.closed_tabs.len(), 8);
        assert_eq!(app.closed_tabs[0].code, "100009");
        app.remember_closed(closed("100005".into()));
        assert_eq!(app.closed_tabs[0].code, "100005");
        assert_eq!(
            app.closed_tabs
                .iter()
                .filter(|tab| tab.code == "100005")
                .count(),
            1
        );
    }

    #[test]
    fn closing_a_connection_draft_never_adds_recent_session_history() {
        let closed = || ClosedTab {
            code: "482913".into(),
            quality: Quality::Balanced.settings(),
            resume: None,
            host_key: None,
            clipboard_sync: true,
            audio_enabled: true,
            mic_enabled: false,
            av_sync_enabled: false,
            view_mode: ViewMode::Fit,
        };
        let mut app = Application::default();

        app.remember_closed_workspace(true, closed());
        assert!(app.closed_tabs.is_empty());

        app.remember_closed_workspace(false, closed());
        assert_eq!(app.closed_tabs.len(), 1);
        assert_eq!(app.closed_tabs[0].code, "482913");
    }

    #[test]
    fn typed_code_reuses_an_existing_failed_workspace_without_reloading_its_preferences() {
        let mut saved = saved_device("482913", "studio", 20);
        saved.clipboard_sync = true;
        saved.audio_enabled = true;
        let quality = QualitySettings {
            fps: 77,
            bitrate_kbps: 9_000,
            ..Quality::Balanced.settings()
        };
        let mut app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            pairing: "706547".into(),
            quality,
            session: SessionState::Idle,
            remote: RemoteSnapshot {
                phase: RemotePhase::Failed,
                host_name: "studio".into(),
                problem: Some(Problem::PairingRequired),
                ..Default::default()
            },
            clipboard_sync: false,
            audio_enabled: false,
            saved_devices: vec![saved],
            closed_tabs: vec![ClosedTab {
                code: "482913".into(),
                quality,
                resume: None,
                host_key: None,
                clipboard_sync: true,
                audio_enabled: true,
                mic_enabled: false,
                av_sync_enabled: false,
                view_mode: ViewMode::Fit,
            }],
            ..Application::default()
        };

        assert!(open_device_session(&app, "482913", Lang::En).is_some());
        app.start_connection();

        assert_eq!(app.session, SessionState::Connected);
        assert_eq!(app.pairing, "706547");
        assert_eq!(app.quality, quality);
        assert!(!app.clipboard_sync);
        assert!(!app.audio_enabled);
        assert!(app.closed_tabs.is_empty());
    }

    #[test]
    fn reopening_reuses_an_existing_failed_tab_and_clears_its_history_entry() {
        let closed = ClosedTab {
            code: "482913".into(),
            quality: Quality::Balanced.settings(),
            resume: Some([7; 16]),
            host_key: Some("ab".repeat(32)),
            clipboard_sync: true,
            audio_enabled: true,
            mic_enabled: false,
            av_sync_enabled: false,
            view_mode: ViewMode::Fit,
        };
        let mut app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Idle,
            remote: RemoteSnapshot {
                phase: RemotePhase::Failed,
                host_name: "studio".into(),
                problem: Some(Problem::HostUnresponsive),
                retry_signal: 4,
                ..Default::default()
            },
            retry_count: 6,
            closed_tabs: vec![closed],
            ..Application::default()
        };

        app.reopen_last_tab();

        assert!(app.closed_tabs.is_empty());
        assert!(app.controller_tabs.is_empty());
        assert_eq!(app.retry_count, 0);
        assert_eq!(app.retry_signal_seen, 4);
        assert_eq!(app.session, SessionState::Connected);
    }

    #[test]
    fn reopening_a_session_converts_the_existing_draft_in_place() {
        let quality = QualitySettings {
            fps: 90,
            bitrate_kbps: 12_000,
            ..Quality::Balanced.settings()
        };
        let closed = ClosedTab {
            code: "482913".into(),
            quality,
            resume: Some([7; 16]),
            host_key: Some("ab".repeat(32)),
            clipboard_sync: false,
            audio_enabled: false,
            mic_enabled: true,
            av_sync_enabled: true,
            view_mode: ViewMode::Original,
        };
        let mut app = Application {
            mode: AppMode::Controller,
            code: "731".into(),
            pairing: "111222".into(),
            quality: Quality::Hd.apply(preferred_quality_settings()),
            closed_tabs: vec![closed],
            ..Application::default()
        };
        let active_id = app.active_tab_id;

        app.reopen_last_tab();

        assert_eq!(app.active_tab_id, active_id);
        assert_eq!(app.tab_order, [active_id]);
        assert!(app.controller_tabs.is_empty());
        assert!(app.closed_tabs.is_empty());
        assert_eq!(app.code, "482913");
        assert!(app.pairing.is_empty());
        assert_eq!(app.quality, quality);
        assert!(!app.clipboard_sync);
        assert!(!app.audio_enabled);
        assert!(app.mic_enabled);
        assert!(app.av_sync_enabled);
        assert_eq!(app.view_mode, ViewMode::Original);
        assert_eq!(app.session, SessionState::Connected);
    }

    #[test]
    fn saved_device_rows_show_recent_quality_or_the_existing_session() {
        let now = 1_000_000;
        let mut device = saved_device("482913", "studio", now - 5 * 60 * 1_000);
        assert_eq!(
            saved_device_metadata(&device, None, now, Lang::Zh),
            "482 913  ·  5分钟前  ·  均衡"
        );
        assert_eq!(
            saved_device_metadata(&device, None, now, Lang::En),
            "482 913  ·  5 minutes ago  ·  Balanced"
        );

        let open = OpenDeviceSession {
            active: false,
            phase: RemotePhase::Reconnecting,
            label: "正在重连".into(),
        };
        assert_eq!(
            saved_device_metadata(&device, Some(&open), now, Lang::Zh),
            "482 913  ·  正在重连"
        );

        let mut custom = Quality::Balanced.settings();
        custom.fps = 47;
        device.quality = Some(custom);
        assert_eq!(
            saved_device_metadata(&device, None, now, Lang::En),
            "482 913  ·  5 minutes ago  ·  Custom quality"
        );
    }

    #[test]
    fn escape_clears_the_my_devices_search_like_tauri() {
        use plico_renderer::{
            FrameSource, KeyEvent, KeyLocation, KeyPhase, Modifiers, SemanticAction, SemanticRole,
            TextContext, UiEvent,
        };

        let devices = (0..7)
            .map(|index| {
                saved_device(
                    &(482_913 + index * 10_001).to_string(),
                    &format!("studio-{index}"),
                    index,
                )
            })
            .collect();
        let app = Application {
            mode: AppMode::Controller,
            saved_devices: devices,
            device_query: "missing".into(),
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 1_280, 900);
        let search = source
            .semantics()
            .node_by_role(SemanticRole::TextInput, "Search My devices", None)
            .expect("seven saved devices expose search")
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Focus { target: search }));

        source.handle_event(UiEvent::Key(KeyEvent {
            phase: KeyPhase::Down,
            key: "Escape".into(),
            code: "Escape".into(),
            key_without_modifiers: "Escape".into(),
            text: None,
            text_with_all_modifiers: None,
            location: KeyLocation::Standard,
            modifiers: Modifiers::empty(),
            repeat: false,
            synthetic: false,
        }));
        source.build_frame(&mut text, 1_280, 900);

        assert!(source.view().device_query.is_empty());
    }

    #[test]
    fn saved_device_primary_content_is_an_accessible_open_action() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            remote: RemoteSnapshot {
                server_online: true,
                ..Default::default()
            },
            saved_devices: vec![saved_device("482913", "studio", 1)],
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 1_280, 900);
        let open = source
            .semantics()
            .node_by_role(SemanticRole::Button, "Connect to studio", None)
            .expect("the device's primary content is keyboard-accessible")
            .id;

        assert!(source.handle_semantic_action(SemanticAction::Click { target: open }));
        source.build_frame(&mut text, 1_280, 900);

        assert_eq!(source.view().code, "482913");
        assert_eq!(source.view().session, SessionState::Connected);
    }

    #[test]
    fn relative_device_time_is_localized_and_future_safe() {
        let now = 2_000_000_000_000;
        assert_eq!(relative_time(now + 10_000, now, Lang::En), "now");
        assert_eq!(
            relative_time(now - 2 * 60 * 60 * 1_000, now, Lang::Zh),
            "2小时前"
        );
        assert_eq!(
            relative_time(now - 26 * 60 * 60 * 1_000, now, Lang::En),
            "yesterday"
        );
        assert_eq!(
            relative_time(now - 3 * 24 * 60 * 60 * 1_000, now, Lang::En),
            "3 days ago"
        );
        assert_eq!(relative_time(0, now, Lang::Zh), "");

        let old = now - 45 * 24 * 60 * 60 * 1_000;
        assert_eq!(
            relative_time(old, now, Lang::En),
            localized_date(old, Lang::En, &jiff::tz::TimeZone::system()).unwrap()
        );
        assert_eq!(
            localized_date(1_789_732_800_000, Lang::Zh, &jiff::tz::TimeZone::UTC).as_deref(),
            Some("2026/9/18")
        );
        assert_eq!(
            localized_date(1_789_732_800_000, Lang::En, &jiff::tz::TimeZone::UTC).as_deref(),
            Some("9/18/2026")
        );
    }

    #[test]
    fn saved_device_reuses_an_already_open_active_tab() {
        let mut app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connected,
            remote: RemoteSnapshot {
                phase: RemotePhase::Connected,
                server_online: true,
                ..Default::default()
            },
            ..Application::default()
        };
        assert_eq!(app.open_tab_for_device("482913"), Some(app.active_tab_id));
        app.connect_saved("482913".into());
        assert_eq!(app.session, SessionState::Connected);

        app.session = SessionState::Idle;
        app.remote.phase = RemotePhase::Idle;
        assert_eq!(app.open_tab_for_device("482913"), None);
    }

    #[test]
    fn tab_reordering_is_stable_and_stops_at_the_edges() {
        let mut order = vec![11, 22, 33, 44];
        assert!(move_ordered_id(&mut order, 33, -1));
        assert_eq!(order, [11, 33, 22, 44]);
        assert!(move_ordered_id(&mut order, 33, 1));
        assert_eq!(order, [11, 22, 33, 44]);
        assert!(!move_ordered_id(&mut order, 11, -1));
        assert!(!move_ordered_id(&mut order, 44, 1));
        assert!(!move_ordered_id(&mut order, 99, 1));
    }

    #[test]
    fn overflowing_tab_strip_keeps_the_active_tab_visible() {
        assert_eq!(tab_strip_capacity(720.), 2);
        assert_eq!(tab_strip_capacity(980.), 3);
        assert_eq!(tab_strip_capacity(200.), 1);

        assert_eq!(tab_strip_window(8, 0, 3), 0..3);
        assert_eq!(tab_strip_window(8, 2, 3), 0..3);
        assert_eq!(tab_strip_window(8, 3, 3), 1..4);
        assert_eq!(tab_strip_window(8, 7, 3), 5..8);
        assert_eq!(tab_strip_window(2, 1, 9), 0..2);
        assert_eq!(tab_strip_window(0, 0, 3), 0..0);
    }

    #[test]
    fn settings_shortcut_respects_remote_keyboard_ownership() {
        use plico_renderer::{KeyEvent, KeyPhase, Modifiers};

        let key = KeyEvent::logical(KeyPhase::Down, ",", Modifiers::CONTROL);
        let mut app = Application::default();
        assert!(app.on_unhandled_key(&key));
        assert!(app.settings_open);

        app.settings_open = false;
        app.session = SessionState::Connected;
        assert!(!app.on_unhandled_key(&key));
        assert!(!app.settings_open);

        app.grid_open = true;
        assert!(app.on_unhandled_key(&key));
        assert!(app.settings_open);
    }

    #[test]
    fn local_shortcuts_do_not_run_behind_confirmation_dialogs() {
        use plico_renderer::{KeyEvent, KeyPhase, Modifiers};

        let settings = KeyEvent::logical(KeyPhase::Down, ",", Modifiers::CONTROL);
        let mut app = Application {
            to_host_confirm: true,
            ..Default::default()
        };
        assert!(!app.on_unhandled_key(&settings));
        app.to_host_confirm = false;
        app.host_command_confirm = true;
        assert!(!app.on_unhandled_key(&settings));
        app.host_command_confirm = false;
        assert!(!app.settings_open);
        assert!(app.on_unhandled_key(&settings));
    }

    #[test]
    fn numbered_tab_shortcuts_accept_only_one_through_nine() {
        assert_eq!(shortcut_tab_index("Digit1", 5), Some(0));
        assert_eq!(shortcut_tab_index("Digit5", 5), Some(4));
        assert_eq!(shortcut_tab_index("Digit6", 5), None);
        assert_eq!(shortcut_tab_index("Digit9", 5), Some(4));
        assert_eq!(shortcut_tab_index("Digit0", 5), None);
        assert_eq!(shortcut_tab_index("Numpad1", 5), None);
        assert_eq!(shortcut_tab_index("Digit1", 0), None);
    }

    #[test]
    fn device_grid_keeps_controller_tab_shortcuts_available() {
        use plico_renderer::{KeyEvent, KeyLocation, KeyPhase, Modifiers};

        let close_tab = KeyEvent {
            phase: KeyPhase::Down,
            key: "w".into(),
            code: "KeyW".into(),
            key_without_modifiers: "w".into(),
            text: None,
            text_with_all_modifiers: None,
            location: KeyLocation::Standard,
            modifiers: Modifiers::CONTROL,
            repeat: false,
            synthetic: false,
        };
        let mut app = Application {
            mode: AppMode::Controller,
            session: SessionState::Connected,
            ..Application::default()
        };

        assert!(
            !Application::on_unhandled_key(&mut app, &close_tab),
            "a live interactive surface owns controller shortcuts"
        );
        app.grid_open = true;
        assert!(
            Application::on_unhandled_key(&mut app, &close_tab),
            "the non-interactive grid keeps browser-style tab shortcuts"
        );
        assert_eq!(app.session, SessionState::Connected);
        assert!(app.grid_open, "Ctrl+W must not close a background session");
        app.settings_open = true;
        assert!(
            !Application::on_unhandled_key(&mut app, &close_tab),
            "settings still owns its keyboard input"
        );
    }

    #[test]
    fn grid_overlay_exposes_open_close_and_add_as_native_buttons() {
        struct Overlay(Option<remote::GridAction>);
        impl TreeView for Overlay {
            fn show(&mut self, cx: &mut Ui) {
                if let Some(action) =
                    grid_action_overlay(cx, &[(7, "Studio · Live".into())], Lang::En)
                {
                    self.0 = Some(action);
                }
            }
        }
        assert_eq!(grid_column_count(1), 1);
        assert_eq!(grid_column_count(2), 2);
        assert_eq!(grid_column_count(5), 3);
        assert_eq!(grid_column_count(10), 4);

        let mut tester = plico_tree::TreeTester::new(Overlay(None));
        assert_eq!(tester.view().0, None);
        for (label, expected) in [
            ("Open Studio · Live", remote::GridAction::Select(7)),
            ("Disconnect Studio · Live", remote::GridAction::Close(7)),
            ("Add device", remote::GridAction::Add),
        ] {
            tester.click_button(label);
            assert_eq!(tester.view_mut().0.take(), Some(expected));
        }
    }

    #[test]
    fn controller_shortcut_order_includes_the_grid_as_a_pinned_first_view() {
        assert_eq!(
            controller_shortcut_views(&[11, 22, 33], true),
            [
                ControllerShortcutView::Grid,
                ControllerShortcutView::Tab(11),
                ControllerShortcutView::Tab(22),
                ControllerShortcutView::Tab(33),
            ]
        );
        assert_eq!(
            controller_shortcut_views(&[11], false),
            [ControllerShortcutView::Tab(11)]
        );

        let mut app = Application {
            mode: AppMode::Controller,
            session: SessionState::Connected,
            ..Application::default()
        };
        assert!(
            !app.grid_tab_visible(),
            "one ordinary session does not need a grid tab"
        );
        app.grid_open = true;
        assert!(
            app.grid_tab_visible(),
            "the pinned grid remains addressable while its last session is visible"
        );
        assert_eq!(
            app.ordered_shortcut_views(),
            [
                ControllerShortcutView::Grid,
                ControllerShortcutView::Tab(app.active_tab_id),
            ]
        );
    }

    #[test]
    fn session_tabs_and_grid_distinguish_live_recovery_and_failure_states() {
        assert_eq!(
            session_tab_accessibility_label("Studio", "482913", "Reconnecting", false),
            "Studio · 482   913 · Reconnecting"
        );
        assert_eq!(
            session_tab_accessibility_label("New connection", "", "Disconnected", true),
            "New connection"
        );
        assert_eq!(
            session_tab_close_accessibility_label("Studio", "482913", false, Lang::En),
            "Disconnect Studio · 482   913 (Ctrl+W)"
        );
        assert_eq!(
            session_tab_close_accessibility_label("新建连接", "", true, Lang::Zh),
            "关闭新建连接（Ctrl+W）"
        );
        assert_eq!(
            session_tab_prefix(SessionState::Connected, RemotePhase::Connected),
            "● "
        );
        assert_eq!(
            session_tab_prefix(SessionState::Connecting, RemotePhase::Reconnecting),
            "◌ "
        );
        assert_eq!(
            session_tab_prefix(SessionState::Idle, RemotePhase::Failed),
            "⚠ "
        );
        assert_eq!(
            grid_session_label(
                "482913",
                &RemoteSnapshot {
                    phase: RemotePhase::AwaitingApproval,
                    host_name: "studio".into(),
                    ..Default::default()
                },
                SessionState::Connecting,
                Lang::En,
            ),
            "studio · Awaiting approval"
        );
        assert_eq!(
            grid_session_label(
                "482913",
                &RemoteSnapshot {
                    phase: RemotePhase::Failed,
                    host_name: "studio".into(),
                    ..Default::default()
                },
                SessionState::Idle,
                Lang::Zh,
            ),
            "studio · 连接中断"
        );
    }

    #[test]
    fn the_single_controller_draft_is_pinned_and_cannot_be_closed() {
        assert!(controller_workspace_is_draft(
            "",
            SessionState::Idle,
            &RemoteSnapshot::default()
        ));
        assert!(controller_workspace_is_draft(
            "482913",
            SessionState::Idle,
            &RemoteSnapshot::default()
        ));
        assert!(controller_workspace_is_draft(
            "",
            SessionState::Connecting,
            &RemoteSnapshot::default()
        ));
        assert!(!controller_workspace_is_draft(
            "482913",
            SessionState::Idle,
            &RemoteSnapshot {
                phase: RemotePhase::Failed,
                host_name: "studio".into(),
                ..Default::default()
            }
        ));

        use plico_renderer::{SemanticRole, TextContext};
        let mut app = Application {
            mode: AppMode::Controller,
            code: "482".into(),
            tab_order: vec![1, 2],
            ..Application::default()
        };
        app.move_tab(app.active_tab_id, 1);
        assert_eq!(app.tab_order, [1, 2], "the draft stays pinned");
        app.close_tab(app.active_tab_id);
        assert_eq!(app.code, "482", "Ctrl+W cannot clear the sole draft");

        let mut source = TreeSource::new(app);
        source.build_frame(&mut TextContext::new(), 980, 720);
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Button, "×", None)
                .is_none(),
            "the sole new-connection tab cannot be closed"
        );
    }

    #[test]
    fn auxiliary_click_closes_a_session_tab_without_becoming_remote_input() {
        use plico_renderer::{
            FrameSource, Modifiers, Point, PointerButton, PointerEvent, PointerPhase,
            PointerProperties, SemanticRole, TextContext, UiEvent,
        };

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            pairing: "123456".into(),
            quality: Quality::Hd.settings(),
            session: SessionState::Connected,
            remote: RemoteSnapshot {
                phase: RemotePhase::Connected,
                host_name: "studio".into(),
                ..Default::default()
            },
            remembered_session: Some(RememberedSession {
                code: "482913".into(),
                host_key: "ab".repeat(32),
                quality: Quality::Hd.settings(),
                resume: [7; 16],
            }),
            retry_signal_seen: 9,
            clipboard_sync: false,
            audio_enabled: false,
            mic_enabled: true,
            av_sync_enabled: true,
            view_mode: ViewMode::Original,
            mouse_lock_hinted_tabs: std::collections::HashSet::from([1]),
            mouse_lock_hint: Some(MouseLockHint {
                tab_id: 1,
                expires_at: std::time::Instant::now() + std::time::Duration::from_secs(60),
            }),
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = CloseAwareSurfaceSource::new(app, SwitchingRemoteSurface::preview_grid(1));
        let mut text = TextContext::new();
        source.build_frame(&mut text, 980, 720);
        let tab_label = session_tab_accessibility_label("studio", "482913", "Live", false);
        let tab = source
            .inner
            .semantics()
            .node_by_role(SemanticRole::Button, &tab_label, None)
            .expect("connected tab is exposed")
            .clone();
        let point = Point {
            x: f64::from((tab.bounds[0] + tab.bounds[2]) / 2.),
            y: f64::from((tab.bounds[1] + tab.bounds[3]) / 2.),
        };
        let pointer = |phase, buttons| {
            UiEvent::Pointer(PointerEvent {
                phase,
                position: point,
                button: Some(PointerButton::Auxiliary),
                buttons,
                modifiers: Modifiers::empty(),
                properties: PointerProperties::default(),
            })
        };

        assert!(source.handle_event(pointer(PointerPhase::Down, 1)).handled);
        assert!(source.handle_event(pointer(PointerPhase::Up, 0)).handled);
        assert!(source.inner.view().code.is_empty());
        assert!(source.inner.view().pairing.is_empty());
        assert_eq!(source.inner.view().quality, preferred_quality_settings());
        assert_eq!(source.inner.view().session, SessionState::Idle);
        assert!(source.inner.view().remembered_session.is_none());
        assert_eq!(source.inner.view().retry_signal_seen, 0);
        assert!(source.inner.view().clipboard_sync);
        assert!(source.inner.view().audio_enabled);
        assert!(!source.inner.view().mic_enabled);
        assert!(!source.inner.view().av_sync_enabled);
        assert_eq!(source.inner.view().view_mode, ViewMode::Fit);
        assert!(source.inner.view().mouse_lock_hinted_tabs.is_empty());
        assert!(source.inner.view().mouse_lock_hint.is_none());
    }

    #[test]
    fn tab_drag_requires_a_threshold_and_suppresses_release_click_after_reordering() {
        let mut drag = TabDragState::default();
        assert_eq!(drag.sample(true, Some((100., 20.)), true), (0, false, true));
        assert_eq!(
            drag.sample(true, Some((120., 22.)), true),
            (0, false, false)
        );
        assert_eq!(
            drag.sample(false, Some((120., 22.)), true),
            (0, false, false)
        );

        assert_eq!(drag.sample(true, Some((100., 20.)), true), (0, false, true));
        assert_eq!(
            drag.sample(true, Some((137., 20.)), true),
            (1, false, false)
        );
        assert_eq!(
            drag.sample(false, Some((137., 20.)), true),
            (0, true, false)
        );
        assert_eq!(drag, TabDragState::default());

        assert_eq!(drag.sample(true, Some((200., 20.)), true), (0, false, true));
        assert_eq!(
            drag.sample(true, Some((160., 20.)), true),
            (-1, false, false)
        );

        drag = TabDragState::default();
        assert_eq!(drag.sample(true, Some((10., 5.)), false), (0, false, true));
        assert_eq!(drag.sample(true, Some((80., 5.)), false), (0, false, false));
        assert_eq!(
            drag.sample(false, Some((80., 5.)), false),
            (0, false, false)
        );
    }

    #[test]
    fn draggable_tab_preserves_clicks_and_reports_real_pointer_drags() {
        use plico_renderer::{
            FrameSource, Point, PointerButton, PointerEvent, PointerPhase::*, UiEvent,
        };
        struct Tab(TabInteraction);
        impl TreeView for Tab {
            fn show(&mut self, cx: &mut Ui) {
                cx.keyed(7_u64, |cx| {
                    let event = draggable_tab(cx, "Studio".into(), "Studio".into(), false, true);
                    if event != TabInteraction::default() {
                        self.0 = event;
                    }
                });
            }
        }
        let mut source = TreeSource::new(Tab(Default::default()));
        let mut text = plico_renderer::TextContext::new();
        source.build_frame(&mut text, 150, 28);
        let mut pointer = |phase, x| {
            source.handle_event(UiEvent::Pointer(PointerEvent {
                phase,
                position: Point { x, y: 12. },
                button: (phase != Move).then_some(PointerButton::Primary),
                buttons: if phase == Up { 0 } else { 1 },
                modifiers: Default::default(),
                properties: Default::default(),
            }));
            source.build_frame(&mut text, 150, 28);
            std::mem::take(&mut source.view_mut().0)
        };
        assert!(pointer(Down, 6.).press_started);
        assert_eq!(pointer(Move, 26.), TabInteraction::default());
        assert!(pointer(Up, 26.).clicked, "small movement remains a click");
        assert!(pointer(Down, 6.).press_started);
        assert_eq!(pointer(Move, 46.).move_direction, 1);
        assert!(
            !pointer(Up, 46.).clicked,
            "release after reordering cannot activate the tab again"
        );
    }

    #[test]
    fn recognizes_tauri_quality_presets_without_discarding_custom_settings() {
        for quality in [
            Quality::Saver,
            Quality::Balanced,
            Quality::Smooth,
            Quality::Hd,
            Quality::Native,
        ] {
            assert_eq!(Quality::from_settings(&quality.settings()), Some(quality));
        }
        let custom = QualitySettings {
            fps: 48,
            bitrate_kbps: 6_500,
            ..QualitySettings::default()
        };
        assert_eq!(Quality::from_settings(&custom), None);

        let selected = Quality::Hd.apply(QualitySettings {
            codec: Codec::H265,
            draw_cursor: true,
            video_paused: false,
            ..QualitySettings::default()
        });
        assert_eq!(selected.codec, Codec::H265);
        assert!(selected.draw_cursor);
        assert_eq!(selected.fps, 60);
        assert_eq!(selected.bitrate_kbps, 16_000);
        assert_eq!(selected.max_short, 1440);
    }

    #[test]
    fn bitrate_slider_matches_tauri_logarithmic_scale_and_labels() {
        assert!(bitrate_slider_position(500).abs() < f64::EPSILON);
        assert!((bitrate_slider_position(5_000) - 50.).abs() < 1.0e-9);
        assert!((bitrate_slider_position(50_000) - 100.).abs() < 1.0e-9);
        assert_eq!(bitrate_from_slider(0.), 500);
        assert_eq!(bitrate_from_slider(50.), 5_000);
        assert_eq!(bitrate_from_slider(100.), 50_000);
        assert_eq!(quality_bitrate_label(500), "500 kbps");
        assert_eq!(quality_bitrate_label(5_500), "5.5 Mbps");
        assert_eq!(quality_bitrate_label(12_000), "12 Mbps");
    }

    #[test]
    fn custom_quality_is_kept_exactly_in_the_saved_device() {
        let mut app = Application {
            code: "482913".into(),
            saved_devices: vec![saved_device("482913", "Studio", 10)],
            ..Application::default()
        };
        let custom = QualitySettings {
            fps: 48,
            bitrate_kbps: 6_500,
            max_short: 2160,
            adaptive: false,
            codec: Codec::H265,
            draw_cursor: true,
            video_paused: false,
        };
        app.set_quality(custom);
        assert_eq!(app.quality, custom);
        assert_eq!(app.saved_devices[0].quality, Some(custom));
    }

    #[test]
    fn first_connection_keeps_the_quality_selected_in_the_draft() {
        let selected = Quality::Hd.apply(preferred_quality_settings());
        let mut app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            quality: selected,
            ..Application::default()
        };

        app.start_connection();

        assert_eq!(app.quality, selected);
        assert_eq!(app.session, SessionState::Connected);
    }

    #[test]
    fn my_devices_connection_restores_its_remembered_quality() {
        let remembered = Quality::Saver.apply(preferred_quality_settings());
        let mut device = saved_device("482913", "Studio", 10);
        device.quality = Some(remembered);
        let mut app = Application {
            mode: AppMode::Controller,
            quality: Quality::Hd.apply(preferred_quality_settings()),
            saved_devices: vec![device],
            ..Application::default()
        };

        app.connect_saved("482913".into());

        assert_eq!(app.quality, remembered);
        assert_eq!(app.session, SessionState::Connected);
    }

    #[test]
    fn my_devices_retry_from_an_initial_failure_still_restores_saved_preferences() {
        let remembered = Quality::Saver.apply(preferred_quality_settings());
        let mut device = saved_device("482913", "Studio", 10);
        device.quality = Some(remembered);
        device.clipboard_sync = false;
        device.audio_enabled = false;
        device.mic_enabled = true;
        device.av_sync_enabled = true;
        device.view_original = true;
        let mut app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            pairing: "111222".into(),
            quality: Quality::Hd.apply(preferred_quality_settings()),
            session: SessionState::Idle,
            remote: RemoteSnapshot {
                phase: RemotePhase::Failed,
                problem: Some(Problem::PairingRequired),
                ..Default::default()
            },
            saved_devices: vec![device],
            ..Application::default()
        };

        assert!(controller_workspace_is_draft(
            &app.code,
            app.session,
            &app.remote
        ));
        assert_eq!(app.open_tab_for_device("482913"), None);
        assert_eq!(open_device_session(&app, "482913", Lang::En), None);
        app.connect_saved("482913".into());

        assert_eq!(app.quality, remembered);
        assert!(app.pairing.is_empty());
        assert!(!app.clipboard_sync);
        assert!(!app.audio_enabled);
        assert!(app.mic_enabled);
        assert!(app.av_sync_enabled);
        assert_eq!(app.view_mode, ViewMode::Original);
        assert_eq!(app.session, SessionState::Connected);
    }

    #[test]
    fn typed_saved_code_keeps_draft_quality_but_restores_control_preferences() {
        let selected = Quality::Hd.apply(preferred_quality_settings());
        let mut device = saved_device("482913", "Studio", 10);
        device.quality = Some(Quality::Saver.apply(preferred_quality_settings()));
        device.clipboard_sync = false;
        device.audio_enabled = false;
        device.mic_enabled = true;
        device.av_sync_enabled = true;
        device.view_original = true;
        let mut app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            quality: selected,
            saved_devices: vec![device],
            ..Application::default()
        };

        app.start_connection();

        assert_eq!(app.quality, selected);
        assert!(!app.clipboard_sync);
        assert!(!app.audio_enabled);
        assert!(app.mic_enabled);
        assert!(app.av_sync_enabled);
        assert_eq!(app.view_mode, ViewMode::Original);
    }

    #[test]
    fn restores_each_devices_session_preferences_and_defaults_unknown_devices() {
        let mut device = saved_device("482913", "Studio", 10);
        let custom_quality = QualitySettings {
            fps: 48,
            bitrate_kbps: 6_500,
            max_short: 1440,
            adaptive: false,
            codec: Codec::H265,
            draw_cursor: true,
            video_paused: false,
        };
        device.quality = Some(custom_quality);
        device.clipboard_sync = false;
        device.audio_enabled = false;
        device.mic_enabled = true;
        device.av_sync_enabled = true;
        device.view_original = true;
        let mut app = Application {
            code: device.code.clone(),
            saved_devices: vec![device],
            ..Application::default()
        };

        app.restore_device_preferences();
        assert_eq!(app.quality, custom_quality);
        assert!(!app.clipboard_sync);
        assert!(!app.audio_enabled);
        assert!(app.mic_enabled);
        assert!(app.av_sync_enabled);
        assert_eq!(app.view_mode, ViewMode::Original);

        app.code = "731205".into();
        app.restore_device_preferences();
        assert_eq!(app.quality, preferred_quality_settings());
        assert!(app.clipboard_sync);
        assert!(app.audio_enabled);
        assert!(!app.mic_enabled);
        assert!(!app.av_sync_enabled);
        assert_eq!(app.view_mode, ViewMode::Fit);
    }

    #[test]
    fn new_connections_prefer_the_best_local_decoder_without_changing_the_preset() {
        let preferred = preferred_quality_settings();
        let supported = video_decoder::supported_codecs();
        assert_eq!(
            preferred.codec,
            supported.first().copied().unwrap_or(Codec::H264)
        );
        assert_eq!(preferred.fps, QualitySettings::default().fps);
        assert_eq!(
            preferred.bitrate_kbps,
            QualitySettings::default().bitrate_kbps
        );
        assert_eq!(preferred.max_short, QualitySettings::default().max_short);
        assert_eq!(preferred.adaptive, QualitySettings::default().adaptive);
        assert_eq!(
            preferred.draw_cursor,
            QualitySettings::default().draw_cursor
        );
    }

    #[test]
    fn chooses_shortcuts_from_protocol_platform_then_os_fallback() {
        assert_eq!(
            shortcuts_for(Some(Platform::Windows), "Linux"),
            WINDOWS_SHORTCUTS
        );
        assert_eq!(
            shortcuts_for(Some(Platform::Mac), "Windows 11"),
            MAC_SHORTCUTS
        );
        assert_eq!(
            shortcuts_for(Some(Platform::Linux), "macOS"),
            LINUX_SHORTCUTS
        );
        assert_eq!(shortcuts_for(None, "Windows 11 Pro"), WINDOWS_SHORTCUTS);
        assert_eq!(shortcuts_for(None, "macOS 15.3"), MAC_SHORTCUTS);
        assert_eq!(shortcuts_for(None, "Ubuntu 24.04"), LINUX_SHORTCUTS);
    }

    #[test]
    fn labels_every_known_system_action() {
        for action in SystemAction::KNOWN {
            assert_ne!(system_action_label(*action, Lang::Zh), "未知操作");
            assert_ne!(system_action_label(*action, Lang::En), "Unknown action");
        }
    }

    #[test]
    fn audio_button_prioritizes_problems_and_keeps_compact_copy_short() {
        assert_eq!(
            audio_button_label(true, false, 128, false, Lang::En),
            "Sound: 128 ms"
        );
        assert_eq!(
            audio_button_label(true, false, 0, false, Lang::Zh),
            "声音：60 ms",
            "the initial target is useful before the first stats publication"
        );
        assert_eq!(
            audio_button_label(true, true, 128, false, Lang::En),
            "Sound: Problem"
        );
        assert_eq!(
            audio_button_label(true, true, 128, true, Lang::En),
            "Muted",
            "the compact toolbar remains an action label and does not grow"
        );
        assert_eq!(
            audio_button_label(false, false, 128, false, Lang::Zh),
            "声音：关"
        );
    }

    #[test]
    fn microphone_button_tracks_remote_and_local_states() {
        assert_eq!(
            microphone_button_label(Some(MicState::Ready), false, false, true, Lang::En).as_deref(),
            Some("Mic")
        );
        assert_eq!(
            microphone_button_label(Some(MicState::Ready), true, false, false, Lang::Zh).as_deref(),
            Some("麦克风：开")
        );
        assert!(
            microphone_button_label(Some(MicState::Unsupported), false, false, false, Lang::En)
                .is_none()
        );
        assert_eq!(
            microphone_button_label(Some(MicState::Busy), true, false, false, Lang::En).as_deref(),
            Some("Mic: Busy")
        );
        assert_eq!(
            microphone_button_label(Some(MicState::Ready), false, true, false, Lang::En).as_deref(),
            Some("Mic: Local problem")
        );
    }

    #[test]
    fn clipboard_audio_and_microphone_use_mutually_exclusive_popovers() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connected,
            remote: RemoteSnapshot {
                phase: RemotePhase::Connected,
                audio_target_ms: 128,
                mic_state: Some(MicState::Ready),
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 1_440, 720);

        let clipboard = source
            .semantics()
            .node_by_role(SemanticRole::Button, "Clipboard: Sync", None)
            .unwrap()
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: clipboard }));
        source.build_frame(&mut text, 1_440, 720);
        assert!(source.view().clipboard_open);
        assert!(
            source
                .semantics()
                .node_by_role(
                    SemanticRole::Button,
                    "Type local clipboard text on the remote",
                    None,
                )
                .is_some()
        );

        let sound = source
            .semantics()
            .node_by_role(SemanticRole::Button, "Sound: 128 ms", None)
            .unwrap()
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: sound }));
        source.build_frame(&mut text, 1_280, 720);
        assert!(source.view().audio_open);
        assert!(!source.view().clipboard_open);
        assert!(
            source
                .semantics()
                .nodes
                .iter()
                .any(|node| { node.label.as_deref() == Some("Adaptive A/V sync") })
        );

        let mic = source
            .semantics()
            .node_by_role(SemanticRole::Button, "Mic: Off", None)
            .unwrap()
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: mic }));
        source.build_frame(&mut text, 1_280, 720);
        assert!(source.view().mic_open);
        assert!(!source.view().audio_open);
        assert!(source.semantics().nodes.iter().any(|node| {
            node.label.as_deref() == Some("The remote is ready to receive microphone audio")
        }));
    }

    #[test]
    fn local_view_mode_preserves_the_saved_quality_choice() {
        let mut app = Application::default();
        let before = app.effective_quality_settings();
        app.view_mode = ViewMode::Original;
        assert_eq!(app.effective_quality_settings(), before);
    }

    #[test]
    fn multiple_displays_use_one_toolbar_control_with_an_informative_panel() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connected,
            remote: RemoteSnapshot {
                server_online: true,
                phase: RemotePhase::Connected,
                current_display: 0,
                displays: vec![
                    DisplayInfo {
                        index: 0,
                        name: "Studio".into(),
                        x: 0,
                        y: 0,
                        width: 2_560,
                        height: 1_440,
                        primary: true,
                    },
                    DisplayInfo {
                        index: 1,
                        name: "Portrait".into(),
                        x: 2_560,
                        y: 0,
                        width: 1_080,
                        height: 1_920,
                        primary: false,
                    },
                ],
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 720, 720);

        let display = source
            .semantics()
            .node_by_role(SemanticRole::Button, "Display 1", None)
            .expect("multiple remote displays collapse into one toolbar control")
            .id;
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Button, "Portrait", None)
                .is_none(),
            "the toolbar does not lay every display out as a separate button"
        );
        assert!(source.handle_semantic_action(SemanticAction::Click { target: display }));
        source.build_frame(&mut text, 720, 720);
        assert!(source.view().displays_open);
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Button, "Studio · Primary, 2560 × 1440", None,)
                .is_some()
        );
        let portrait = source
            .semantics()
            .node_by_role(SemanticRole::Button, "Portrait, 1080 × 1920", None)
            .expect("the display panel exposes each display's orientation and resolution")
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: portrait }));
        source.build_frame(&mut text, 720, 720);
        assert!(!source.view().displays_open);
    }

    #[test]
    fn fullscreen_toggle_emits_native_window_commands() {
        let mut app = Application::default();
        app.toggle_fullscreen();
        assert!(app.fullscreen);
        assert_eq!(
            Application::take_host_action(&mut app),
            Some(HostAction::Window(WindowCommand::SetFullscreen(true)))
        );
        assert!(Application::take_host_action(&mut app).is_none());

        app.toggle_fullscreen();
        assert!(!app.fullscreen);
        assert_eq!(
            Application::take_host_action(&mut app),
            Some(HostAction::Window(WindowCommand::SetFullscreen(false)))
        );
    }

    #[test]
    fn native_fullscreen_exit_dismisses_the_immersive_session_menu() {
        let mut app = Application {
            fullscreen: true,
            sessions_open: true,
            ..Application::default()
        };
        app.observe_window_state(false, false);
        assert!(app.fullscreen && app.sessions_open);
        app.observe_window_state(true, false);
        app.observe_window_state(false, false);
        assert!(!app.fullscreen && !app.sessions_open);
        assert!(app.pending_host_actions.is_empty());
    }

    #[test]
    fn native_fullscreen_exit_is_reconciled_only_after_entry_was_observed() {
        let mut seen = false;

        assert!(!reconcile_native_fullscreen(true, false, &mut seen));
        assert!(!seen, "initial metrics may precede the enter command");
        assert!(!reconcile_native_fullscreen(true, true, &mut seen));
        assert!(seen);
        assert!(reconcile_native_fullscreen(true, false, &mut seen));
        assert!(!seen);
        assert!(!reconcile_native_fullscreen(true, false, &mut seen));

        seen = true;
        assert!(!reconcile_native_fullscreen(false, false, &mut seen));
        assert!(!seen, "an app-requested exit resets the native latch");
    }

    #[test]
    fn opening_the_new_connection_draft_exits_immersive_fullscreen() {
        let mut app = Application {
            mode: AppMode::Controller,
            fullscreen: true,
            ..Application::default()
        };

        app.new_tab();

        assert!(!app.fullscreen);
        assert_eq!(app.mode, AppMode::Controller);
        assert_eq!(
            Application::take_host_action(&mut app),
            Some(HostAction::Window(WindowCommand::SetFullscreen(false)))
        );
    }

    #[test]
    fn escape_closes_controller_panels_before_it_can_reach_the_remote() {
        use plico_renderer::{KeyEvent, KeyLocation, KeyPhase, Modifiers};

        let escape = |phase, repeat| KeyEvent {
            phase,
            key: "Escape".into(),
            code: "Escape".into(),
            key_without_modifiers: "Escape".into(),
            text: None,
            text_with_all_modifiers: None,
            location: KeyLocation::Standard,
            modifiers: Modifiers::empty(),
            repeat,
            synthetic: false,
        };
        let mut app = Application {
            server_panel_open: true,
            quality_open: true,
            shortcuts_open: true,
            displays_open: true,
            clipboard_open: true,
            audio_open: true,
            mic_open: true,
            sessions_open: true,
            connection_open: true,
            ..Application::default()
        };
        let focus_epoch = app.remote_focus_epoch;

        assert!(!Application::on_unhandled_key(
            &mut app,
            &escape(KeyPhase::Up, false)
        ));
        assert!(app.quality_open);
        assert!(!Application::on_unhandled_key(
            &mut app,
            &escape(KeyPhase::Down, true)
        ));
        assert!(app.quality_open);
        assert!(Application::on_unhandled_key(
            &mut app,
            &escape(KeyPhase::Down, false)
        ));
        assert!(!app.server_panel_open);
        assert!(!app.quality_open);
        assert!(!app.shortcuts_open);
        assert!(!app.displays_open);
        assert!(!app.clipboard_open);
        assert!(!app.audio_open);
        assert!(!app.mic_open);
        assert!(!app.sessions_open);
        assert!(!app.connection_open);
        assert_ne!(app.remote_focus_epoch, focus_epoch);
        assert!(!Application::on_unhandled_key(
            &mut app,
            &escape(KeyPhase::Down, false)
        ));
    }

    #[test]
    fn remote_popover_exposes_click_away_dismissal() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connected,
            quality_open: true,
            remote: RemoteSnapshot {
                phase: RemotePhase::Connected,
                width: 1920,
                height: 1080,
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 1280, 720);

        let dismiss = source
            .semantics()
            .node_by_role(SemanticRole::Button, "Close remote menu", None)
            .expect("an open remote popover covers the video with a dismiss target")
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: dismiss }));
        source.build_frame(&mut text, 1280, 720);
        assert!(!source.view().quality_open);
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Button, "Close remote menu", None)
                .is_none()
        );
    }

    #[test]
    fn closing_a_remote_popover_restores_surface_keyboard_ownership() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connected,
            quality_open: true,
            remote: RemoteSnapshot {
                phase: RemotePhase::Connected,
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = CloseAwareSurfaceSource::new(
            app,
            SwitchingRemoteSurface::preview_enhanced(EnhanceLevel::Off),
        );
        let mut text = TextContext::new();
        source.build_frame(&mut text, 1_280, 720);
        let dismiss = source
            .inner
            .semantics()
            .node_by_role(SemanticRole::Button, "Close remote menu", None)
            .unwrap()
            .id;

        assert!(source.handle_semantic_action(SemanticAction::Click { target: dismiss }));
        source.build_frame(&mut text, 1_280, 720);
        assert!(!source.inner.view().quality_open);
        assert!(source.remote_keyboard_override);

        source
            .inner
            .update(|app| app.remote.phase = RemotePhase::Failed);
        source.build_frame(&mut text, 1_280, 720);
        assert!(!source.remote_keyboard_override);
    }

    #[test]
    fn controller_session_activity_includes_waiting_and_scheduled_recovery() {
        let code = "482913";
        assert!(controller_session_active(
            code,
            SessionState::Connected,
            &RemoteSnapshot::default(),
            None,
        ));
        assert!(controller_session_active(
            code,
            SessionState::Idle,
            &RemoteSnapshot {
                retryable: true,
                ..Default::default()
            },
            None,
        ));
        assert!(controller_session_active(
            code,
            SessionState::Idle,
            &RemoteSnapshot::default(),
            Some(std::time::Instant::now()),
        ));
        assert!(!controller_session_active(
            code,
            SessionState::Idle,
            &RemoteSnapshot::default(),
            None,
        ));
        assert!(!controller_session_active(
            "",
            SessionState::Connected,
            &RemoteSnapshot::default(),
            None,
        ));
    }

    #[test]
    fn established_session_keeps_its_workspace_during_recovery() {
        let established = RemoteSnapshot {
            phase: RemotePhase::Reconnecting,
            host_name: "studio".into(),
            ..Default::default()
        };
        assert!(controller_workspace_visible(
            "482913",
            SessionState::Connecting,
            &established,
        ));
        assert!(controller_workspace_visible(
            "482913",
            SessionState::Idle,
            &RemoteSnapshot {
                phase: RemotePhase::Failed,
                host_name: "studio".into(),
                ..Default::default()
            },
        ));
        assert!(!controller_workspace_visible(
            "482913",
            SessionState::Connecting,
            &RemoteSnapshot {
                phase: RemotePhase::Waiting,
                ..Default::default()
            },
        ));
        assert!(!controller_workspace_visible(
            "",
            SessionState::Connected,
            &RemoteSnapshot::default(),
        ));
    }

    #[test]
    fn fullscreen_toolbar_tracks_pointer_motion_over_the_hosted_surface() {
        use plico_renderer::{
            FrameSource, Point, PointerEvent, PointerPhase, SemanticRole, TextContext, UiEvent,
        };
        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connected,
            remote: RemoteSnapshot {
                phase: RemotePhase::Connected,
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            fullscreen: true,
            ..Application::default()
        };
        let mut source = CloseAwareSurfaceSource::new(
            app,
            SwitchingRemoteSurface::preview_enhanced(EnhanceLevel::Off),
        );
        let mut text = TextContext::new();
        source.build_frame(&mut text, 1280, 720);
        for (y, visible) in [(10., true), (400., false)] {
            source.handle_event(UiEvent::Pointer(PointerEvent {
                phase: PointerPhase::Move,
                position: Point { x: 500., y },
                button: None,
                buttons: 0,
                modifiers: Default::default(),
                properties: Default::default(),
            }));
            source.build_frame(&mut text, 1280, 720);
            assert_eq!(
                source
                    .inner
                    .semantics()
                    .node_by_role(
                        SemanticRole::Button,
                        "Disconnect and close this session",
                        None
                    )
                    .is_some(),
                visible
            );
        }
    }

    #[test]
    fn connected_toolbar_can_disconnect_directly_while_fullscreen() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connected,
            remote: RemoteSnapshot {
                phase: RemotePhase::Connected,
                host_name: "studio".into(),
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            fullscreen: true,
            // An open panel keeps the immersive toolbar revealed for the
            // deterministic frame; the same control appears at the hot edge.
            quality_open: true,
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 1_280, 720);
        let disconnect = source
            .semantics()
            .node_by_role(
                SemanticRole::Button,
                "Disconnect and close this session",
                None,
            )
            .expect("the immersive toolbar keeps a direct disconnect action")
            .id;

        assert!(source.handle_semantic_action(SemanticAction::Click { target: disconnect }));
        source.build_frame(&mut text, 1_280, 720);

        assert!(source.view().code.is_empty());
        assert!(!source.view().fullscreen);
        assert_eq!(
            source.take_effect().map(|e| e.payload),
            Some(EffectPayload::window(WindowCommand::SetFullscreen(false)))
        );
    }

    #[test]
    fn interrupted_session_exposes_recovery_without_returning_to_the_connect_form() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Idle,
            remote: RemoteSnapshot {
                phase: RemotePhase::Failed,
                host_name: "studio".into(),
                problem: Some(Problem::HostEnded),
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 720, 720);

        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Label, "Connection lost", None)
                .is_some()
        );
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Button, "Reconnect", None)
                .is_some()
        );
        let close = source
            .semantics()
            .node_by_role(SemanticRole::Button, "Close session", None)
            .expect("the interrupted session can be closed")
            .id;
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::TextInput, "Control code", None)
                .is_none(),
            "an established session stays in its workspace instead of showing a new-connection form"
        );

        assert!(source.handle_semantic_action(SemanticAction::Click { target: close }));
        source.build_frame(&mut text, 720, 720);
        assert!(source.view().code.is_empty());
        assert!(!controller_workspace_visible(
            &source.view().code,
            source.view().session,
            &source.view().remote,
        ));
    }

    #[test]
    fn exhausted_session_recovery_uses_the_tauri_reconnect_failed_state() {
        use plico_renderer::{SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Idle,
            retry_count: 4,
            remote: RemoteSnapshot {
                phase: RemotePhase::Failed,
                host_name: "studio".into(),
                problem: Some(Problem::HostUnresponsive),
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 720, 720);

        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Label, "Couldn't reconnect", None)
                .is_some()
        );
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Button, "Reconnect", None)
                .is_some(),
            "an exhausted automatic recovery still keeps the explicit retry action"
        );
    }

    #[test]
    fn waiting_for_a_saved_device_locks_its_identity_but_keeps_quality_editable() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connecting,
            remote: RemoteSnapshot {
                server_online: true,
                phase: RemotePhase::Waiting,
                problem: Some(Problem::HostOffline),
                resume: Some([7; 16]),
                target_code: Some(482_913),
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 720, 720);

        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::TextInput, "Control code", None)
                .expect("waiting target keeps its visible control code")
                .disabled
        );
        assert!(
            !source
                .semantics()
                .node_by_role(SemanticRole::Button, "Balanced", None)
                .expect("quality remains adjustable while the saved device is offline")
                .disabled
        );
        let hd = source
            .semantics()
            .node_by_role(SemanticRole::Button, "HD", None)
            .expect("a waiting session can change its requested quality")
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: hd }));
        source.build_frame(&mut text, 720, 720);
        assert_eq!(
            Quality::from_settings(&source.view().quality),
            Some(Quality::Hd)
        );
    }

    #[test]
    fn saved_device_waiting_workspace_does_not_publish_live_transport_details() {
        use plico_renderer::{SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connecting,
            remote: RemoteSnapshot {
                server_online: true,
                phase: RemotePhase::Waiting,
                host_name: "studio".into(),
                host_os: "Linux".into(),
                status: "Waiting for the remote computer".into(),
                problem: Some(Problem::HostOffline),
                safety: "000-000".into(),
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        assert!(controller_workspace_visible(
            &app.code,
            app.session,
            &app.remote,
        ));

        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 1_280, 720);

        let semantics = source.semantics();
        let labels = semantics
            .exposed_nodes()
            .into_iter()
            .filter(|node| node.role == SemanticRole::Label)
            .filter_map(|node| node.label.as_deref())
            .collect::<Vec<_>>();
        assert!(labels.contains(&"Waiting"));
        assert!(!labels.contains(&"0 × 0"));
        assert!(!labels.contains(&"Relayed"));
        assert!(!labels.contains(&"Safety code 000-000"));
    }

    #[test]
    fn connected_workspace_publishes_live_transport_details() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connected,
            remote: RemoteSnapshot {
                server_online: true,
                phase: RemotePhase::Connected,
                host_name: "studio".into(),
                host_os: "Linux".into(),
                status: "Live remote desktop".into(),
                width: 1_920,
                height: 1_080,
                direct: true,
                safety: "123-456".into(),
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 1_440, 720);

        let semantics = source.semantics();
        let labels = semantics
            .exposed_nodes()
            .into_iter()
            .filter(|node| node.role == SemanticRole::Label)
            .filter_map(|node| node.label.as_deref())
            .collect::<Vec<_>>();
        assert!(labels.contains(&"1920 × 1080"));
        let details = semantics
            .node_by_role(
                SemanticRole::Button,
                "Connection details: Direct, safety code 123-456",
                None,
            )
            .expect("live route and safety code are an accessible disclosure")
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: details }));
        source.build_frame(&mut text, 1_440, 720);
        assert!(source.view().connection_open);
        assert!(
            source
                .semantics()
                .node_by_role(
                    SemanticRole::Label,
                    "Direct sends video between the two devices without going through the server. Relayed sends it through the server. When both paths work, Airhand automatically uses the one with lower latency.",
                    None,
                )
                .is_some()
        );
        assert!(
            source
                .semantics()
                .node_by_role(
                    SemanticRole::Label,
                    "End-to-end encrypted. If the Airhand menu on the remote computer shows the same safety code, nobody is in between.",
                    None,
                )
                .is_some()
        );
    }

    #[test]
    fn quality_panel_uses_remote_codec_capabilities_and_encoder_dimensions() {
        use plico_renderer::{SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connected,
            quality_open: true,
            remote: RemoteSnapshot {
                server_online: true,
                phase: RemotePhase::Connected,
                host_name: "studio".into(),
                host_os: "Linux".into(),
                host_codecs: vec![Codec::H264],
                codec: "H.264 · OpenH264".into(),
                encoder_codec: Some(Codec::H264),
                encoder_hardware: Some(false),
                encoder_width: 1_920,
                encoder_height: 1_080,
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 1_280, 720);

        let h264 = source
            .semantics()
            .node_by_role(SemanticRole::Button, "H.264", None)
            .expect("the universally supported codec remains selectable")
            .disabled;
        let av1 = source
            .semantics()
            .node_by_role(SemanticRole::Button, "AV1", None)
            .expect("the quality panel exposes the AV1 capability")
            .disabled;
        assert!(!h264);
        assert!(av1, "the remote only advertised H.264");
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Button, "AV1 4:4:4", None)
                .expect("true color has a separate capability")
                .disabled
        );
        let semantics = source.semantics();
        let codec_order = semantics
            .exposed_nodes()
            .into_iter()
            .filter(|node| node.role == SemanticRole::Button)
            .filter_map(|node| node.label.as_deref())
            .filter(|label| matches!(*label, "AV1" | "H.265 / HEVC" | "H.264" | "AV1 4:4:4"))
            .collect::<Vec<_>>();
        assert_eq!(codec_order, ["AV1", "H.265 / HEVC", "H.264", "AV1 4:4:4"]);
        assert_eq!(
            active_quality_codec(Codec::AV1, Some(Codec::H264)),
            Codec::H264,
            "the actual encoder wins over the requested format after a host fallback"
        );
        assert!(semantics.exposed_nodes().into_iter().any(|node| {
            node.role == SemanticRole::Label
                && node.label.as_deref() == Some("H.264 · OpenH264 · Software · 1920 × 1080")
        }));
    }

    #[test]
    fn remote_workspace_distinguishes_connecting_reconnecting_and_approval() {
        use plico_renderer::{SemanticRole, TextContext};

        let render_labels = |phase, safety: &str| {
            let app = Application {
                mode: AppMode::Controller,
                code: "482913".into(),
                session: SessionState::Connecting,
                retry_count: u32::from(phase == RemotePhase::Reconnecting) * 3,
                remote: RemoteSnapshot {
                    server_online: true,
                    phase,
                    host_name: "studio".into(),
                    host_os: "Linux".into(),
                    safety: safety.into(),
                    ..Default::default()
                },
                details: AppDetails {
                    lang: Lang::En,
                    ..Default::default()
                },
                ..Application::default()
            };
            let mut source = TreeSource::new(app);
            let mut text = TextContext::new();
            source.build_frame(&mut text, 1_280, 720);
            source
                .semantics()
                .exposed_nodes()
                .into_iter()
                .filter(|node| node.role == SemanticRole::Label)
                .filter_map(|node| node.label.clone())
                .collect::<Vec<_>>()
        };

        let connecting = render_labels(RemotePhase::Connecting, "");
        assert!(connecting.iter().any(|label| label == "Connecting"));
        assert!(!connecting.iter().any(|label| label == "Reconnecting"));

        let reconnecting = render_labels(RemotePhase::Reconnecting, "");
        assert!(reconnecting.iter().any(|label| label == "Reconnecting"));
        assert!(
            reconnecting
                .iter()
                .any(|label| label == "Restoring connection")
        );
        assert!(reconnecting.iter().any(|label| label == "Attempt 3"));

        let approval = render_labels(RemotePhase::AwaitingApproval, "123-456");
        assert!(
            approval
                .iter()
                .any(|label| label == "Waiting for studio to accept")
        );
        assert!(approval.iter().any(|label| {
            label
                == "A request appeared on the other device; the session starts automatically once it is accepted."
        }));
        assert!(approval.iter().any(|label| label == "Safety code 123-456"));
        assert!(approval.iter().any(|label| {
            label
                == "End-to-end encrypted. If the Airhand menu on the remote computer shows the same safety code, nobody is in between."
        }));
    }

    #[test]
    fn pairing_code_enter_retries_from_the_interrupted_workspace() {
        use plico_renderer::{
            FrameSource, KeyEvent, KeyLocation, KeyPhase, Modifiers, SemanticAction, SemanticRole,
            TextContext, UiEvent,
        };

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            pairing: "123456".into(),
            session: SessionState::Idle,
            remote: RemoteSnapshot {
                server_online: true,
                phase: RemotePhase::Failed,
                host_name: "studio".into(),
                host_os: "Linux".into(),
                problem: Some(Problem::PairingRequired),
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 1_280, 720);
        let pairing = source
            .semantics()
            .node_by_role(SemanticRole::TextInput, "Current pairing code", None)
            .expect("the interrupted workspace exposes the requested pairing code")
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Focus { target: pairing }));

        source.handle_event(UiEvent::Key(KeyEvent {
            phase: KeyPhase::Down,
            key: "Enter".into(),
            code: "Enter".into(),
            key_without_modifiers: "Enter".into(),
            text: None,
            text_with_all_modifiers: None,
            location: KeyLocation::Standard,
            modifiers: Modifiers::empty(),
            repeat: false,
            synthetic: false,
        }));
        source.build_frame(&mut text, 1_280, 720);

        assert_eq!(source.view().session, SessionState::Connected);
        assert_eq!(source.view().retry_count, 0);
        assert!(source.view().retry_at.is_none());
    }

    #[test]
    fn enter_submits_a_ready_control_code() {
        use plico_renderer::{
            FrameSource, KeyEvent, KeyLocation, KeyPhase, Modifiers, SemanticAction, SemanticRole,
            TextContext, UiEvent,
        };

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            remote: RemoteSnapshot {
                server_online: true,
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 720, 720);
        let input = source
            .semantics()
            .node_by_role(SemanticRole::TextInput, "Control code", None)
            .expect("connection form exposes its control code input")
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Focus { target: input }));
        source.handle_event(UiEvent::Key(KeyEvent {
            phase: KeyPhase::Down,
            key: "Enter".into(),
            code: "Enter".into(),
            key_without_modifiers: "Enter".into(),
            text: None,
            text_with_all_modifiers: None,
            location: KeyLocation::Standard,
            modifiers: Modifiers::empty(),
            repeat: false,
            synthetic: false,
        }));
        source.build_frame(&mut text, 720, 720);

        assert_eq!(source.view().session, SessionState::Connected);
    }

    #[test]
    fn settings_applies_the_palette_in_the_same_frame_as_a_theme_switch() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            settings_open: true,
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 980, 720);
        assert_eq!(
            source.view().theme().surface,
            Appearance::Dark.theme().surface
        );

        for (label, appearance) in [("Light", Appearance::Light), ("Dark", Appearance::Dark)] {
            let target = source
                .semantics()
                .node_by_role(SemanticRole::RadioButton, label, None)
                .expect("the appearance picker exposes both choices")
                .id;
            assert!(source.handle_semantic_action(SemanticAction::Click { target }));
            source.build_frame(&mut text, 980, 720);
            assert_eq!(source.view().appearance, appearance);
            assert_eq!(source.view().theme(), appearance.theme());
        }
    }

    #[test]
    fn home_keeps_both_cards_and_the_focused_control_code_when_resized() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            details: AppDetails {
                hostname: "workstation".into(),
                lang: Lang::En,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 980, 900);
        let wide = source.semantics();
        let host = wide
            .node_by_role(SemanticRole::Label, "workstation", None)
            .unwrap();
        let connect = wide
            .node_by_role(SemanticRole::TextInput, "Control code", None)
            .unwrap();
        let devices = wide
            .node_by_role(SemanticRole::Label, "My devices", None)
            .unwrap();
        assert!(connect.bounds[0] > host.bounds[2]);
        assert!(devices.bounds[1] > connect.bounds[3]);

        source.build_frame(&mut text, 720, 900);
        let compact = source.semantics();
        let host = compact
            .node_by_role(SemanticRole::Label, "workstation", None)
            .unwrap();
        let connect = compact
            .node_by_role(SemanticRole::TextInput, "Control code", None)
            .unwrap();
        let devices = compact
            .node_by_role(SemanticRole::Label, "My devices", None)
            .unwrap();
        assert!((connect.bounds[0] - host.bounds[0]).abs() < 1.);
        assert!(connect.bounds[1] > host.bounds[3]);
        assert!(devices.bounds[1] > connect.bounds[3]);
        assert_eq!(compact.focus, Some(connect.id));

        source.update(|app| {
            app.remote.server_online = true;
            app.code = "482913".into();
        });
        source.build_frame(&mut text, 720, 900);
        assert_eq!(source.view().mode, AppMode::Host);
        let connect = source
            .semantics()
            .node_by_role(SemanticRole::Button, "Connect", None)
            .unwrap()
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: connect }));
        source.build_frame(&mut text, 720, 900);
        assert_eq!(source.view().mode, AppMode::Controller);
        assert_eq!(source.view().session, SessionState::Connected);
    }

    #[test]
    fn controller_connect_guidance_matches_the_tauri_recovery_copy() {
        use plico_renderer::{SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            remote: RemoteSnapshot {
                server_online: true,
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 720, 900);
        let control = source
            .semantics()
            .node_by_role(SemanticRole::TextInput, "Control code", None)
            .expect("the idle connection form focuses the control code")
            .id;
        assert_eq!(source.semantics().focus, Some(control));
        assert!(
            source
                .semantics()
                .node_by_role(
                    SemanticRole::Label,
                    "Open the Airhand icon menu on the remote computer—right-click it in the Windows system tray or click it in the macOS menu bar—to find its 6-digit control code",
                    None,
                )
                .is_some()
        );

        source.update(|app| {
            app.code = "482913".into();
            app.remote.phase = RemotePhase::Failed;
            app.remote.problem = Some(Problem::PairingRequired);
        });
        source.build_frame(&mut text, 720, 900);
        let pairing = source
            .semantics()
            .node_by_role(SemanticRole::TextInput, "Current pairing code", None)
            .expect("a pairing challenge exposes its pairing input")
            .id;
        assert_eq!(
            source.semantics().focus,
            Some(pairing),
            "a pairing challenge moves focus from the control code to the requested value"
        );
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Label, "Current pairing code", None)
                .is_some()
        );
        assert!(
            source
                .semantics()
                .node_by_role(
                    SemanticRole::Label,
                    "Enter the current 6-digit pairing code from the Airhand menu on the remote computer. After pairing, it remembers this computer",
                    None,
                )
                .is_some()
        );

        source.update(|app| {
            app.code.clear();
            app.remote.phase = RemotePhase::Idle;
            app.remote.problem = None;
            app.remote.server_online = false;
            app.remote.server_problem = Some(Problem::ServerUnreachable {
                detail: "network unavailable".into(),
            });
        });
        source.build_frame(&mut text, 720, 900);
        assert!(
            source
                .semantics()
                .node_by_role(
                    SemanticRole::Label,
                    "Airhand is retrying automatically; you don't need to click Connect repeatedly",
                    None,
                )
                .is_some()
        );
    }

    #[test]
    fn clearing_connection_details_resets_the_entire_draft() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let custom_quality = QualitySettings {
            fps: 90,
            bitrate_kbps: 12_000,
            ..preferred_quality_settings()
        };
        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            pairing: "706547".into(),
            quality: custom_quality,
            session: SessionState::Idle,
            remote: RemoteSnapshot {
                server_online: true,
                phase: RemotePhase::Failed,
                problem: Some(Problem::HostKeyChanged),
                resume: Some([7; 16]),
                host_key: Some("ab".repeat(32)),
                target_code: Some(482_913),
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 720, 720);

        let clear = source
            .semantics()
            .node_by_role(SemanticRole::Button, "Clear connection details", None)
            .expect("a non-empty connection draft exposes one accessible clear action")
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: clear }));
        source.build_frame(&mut text, 720, 720);

        assert!(source.view().code.is_empty());
        assert!(source.view().pairing.is_empty());
        assert_eq!(source.view().quality, preferred_quality_settings());
        assert_eq!(source.view().session, SessionState::Idle);
        assert_eq!(source.view().remote.phase, RemotePhase::Idle);
        assert!(source.view().remote.problem.is_none());
        assert!(source.view().remote.resume.is_none());
        assert!(source.view().remote.host_key.is_none());
        assert!(source.view().remote.target_code.is_none());
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Button, "Clear connection details", None)
                .is_none(),
            "the clear action disappears with the empty draft"
        );
    }

    #[test]
    fn switching_to_host_requires_confirmation_and_resets_the_controller_workspace() {
        let mut app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            pairing: "123456".into(),
            session: SessionState::Connected,
            remote: RemoteSnapshot {
                phase: RemotePhase::Connected,
                ..Default::default()
            },
            clipboard_sync: false,
            audio_enabled: false,
            ..Application::default()
        };

        app.request_mode(AppMode::Host);
        assert_eq!(app.mode, AppMode::Controller);
        assert!(app.to_host_confirm);
        assert_eq!(app.to_host_session_count, 1);
        assert_eq!(app.code, "482913");

        app.switch_to_host();
        assert_eq!(app.mode, AppMode::Host);
        assert!(!app.to_host_confirm);
        assert_eq!(app.to_host_session_count, 0);
        assert!(app.code.is_empty());
        assert!(app.pairing.is_empty());
        assert_eq!(app.session, SessionState::Idle);
        assert!(app.controller_tabs.is_empty());
        assert!(app.closed_tabs.is_empty());
        assert!(app.clipboard_sync);
        assert!(app.audio_enabled);
        assert_eq!(app.tab_order, [app.active_tab_id]);
    }

    #[test]
    fn closing_to_tray_releases_gpu_context_after_remote_widget_unmounts() {
        use plico_renderer::{FrameSource, GpuContext, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connected,
            remote: RemoteSnapshot {
                phase: RemotePhase::Connected,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = CloseAwareSurfaceSource::new(app, SwitchingRemoteSurface::preview_grid(1));
        let mut text = TextContext::new();
        let owner = std::sync::Arc::new(());
        let window = std::sync::Arc::downgrade(&owner);
        source.set_gpu_context(Some(GpuContext::new("test", owner)));
        source.build_frame(&mut text, 980, 720);
        assert!(source.close_requested());
        source.build_frame(&mut text, 980, 720);
        let target = source
            .inner
            .semantics()
            .node_by_role(SemanticRole::Button, "断开并切换", None)
            .unwrap()
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target }));
        source.build_frame(&mut text, 980, 720);
        assert_eq!(source.inner.view().mode, AppMode::Host);
        assert!(!source.close_requested());
        assert!(window.upgrade().is_some());
        source.set_gpu_context(None);
        assert!(
            window.upgrade().is_none(),
            "the hidden source retained the old window"
        );
    }

    #[test]
    fn closing_an_active_controller_waits_for_confirmation_then_hides_as_host() {
        let mut app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connected,
            remote: RemoteSnapshot {
                phase: RemotePhase::Connected,
                ..Default::default()
            },
            ..Application::default()
        };

        assert!(app.request_close_to_tray());
        assert_eq!(app.mode, AppMode::Controller);
        assert!(app.to_host_confirm);
        assert!(app.close_after_host_switch);
        assert_eq!(app.to_host_session_count, 1);
        assert!(app.pending_host_actions.is_empty());

        app.confirm_switch_to_host();
        assert_eq!(app.mode, AppMode::Host);
        assert!(!app.close_after_host_switch);
        assert!(app.code.is_empty());
        assert_eq!(
            app.pending_host_actions.pop_front(),
            Some(HostAction::Window(WindowCommand::Close))
        );
    }

    #[test]
    fn cancelling_close_keeps_the_controller_session_visible_and_connected() {
        let mut app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connected,
            remote: RemoteSnapshot {
                phase: RemotePhase::Connected,
                ..Default::default()
            },
            ..Application::default()
        };

        assert!(app.request_close_to_tray());
        app.cancel_switch_to_host();

        assert_eq!(app.mode, AppMode::Controller);
        assert_eq!(app.session, SessionState::Connected);
        assert_eq!(app.code, "482913");
        assert!(!app.to_host_confirm);
        assert!(!app.close_after_host_switch);
        assert!(app.pending_host_actions.is_empty());
    }

    #[test]
    fn closing_an_idle_controller_switches_to_host_without_a_prompt() {
        let mut app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            ..Application::default()
        };

        assert!(!app.request_close_to_tray());
        assert_eq!(app.mode, AppMode::Host);
        assert!(!app.to_host_confirm);
        assert!(app.pending_host_actions.is_empty());
    }

    #[test]
    fn host_switch_confirmation_is_modal_and_escape_keeps_the_session() {
        use plico_renderer::{
            FrameSource, KeyEvent, KeyLocation, KeyPhase, Modifiers, SemanticAction, SemanticRole,
            TextContext, UiEvent,
        };

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connected,
            remote: RemoteSnapshot {
                phase: RemotePhase::Connected,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 720, 720);
        let disconnect = source
            .semantics()
            .node_by_role(SemanticRole::Button, "断开并关闭当前会话", None)
            .expect("connected toolbar has a disconnect button")
            .id;

        source.update(|app| {
            app.to_host_session_count = 2;
            app.to_host_confirm = true;
        });
        source.build_frame(&mut text, 720, 720);
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::AlertDialog, "切换为被控端？", None)
                .is_some()
        );
        assert!(!source.handle_semantic_action(SemanticAction::Click { target: disconnect }));

        source.handle_event(UiEvent::Key(KeyEvent {
            phase: KeyPhase::Down,
            key: "Escape".into(),
            code: "Escape".into(),
            key_without_modifiers: "Escape".into(),
            text: None,
            text_with_all_modifiers: None,
            location: KeyLocation::Standard,
            modifiers: Modifiers::empty(),
            repeat: false,
            synthetic: false,
        }));
        source.build_frame(&mut text, 720, 720);
        assert!(!source.view().to_host_confirm);
        assert_eq!(source.view().to_host_session_count, 0);
        assert_eq!(source.view().mode, AppMode::Controller);
        assert_eq!(source.view().session, SessionState::Connected);
        assert_eq!(source.view().code, "482913");
    }

    #[test]
    fn connected_controller_can_reach_host_switch_from_app_menu() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            code: "482913".into(),
            session: SessionState::Connected,
            remote: RemoteSnapshot {
                phase: RemotePhase::Connected,
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 720, 720);
        let settings = source
            .semantics()
            .node_by_role(SemanticRole::Button, "Quick menu", None)
            .expect("connected toolbar exposes settings")
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: settings }));
        source.build_frame(&mut text, 720, 720);
        assert!(source.view().app_menu_open);
        assert!(!source.view().settings_open);

        let shortcuts = source
            .semantics()
            .node_by_role(SemanticRole::Button, "Keyboard shortcuts", None)
            .expect("the app menu exposes the keyboard reference")
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: shortcuts }));
        source.build_frame(&mut text, 720, 720);
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Label, "Ctrl + 1–9", None)
                .is_some()
        );
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Label, "Go to tab 1–9", None)
                .is_some()
        );

        let switch = source
            .semantics()
            .node_by_role(
                SemanticRole::Button,
                "Switch to host; active sessions require confirmation",
                None,
            )
            .expect("the app menu exposes the host switch")
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: switch }));
        source.build_frame(&mut text, 720, 720);
        assert!(!source.view().app_menu_open);
        assert!(source.view().to_host_confirm);
        assert_eq!(source.view().mode, AppMode::Controller);
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::AlertDialog, "Switch to host?", None)
                .is_some()
        );
    }

    #[test]
    fn app_menu_opens_full_settings_and_restores_its_trigger_on_dismiss() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            details: AppDetails {
                lang: Lang::En,
                version: "0.2.3".into(),
                hostname: "studio".into(),
                config_path: Some("/tmp/airhand/config.toml".into()),
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = CloseAwareSurfaceSource::new(app, SwitchingRemoteSurface::preview_grid(1));
        let mut text = TextContext::new();
        source.build_frame(&mut text, 720, 720);

        let gear = source
            .inner
            .semantics()
            .node_by_role(SemanticRole::Button, "Settings", None)
            .unwrap()
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: gear }));
        source.build_frame(&mut text, 720, 720);
        assert!(source.inner.view().settings_open);
        assert!(!source.inner.view().app_menu_open);
        source.inner.update(|app| app.settings_open = false);
        source.build_frame(&mut text, 720, 720);

        let settings = source
            .inner
            .semantics()
            .node_by_role(SemanticRole::Button, "Quick menu", None)
            .unwrap()
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: settings }));
        source.build_frame(&mut text, 720, 720);
        assert!(source.inner.view().app_menu_open);
        assert!(
            source
                .inner
                .semantics()
                .nodes
                .iter()
                .any(|node| { node.label.as_deref() == Some("/tmp/airhand/config.toml") })
        );
        let copy_path = source
            .inner
            .semantics()
            .node_by_role(SemanticRole::Button, "Copy path", None)
            .unwrap()
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: copy_path }));
        source.build_frame(&mut text, 720, 720);
        assert_eq!(
            source.take_effect().map(|e| e.payload),
            Some(EffectPayload::ClipboardWrite {
                text: "/tmp/airhand/config.toml".into()
            })
        );
        assert!(
            source
                .inner
                .semantics()
                .node_by_role(SemanticRole::Button, "Copied", None)
                .is_some()
        );
        source.inner.update(|app| {
            app.config_path_copy_expires_at =
                Some(std::time::Instant::now() - std::time::Duration::from_millis(1));
            assert!(TreeView::poll_updates(app));
        });
        source.build_frame(&mut text, 720, 720);
        assert!(
            source
                .inner
                .semantics()
                .node_by_role(SemanticRole::Button, "Copy path", None)
                .is_some()
        );
        let full = source
            .inner
            .semantics()
            .node_by_role(SemanticRole::Button, "Open full Settings & About", None)
            .unwrap()
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: full }));
        source.build_frame(&mut text, 720, 720);
        assert!(source.inner.view().settings_open);
        assert!(!source.inner.view().app_menu_open);

        source.inner.update(|app| {
            app.settings_open = false;
            app.app_menu_open = true;
        });
        source.build_frame(&mut text, 720, 720);
        let dismiss = source
            .inner
            .semantics()
            .node_by_role(
                SemanticRole::Button,
                "Dismiss settings menu by clicking outside",
                None,
            )
            .unwrap()
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: dismiss }));
        source.build_frame(&mut text, 720, 720);
        let settings = source
            .inner
            .semantics()
            .node_by_role(SemanticRole::Button, "Quick menu", None)
            .unwrap()
            .id;
        assert_eq!(source.inner.semantics().focus, Some(settings));
        source.build_frame(&mut text, 720, 720);
        assert_eq!(
            source.settings_focus_epoch_seen,
            source.inner.view().settings_focus_epoch
        );
        assert_eq!(source.inner.semantics().focus, Some(settings));
    }

    #[test]
    fn relay_status_opens_accessible_details_and_escape_closes_them() {
        use plico_renderer::{
            FrameSource, KeyEvent, KeyLocation, KeyPhase, Modifiers, SemanticAction, SemanticRole,
            TextContext, UiEvent,
        };

        let app = Application {
            mode: AppMode::Controller,
            remote: RemoteSnapshot {
                server_online: true,
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                server: "relay.example.test:4433".into(),
                pinned: true,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 980, 720);

        let trigger_label = "Relay server details: Relay server connected";
        let trigger = source
            .semantics()
            .node_by_role(SemanticRole::Button, trigger_label, None)
            .expect("the title bar exposes relay details as a disclosure")
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: trigger }));
        source.build_frame(&mut text, 980, 720);
        assert!(source.view().server_panel_open);
        assert!(
            source
                .semantics()
                .nodes
                .iter()
                .any(|node| { node.label.as_deref() == Some("relay.example.test:4433") })
        );
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Button, "Close server details", None)
                .is_some()
        );

        let dismiss = source
            .semantics()
            .node_by_role(
                SemanticRole::Button,
                "Dismiss server details by clicking outside",
                None,
            )
            .expect("server details expose a click-away dismissal target")
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: dismiss }));
        source.build_frame(&mut text, 980, 720);
        assert!(!source.view().server_panel_open);

        let trigger = source
            .semantics()
            .node_by_role(SemanticRole::Button, trigger_label, None)
            .unwrap()
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: trigger }));
        source.build_frame(&mut text, 980, 720);
        assert!(source.view().server_panel_open);

        source.handle_event(UiEvent::Key(KeyEvent {
            phase: KeyPhase::Down,
            key: "Escape".into(),
            code: "Escape".into(),
            key_without_modifiers: "Escape".into(),
            text: None,
            text_with_all_modifiers: None,
            location: KeyLocation::Standard,
            modifiers: Modifiers::empty(),
            repeat: false,
            synthetic: false,
        }));
        source.build_frame(&mut text, 980, 720);
        assert!(!source.view().server_panel_open);
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Button, "Close server details", None)
                .is_none()
        );
    }

    #[test]
    fn relay_status_panel_keeps_connection_errors_actionable() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Controller,
            server_panel_open: true,
            remote: RemoteSnapshot {
                server_problem: Some(Problem::CertMismatch),
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                server: "relay.example.test:4433".into(),
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 720, 720);

        assert!(source.semantics().nodes.iter().any(|node| {
            node.label
                .as_deref()
                .is_some_and(|label| label.to_ascii_lowercase().contains("certificate"))
        }));
        let settings = source
            .semantics()
            .node_by_role(SemanticRole::Button, "Open settings", None)
            .expect("server recovery links to the full connection settings")
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: settings }));
        source.build_frame(&mut text, 720, 720);
        assert!(source.view().settings_open);
        assert!(!source.view().server_panel_open);
    }

    #[test]
    fn startup_updates_only_commit_confirmed_platform_results() {
        use airhand_lib::native_frontend::StartupStatus;

        let mut app = Application::default();
        app.host.startup = StartupStatus::Off;
        app.startup_pending = true;
        app.startup_tx.send(Ok(StartupStatus::On)).unwrap();
        assert!(TreeView::poll_updates(&mut app));
        assert_eq!(app.host.startup, StartupStatus::On);
        assert!(!app.startup_pending);
        assert!(app.startup_error.is_none());

        app.startup_pending = true;
        app.startup_tx.send(Err("read-only config".into())).unwrap();
        assert!(TreeView::poll_updates(&mut app));
        assert_eq!(app.host.startup, StartupStatus::On);
        assert_eq!(app.startup_error.as_deref(), Some("read-only config"));
        assert!(!app.startup_pending);
    }

    #[test]
    fn config_path_copy_feedback_uses_the_tauri_timeout() {
        let mut app = Application {
            details: AppDetails {
                config_path: Some("/tmp/airhand/config.toml".into()),
                ..Default::default()
            },
            ..Application::default()
        };

        let started = std::time::Instant::now();
        app.copy_config_path();
        assert_eq!(
            Application::take_host_action(&mut app),
            Some(HostAction::SetClipboard("/tmp/airhand/config.toml".into()))
        );
        assert!(app.config_path_copy_active());
        assert!(
            app.config_path_copy_expires_at
                .is_some_and(|expires_at| expires_at >= started + COPY_FEEDBACK_DURATION)
        );

        app.config_path_copy_expires_at =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(1));
        assert!(TreeView::poll_updates(&mut app));
        assert!(!app.config_path_copy_active());
        assert!(app.config_path_copy_expires_at.is_none());
    }

    #[test]
    fn tray_actions_switch_surfaces_and_use_the_host_action_queue() {
        let mut app = Application::default();
        assert!(app.handle_desktop_event(DesktopEvent::Menu {
            id: "to_controller".into(),
            checked: None,
        }));
        assert_eq!(app.mode, AppMode::Controller);
        assert_eq!(
            Application::take_host_action(&mut app),
            Some(HostAction::Window(WindowCommand::Show))
        );

        app.host.code = Some(42);
        app.host.pairing = Some("706547".into());
        assert!(!app.handle_desktop_event(DesktopEvent::Menu {
            id: "copy_code".into(),
            checked: None,
        }));
        assert_eq!(
            Application::take_host_action(&mut app),
            Some(HostAction::SetClipboard("000042".into()))
        );
        assert!(!app.handle_desktop_event(DesktopEvent::Menu {
            id: "copy_pairing".into(),
            checked: None,
        }));
        assert_eq!(
            Application::take_host_action(&mut app),
            Some(HostAction::SetClipboard("706547".into()))
        );
        assert!(
            app.host_copy_feedback
                .is_some_and(|(kind, _)| kind == HostCopyKind::PairingCode)
        );

        assert!(app.handle_desktop_event(DesktopEvent::Menu {
            id: "new_code".into(),
            checked: None,
        }));
        assert_eq!(app.mode, AppMode::Host);
        assert_eq!(
            Application::take_host_action(&mut app),
            Some(HostAction::Window(WindowCommand::Show))
        );
        assert!(app.pending_host_command.is_none());

        assert!(app.handle_desktop_event(DesktopEvent::TrayUnavailable));
        assert!(!app.tray_available);
    }

    #[test]
    fn destructive_host_commands_explain_their_effect_and_can_be_cancelled() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Host,
            host: HostSnapshot {
                paired: 3,
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();

        source
            .update(|app| app.open_host_command_confirmation(HostDestructiveAction::ForgetPaired));
        source.build_frame(&mut text, 980, 720);
        assert!(
            source
                .semantics()
                .node_by_role(
                    SemanticRole::AlertDialog,
                    "Forget all paired devices?",
                    None,
                )
                .is_some()
        );
        assert!(source.semantics().nodes.iter().any(|node| {
            node.label
                .as_deref()
                .is_some_and(|label| label.contains("Current sessions stay connected"))
        }));
        let cancel = source
            .semantics()
            .node_by_role(SemanticRole::Button, "Cancel", None)
            .expect("destructive confirmation can be cancelled")
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click { target: cancel }));
        source.build_frame(&mut text, 980, 720);
        assert!(source.view().pending_host_command.is_none());
        assert!(!source.view().host_command_confirm);

        source.update(|app| {
            app.open_host_command_confirmation(HostDestructiveAction::NewControlCode)
        });
        source.build_frame(&mut text, 980, 720);
        assert!(
            source
                .semantics()
                .node_by_role(
                    SemanticRole::AlertDialog,
                    "Change this computer's control code?",
                    None,
                )
                .is_some()
        );
        assert!(source.semantics().nodes.iter().any(|node| {
            node.label
                .as_deref()
                .is_some_and(|label| label.contains("all paired devices will be forgotten"))
        }));
    }

    #[test]
    fn host_controller_rows_match_tauri_name_and_safety_fallbacks() {
        assert_eq!(host_controller_name("", Lang::Zh), "未知设备");
        assert_eq!(host_controller_name("   ", Lang::En), "Unknown device");
        assert_eq!(host_controller_name("studio", Lang::En), "studio");
        assert_eq!(host_controller_safety(None, Lang::Zh), None);
        assert_eq!(host_controller_safety(Some("  "), Lang::En), None);
        assert_eq!(
            host_controller_safety(Some("981-561"), Lang::En).as_deref(),
            Some("Safety code 981-561")
        );
    }

    #[test]
    fn host_codes_are_copyable_and_a_locked_pairing_code_is_not_exposed() {
        use plico_renderer::{FrameSource, SemanticAction, SemanticRole, TextContext};

        let app = Application {
            mode: AppMode::Host,
            host: HostSnapshot {
                online: true,
                server: HostServerState::Connected,
                code: Some(582_104),
                pairing: Some("706547".into()),
                ..Default::default()
            },
            details: AppDetails {
                lang: Lang::En,
                ..Default::default()
            },
            ..Application::default()
        };
        let mut source = TreeSource::new(app);
        let mut text = TextContext::new();
        source.build_frame(&mut text, 980, 720);
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Button, "Copy control code", None)
                .is_some()
        );
        let copy_pairing = source
            .semantics()
            .node_by_role(SemanticRole::Button, "Copy pairing code", None)
            .expect("an available pairing code has a distinct copy action")
            .id;
        assert!(source.handle_semantic_action(SemanticAction::Click {
            target: copy_pairing
        }));
        source.build_frame(&mut text, 980, 720);
        assert!(
            source
                .view()
                .host_copy_feedback
                .is_some_and(|(kind, _)| kind == HostCopyKind::PairingCode)
        );

        source.update(|app| app.host.pairing_locked = true);
        source.build_frame(&mut text, 980, 720);
        assert!(
            source
                .semantics()
                .node_by_role(SemanticRole::Button, "Copy pairing code", None)
                .is_none()
        );
        assert!(!source.semantics().nodes.iter().any(|node| {
            node.label
                .as_deref()
                .is_some_and(|label| label.contains("706 547"))
        }));
    }

    #[test]
    fn tray_declaration_has_a_valid_branded_image_and_unique_actions() {
        let options = desktop_options(Lang::Zh);
        assert_eq!(options.image.rgba.len(), 32 * 32 * 4);
        assert!(
            options
                .image
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[3] > 0)
        );
        assert!(options.close_to_tray);
        let (client, extension) = integration(options).unwrap();
        drop((client, extension));
    }

    #[test]
    fn background_activation_stays_hidden_and_normal_second_launch_restores_the_window() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let app_id = format!("app.airhand.plico.test.{}", std::process::id());
        let wakes = std::sync::Arc::new(AtomicUsize::new(0));
        let wake_count = wakes.clone();
        let primary = match SingleInstance::acquire(
            &app_id,
            &AppActivation::default(),
            std::sync::Arc::new(move || {
                wake_count.fetch_add(1, Ordering::Relaxed);
            }),
        )
        .unwrap()
        {
            SingleInstanceOutcome::Primary(primary) => primary,
            SingleInstanceOutcome::Secondary => panic!("test must own its unique instance name"),
        };
        assert!(matches!(
            SingleInstance::acquire(
                &app_id,
                &AppActivation::from_args([BACKGROUND_ARG.into()], None),
                std::sync::Arc::new(|| {}),
            )
            .unwrap(),
            SingleInstanceOutcome::Secondary
        ));
        for _ in 0..100 {
            if wakes.load(Ordering::Relaxed) > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(wakes.load(Ordering::Relaxed) > 0);

        let mut app = Application {
            single_instance: Some(primary),
            ..Application::default()
        };
        assert!(!TreeView::poll_updates(&mut app));
        assert_eq!(Application::take_host_action(&mut app), None);

        assert!(matches!(
            SingleInstance::acquire(
                &app_id,
                &AppActivation::from_args(["--show".into()], None),
                std::sync::Arc::new(|| {}),
            )
            .unwrap(),
            SingleInstanceOutcome::Secondary
        ));
        for _ in 0..100 {
            if wakes.load(Ordering::Relaxed) > 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(wakes.load(Ordering::Relaxed) > 1);
        assert!(TreeView::poll_updates(&mut app));
        assert_eq!(
            Application::take_host_action(&mut app),
            Some(HostAction::Window(WindowCommand::Show))
        );
    }

    #[test]
    fn background_argument_is_exact_and_order_independent() {
        assert!(activation_requests_background(&AppActivation::from_args(
            ["--verbose".into(), BACKGROUND_ARG.into()],
            None,
        )));
        assert!(!activation_requests_background(&AppActivation::from_args(
            ["--background-preview".into()],
            None,
        )));

        let mut app = Application::default();
        apply_initial_activation(
            &mut app,
            &AppActivation::from_args([BACKGROUND_ARG.into()], None),
        );
        assert_eq!(
            Application::take_host_action(&mut app),
            Some(HostAction::Window(WindowCommand::Close))
        );
    }

    #[test]
    fn saved_devices_match_alias_name_and_spaced_code() {
        let mut device = saved_device("482913", "ThinkStation", 10);
        device.alias = Some("工作室主机".into());
        assert!(device_matches(&device, "工作室"));
        assert!(device_matches(&device, "think"));
        assert!(device_matches(&device, "482 9"));
        assert!(!device_matches(&device, "731"));

        device.alias = None;
        device.name.clear();
        assert_eq!(device_title(&device), "482 913");
        assert!(device_matches(&device, "482 9"));
    }

    #[test]
    fn only_identity_failures_request_a_pairing_code() {
        for problem in [
            Problem::HostKeyChanged,
            Problem::PairingRequired,
            Problem::PairingFailed,
            Problem::PairingUnavailable,
        ] {
            assert!(problem_needs_pairing(&problem));
        }
        for problem in [
            Problem::CodeNotFound,
            Problem::RateLimited,
            Problem::HostBusy,
            Problem::PeerIncompatible { peer: 2, ours: 1 },
        ] {
            assert!(!problem_needs_pairing(&problem));
        }
    }

    #[test]
    fn connection_actions_do_not_compete_with_background_recovery() {
        let mut remote = RemoteSnapshot {
            server_online: true,
            phase: RemotePhase::Waiting,
            problem: Some(Problem::HostOffline),
            ..Default::default()
        };
        assert_eq!(
            connect_intent(SessionState::Connecting, &remote),
            ConnectIntent::Busy(BusyReason::Remote)
        );
        remote.phase = RemotePhase::Reconnecting;
        assert_eq!(
            connect_intent(SessionState::Connecting, &remote),
            ConnectIntent::Busy(BusyReason::Reconnecting)
        );
        remote.phase = RemotePhase::Failed;
        remote.problem = Some(Problem::HostKeyChanged);
        assert_eq!(
            connect_intent(SessionState::Idle, &remote),
            ConnectIntent::Pair
        );
        remote.problem = Some(Problem::RateLimited);
        assert_eq!(
            connect_intent(SessionState::Idle, &remote),
            ConnectIntent::Retry
        );
    }

    #[test]
    fn server_failures_wait_without_consuming_session_attempts() {
        let mut app = Application {
            remote: RemoteSnapshot {
                phase: RemotePhase::Reconnecting,
                problem: Some(Problem::ServerLost {
                    detail: "network".into(),
                }),
                retryable: true,
                ..Default::default()
            },
            ..Application::default()
        };
        app.schedule_retry();
        assert_eq!(app.retry_count, 0);
        let delay = app
            .retry_at
            .unwrap()
            .duration_since(std::time::Instant::now());
        assert!(delay <= std::time::Duration::from_secs(5));
        assert!(delay >= std::time::Duration::from_secs(4));

        app.retry_at = None;
        app.remote.problem = Some(Problem::HostUnresponsive);
        app.schedule_retry();
        assert_eq!(app.retry_count, 1);
    }

    #[test]
    fn connection_problems_have_actionable_chinese_copy() {
        assert!(connection_problem_text(&Problem::HostKeyChanged, Lang::Zh).contains("确认"));
        assert!(connection_problem_text(&Problem::PairingFailed, Lang::Zh).contains("核对"));
        assert!(connection_problem_text(&Problem::CodeChanged, Lang::Zh).contains("新的控制码"));
        assert!(connection_problem_text(&Problem::Kicked, Lang::Zh).contains("已作废"));
        assert!(connection_problem_text(&Problem::RateLimited, Lang::Zh).contains("稍后"));
        assert!(connection_problem_text(&Problem::HostKeyChanged, Lang::En).contains("identity"));
        assert!(
            connection_problem_text(&Problem::PairingFailed, Lang::En).contains("pairing code")
        );
        assert!(connection_problem_text(&Problem::Kicked, Lang::En).contains("discarded"));
    }

    #[test]
    fn renaming_only_changes_alias_and_can_restore_host_name() {
        let original = saved_device("482913", "ThinkStation", 10);
        let renamed = renamed_devices(std::slice::from_ref(&original), "482913", "  工作室  ");
        assert_eq!(renamed[0].alias.as_deref(), Some("工作室"));
        assert_eq!(renamed[0].resume, original.resume);
        assert_eq!(renamed[0].host_key, original.host_key);

        let restored = renamed_devices(&renamed, "482913", "ThinkStation");
        assert!(restored[0].alias.is_none());

        let long_name = "工".repeat(250);
        let clipped = renamed_devices(std::slice::from_ref(&original), "482913", &long_name);
        let alias = clipped[0].alias.as_deref().expect("the alias is retained");
        assert_eq!(alias.chars().count(), 200);
        assert_eq!(alias, "工".repeat(200));
    }

    #[test]
    fn device_rename_selects_the_existing_name_for_replacement() {
        use plico_renderer::{FrameSource, TextContext, UiEvent};
        let mut app = Application {
            saved_devices: vec![saved_device("482913", "工作室 Studio", 10)],
            ..Default::default()
        };
        app.begin_device_rename("482913");
        let mut source = CloseAwareSurfaceSource::new(app, SwitchingRemoteSurface::preview_grid(1));
        let mut text = TextContext::new();
        source.build_frame(&mut text, 980, 900);
        assert_eq!(
            source.inner.selected_text().as_deref(),
            Some("工作室 Studio")
        );
        assert!(
            source
                .handle_event(UiEvent::TextInput("Studio".into()))
                .handled
        );
        source.build_frame(&mut text, 980, 900);
        assert_eq!(source.inner.view().device_name_buffer, "Studio");
    }

    #[test]
    fn device_rename_only_blurs_after_the_editor_had_focus() {
        let mut app = Application {
            saved_devices: vec![saved_device("482913", "ThinkStation", 10)],
            ..Application::default()
        };

        app.begin_device_rename("482913");
        assert_eq!(app.device_name_buffer, "ThinkStation");

        // Autofocus is asynchronous: the declaration pass must not commit.
        assert!(!app.device_rename_blurred(false));
        assert!(!app.device_rename_had_focus);

        assert!(!app.device_rename_blurred(true));
        assert!(app.device_rename_had_focus);
        assert!(app.device_rename_blurred(false));
        assert!(!app.device_rename_had_focus);

        // Only one blur is emitted for a focus ownership cycle.
        assert!(!app.device_rename_blurred(false));
    }

    #[test]
    fn undo_restore_deduplicates_and_sorts_by_recent_use() {
        let older = saved_device("482913", "旧设备", 10);
        let newer = saved_device("731205", "新设备", 30);
        let restored = restored_devices(std::slice::from_ref(&newer), &older);
        assert_eq!(
            restored
                .iter()
                .map(|device| device.code.as_str())
                .collect::<Vec<_>>(),
            ["731205", "482913"]
        );

        let replacement = Device {
            last_used: 40,
            ..older
        };
        let restored = restored_devices(&restored, &replacement);
        assert_eq!(
            restored
                .iter()
                .map(|device| device.code.as_str())
                .collect::<Vec<_>>(),
            ["482913", "731205"]
        );
        assert_eq!(restored.len(), 2);
    }

    #[test]
    fn removed_device_undo_expires_after_deadline() {
        let mut app = Application {
            removed_device: Some(RemovedDevice {
                device: saved_device("482913", "ThinkStation", 10),
                expires_at: std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_secs(1))
                    .unwrap(),
            }),
            ..Application::default()
        };
        assert!(TreeView::poll_updates(&mut app));
        assert!(app.removed_device.is_none());
    }

    #[test]
    #[ignore = "writes config.toml; run with an isolated XDG_CONFIG_HOME"]
    fn saved_device_changes_round_trip_through_airhand_config() {
        assert!(std::env::var_os("XDG_CONFIG_HOME").is_some());
        let mut original = saved_device("482913", "ThinkStation", 1_700_000_000_000);
        original.server = airhand_lib::native_frontend::app_info().server;
        original.clipboard_sync = false;
        original.audio_enabled = false;
        original.mic_enabled = true;
        original.av_sync_enabled = true;
        original.view_original = true;
        airhand_lib::native_frontend::save_devices(vec![original.clone()]).unwrap();
        assert_eq!(
            airhand_lib::native_frontend::load_devices(),
            std::slice::from_ref(&original)
        );

        let renamed = renamed_devices(std::slice::from_ref(&original), "482913", "工作室");
        airhand_lib::native_frontend::save_devices(renamed.clone()).unwrap();
        assert_eq!(airhand_lib::native_frontend::load_devices(), renamed);

        airhand_lib::native_frontend::save_devices(Vec::new()).unwrap();
        assert!(airhand_lib::native_frontend::load_devices().is_empty());

        let restored = restored_devices(&[], &original);
        airhand_lib::native_frontend::save_devices(restored.clone()).unwrap();
        assert_eq!(airhand_lib::native_frontend::load_devices(), restored);
    }
}
