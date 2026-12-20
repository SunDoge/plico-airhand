use std::{
    collections::BTreeSet,
    sync::{
        Arc, Condvar, LazyLock, Mutex, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use airhand_link::{
    Problem, ServerState,
    controller::{
        Command, ConnectOptions, ControllerService, Frontend, NoticeView, SessionEvent, SessionUi,
        UiClosed,
    },
    net::LinkConfig,
};
use airhand_proto::{
    media::{self, Kind, VideoHeader},
    session::{
        CURSOR_SLOTS, Codec, CursorShape, DisplayInfo, InputEvent, MicState, MouseButton, Platform,
        QualitySettings, SystemAction,
    },
    signal::ResumeToken,
};
#[cfg(all(target_os = "linux", feature = "gpu-video"))]
use plico_live_mpv::{
    GpuPlayer, GpuVideoSurface, LiveFormat, LiveStream, PlayerOptions, PushResult,
};
use plico_renderer::{
    GpuContext, PaintContext, PointerButton, PointerPhase, UiEvent, WakeCallback, Widget,
    WidgetChanges, WidgetEventResult, WidgetGeometry, WidgetRasterImage, shader::ShaderEffectId,
    shader::ShaderEffectSource,
};

use crate::audio::{AudioBackend, AudioSink};
use crate::avsync::AvSync;
use crate::i18n::{self, Lang};
use crate::microphone::{MicrophoneBackend, MicrophoneSink};
use crate::native_cursor::CursorVisibilityControl;
use crate::video_decoder::{VideoDecoder, best_codec, supported_codecs};

// This frontend requests one display at a time, occupying v10 stream zero.
const DESKTOP_STREAM: u8 = 0;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RemoteSnapshot {
    pub server_online: bool,
    pub server_problem: Option<Problem>,
    pub phase: RemotePhase,
    pub host_name: String,
    pub host_os: String,
    pub host_version: String,
    pub host_codecs: Vec<Codec>,
    pub unusable_codecs: Vec<Codec>,
    pub safety: String,
    pub status: String,
    pub problem: Option<Problem>,
    pub codec: String,
    pub encoder_codec: Option<Codec>,
    pub encoder_hardware: Option<bool>,
    pub encoder_width: u32,
    pub encoder_height: u32,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub kbps: f32,
    pub rtt_ms: Option<f32>,
    pub direct: bool,
    pub frames: u64,
    pub displays: Vec<DisplayInfo>,
    pub current_display: u8,
    pub platform: Option<Platform>,
    pub actions: Vec<SystemAction>,
    pub resume: Option<ResumeToken>,
    pub host_key: Option<String>,
    pub clipboard_sync: bool,
    pub audio_enabled: bool,
    pub audio_error: Option<String>,
    pub remote_audio_error: Option<String>,
    pub mic_state: Option<MicState>,
    pub mic_detail: Option<String>,
    pub mic_enabled: bool,
    pub mic_error: Option<String>,
    pub notice: Option<RemoteNoticeState>,
    pub audio_packets: u64,
    pub audio_played_frames: u64,
    pub audio_target_ms: u32,
    pub av_sync_enabled: bool,
    pub av_skew_ms: Option<f32>,
    pub av_video_delay_ms: f32,
    pub av_extra_audio_ms: u32,
    pub retryable: bool,
    pub retry_signal: u64,
    pub target_code: Option<u32>,
    pub quality: QualitySettings,
    pub cursor: RemoteCursorSnapshot,
    pub mouse_locked: bool,
    /// Native pointer button bitset currently held over the remote surface.
    /// The controller chrome uses this to avoid opening while a remote drag
    /// crosses the immersive top edge.
    pub pointer_buttons: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteCursorSnapshot {
    pub visible: bool,
    pub in_frame: bool,
    pub slot: Option<u8>,
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
}

impl Default for RemoteCursorSnapshot {
    fn default() -> Self {
        Self {
            visible: true,
            in_frame: false,
            slot: None,
            width: 0,
            height: 0,
            hot_x: 0,
            hot_y: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteNoticeState {
    NoDisplays,
    Wayland,
    WaylandPermission,
    CaptureFailed(String),
    AudioFailed(String),
    MissingPermissions {
        screen: bool,
        input: bool,
    },
    AndroidNoInput,
    CodecFallback {
        from: Codec,
        to: Codec,
        detail: String,
    },
    VideoDecodeFailed {
        codec: Codec,
        detail: String,
    },
}

impl RemoteNoticeState {
    pub fn text(&self, lang: Lang) -> String {
        match self {
            Self::NoDisplays => tr!(lang, "对方电脑没有可采集的显示器", "The remote computer has no display to capture").into(),
            Self::Wayland => tr!(lang,
                "对方电脑无法共享 Wayland 桌面。请在被控端检查桌面门户、PipeWire 和 GStreamer 的 pipewiresrc 插件，再重新连接",
                "The remote computer could not share its Wayland desktop. Check the desktop portal, PipeWire and the GStreamer pipewiresrc plugin on the host, then reconnect."
            ).into(),
            Self::WaylandPermission => tr!(lang,
                "请在被控端本机解锁 Wayland 桌面，再重新连接。如果系统弹出授权窗口，请选择显示器并允许共享与控制",
                "Unlock the remote Wayland desktop locally and reconnect. If a system dialog appears, select a display and allow sharing and control"
            ).into(),
            Self::CaptureFailed(detail) => tr!(lang,
                format!("对方电脑的屏幕采集失败，正在重试：{detail}"),
                format!("Screen capture failed on the remote computer; retrying: {}", i18n::runtime_text(lang, detail))
            ),
            Self::AudioFailed(detail) => tr!(lang,
                format!("对方电脑无法采集声音，正在重试：{detail}"),
                format!("The remote computer can't capture sound; retrying: {}", i18n::runtime_text(lang, detail))
            ),
            Self::MissingPermissions {
                screen: true,
                input: true,
            } => tr!(lang,
                "对方 Mac 未允许“屏幕与系统录音”和“辅助功能”：看不到画面、听不到声音，也不能操作。请在对方的“系统设置 → 隐私与安全性”中允许后重新打开 Airhand",
                "The remote Mac hasn't allowed Screen & System Audio Recording and Accessibility, so there is no picture or sound and it can't be controlled. Allow both in System Settings → Privacy & Security, then reopen Airhand"
            ).into(),
            Self::MissingPermissions {
                screen: false,
                input: true,
            } => tr!(lang,
                "对方 Mac 未允许“辅助功能”，不能操作键盘和鼠标。请在“系统设置 → 隐私与安全性 → 辅助功能”中允许 Airhand",
                "The remote Mac hasn't allowed Accessibility, so its keyboard and mouse can't be controlled. Allow Airhand in System Settings → Privacy & Security → Accessibility"
            ).into(),
            Self::MissingPermissions {
                screen: true,
                input: false,
            } => tr!(lang,
                "对方 Mac 未允许“屏幕与系统录音”，看不到画面也听不到声音。请在“系统设置 → 隐私与安全性 → 屏幕与系统录音”中允许后重新打开 Airhand",
                "The remote Mac hasn't allowed Screen & System Audio Recording, so there is no picture or sound. Allow Airhand in System Settings → Privacy & Security → Screen & System Audio Recording, then reopen Airhand"
            ).into(),
            Self::MissingPermissions {
                screen: false,
                input: false,
            } => String::new(),
            Self::AndroidNoInput => tr!(lang,
                "对方手机未开启 Airhand 的“远程操作”（无障碍服务），当前只能观看。请让手机主人在“共享本机”页开启",
                "Remote control is off on the remote phone, so you can watch but not control it. The phone's owner can turn it on in Airhand → Share screen"
            ).into(),
            Self::CodecFallback { from, to, detail } => tr!(lang,
                format!("本机无法继续解码 {from:?}，已自动切换到 {to:?}：{detail}"),
                format!("This computer could not continue decoding {from:?}; switched automatically to {to:?}: {}", i18n::runtime_text(lang, detail))
            ),
            Self::VideoDecodeFailed { codec, detail } => tr!(lang,
                format!("本机无法解码 {codec:?} 画面：{detail}"),
                format!("This computer could not decode the {codec:?} video: {}", i18n::runtime_text(lang, detail))
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RemotePhase {
    #[default]
    Idle,
    Connecting,
    AwaitingApproval,
    Connected,
    Reconnecting,
    Waiting,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewMode {
    #[default]
    Fit,
    Original,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EnhanceLevel {
    #[default]
    Off,
    Low,
    Medium,
    High,
}

impl EnhanceLevel {
    pub const ALL: [Self; 4] = [Self::Off, Self::Low, Self::Medium, Self::High];

    pub fn parse(value: &str) -> Self {
        match value {
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            _ => Self::Off,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    pub fn label(self, lang: Lang) -> &'static str {
        match self {
            Self::Off => tr!(lang, "关闭", "Off"),
            Self::Low => tr!(lang, "低", "Low"),
            Self::Medium => tr!(lang, "中", "Medium"),
            Self::High => tr!(lang, "高", "High"),
        }
    }

    const fn peak(self) -> f32 {
        match self {
            Self::Off => 0.,
            Self::Low => -0.06,
            Self::Medium => -0.10,
            Self::High => -0.14,
        }
    }
}

pub struct RemoteConnectOptions {
    pub pairing: Option<String>,
    pub settings: QualitySettings,
    pub resume: Option<ResumeToken>,
    pub host_key: Option<String>,
    pub known_host_name: String,
    pub known_host_os: String,
    pub clipboard_sync: bool,
    pub audio_enabled: bool,
    pub mic_enabled: bool,
    pub av_sync_enabled: bool,
}

// A packet acknowledged by the transport may still be dropped by the decoder
// queue. Track actual presentation independently of the network frame count.
#[derive(Default)]
enum FirstImage {
    #[default]
    Pending,
    Waiting {
        start: Instant,
        next: Instant,
        retries: usize,
    },
    Ready,
}

impl FirstImage {
    fn encoder_started(&mut self, now: Instant) {
        if matches!(self, Self::Pending) {
            *self = Self::Waiting {
                start: now,
                next: now + Duration::from_secs(2),
                retries: 0,
            };
        }
    }

    fn retry_due(&mut self, now: Instant) -> bool {
        let Self::Waiting { next, retries, .. } = self else {
            return false;
        };
        if now < *next || *retries >= 3 {
            return false;
        }
        *retries += 1;
        *next = now + Duration::from_secs(2 << *retries);
        true
    }
}

struct Shared {
    first_image: FirstImage,
    frame: Option<WidgetRasterImage>,
    cursor_image: Option<WidgetRasterImage>,
    revision: u64,
    snapshot: RemoteSnapshot,
    wake: WakeCallback,
    cursor_slots: Vec<Option<CursorShape>>,
    view_mode: ViewMode,
    enhance: EnhanceLevel,
    local_cursor: bool,
}

impl Shared {
    fn mutate(&mut self, f: impl FnOnce(&mut RemoteSnapshot)) -> WakeCallback {
        f(&mut self.snapshot);
        self.revision = self.revision.wrapping_add(1);
        self.wake.clone()
    }
}

struct SessionState {
    sid: AtomicU32,
    last_seq: AtomicU32,
    generation: AtomicU64,
    audio_packets: AtomicU64,
    connected_once: AtomicBool,
    visible: AtomicBool,
    window_hidden: Arc<AtomicBool>,
    foreground: AtomicBool,
    grid: AtomicBool,
    view_limit: AtomicU32,
}

#[cfg(all(target_os = "linux", feature = "gpu-video"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GpuVideoConfig {
    format: LiveFormat,
    width: u32,
    height: u32,
}

#[cfg(all(target_os = "linux", feature = "gpu-video"))]
impl GpuVideoConfig {
    fn for_encoder(codec: Codec, width: u32, height: u32) -> Option<Self> {
        let format = match codec {
            Codec::H264 => LiveFormat::H264,
            Codec::H265 => LiveFormat::Hevc,
            // AV1 temporal units must reach a packet decoder directly. The
            // live libmpv demuxer can keep waiting for more bytes on idle screens.
            _ => return None,
        };
        Some(Self {
            format,
            width,
            height,
        })
    }
}

#[cfg(all(target_os = "linux", feature = "gpu-video"))]
struct GpuVideoState {
    desired: Option<GpuVideoConfig>,
    stream: Option<(u64, GpuVideoConfig, Arc<LiveStream>)>,
    failed: Option<GpuVideoConfig>,
}

#[cfg(all(target_os = "linux", feature = "gpu-video"))]
struct GpuVideoControl {
    state: Mutex<GpuVideoState>,
    next_owner: AtomicU64,
    keyframe_pending: AtomicBool,
}

#[cfg(all(target_os = "linux", feature = "gpu-video"))]
impl GpuVideoControl {
    fn new() -> Self {
        Self {
            state: Mutex::new(GpuVideoState {
                desired: None,
                stream: None,
                failed: None,
            }),
            next_owner: AtomicU64::new(1),
            keyframe_pending: AtomicBool::new(false),
        }
    }

    fn update(&self, config: GpuVideoConfig) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.desired == Some(config) {
            return false;
        }
        if let Some((_, _, stream)) = state.stream.take() {
            stream.reset();
        }
        state.desired = Some(config);
        state.failed = None;
        self.keyframe_pending.store(false, Ordering::Release);
        true
    }

    fn desired(&self) -> Option<GpuVideoConfig> {
        self.state.lock().unwrap().desired
    }

    fn is_failed(&self, config: GpuVideoConfig) -> bool {
        self.state.lock().unwrap().failed == Some(config)
    }

    fn mark_failed(&self, config: GpuVideoConfig) {
        let mut state = self.state.lock().unwrap();
        if state.desired == Some(config) {
            state.failed = Some(config);
        }
    }

    fn install(&self, config: GpuVideoConfig, stream: Arc<LiveStream>) -> u64 {
        let owner = self.next_owner.fetch_add(1, Ordering::Relaxed);
        let mut state = self.state.lock().unwrap();
        if let Some((_, _, previous)) = state.stream.replace((owner, config, stream)) {
            previous.reset();
        }
        self.keyframe_pending.store(false, Ordering::Release);
        owner
    }

    fn release(&self, owner: u64, failed: bool) {
        let mut state = self.state.lock().unwrap();
        if state.stream.as_ref().map(|entry| entry.0) != Some(owner) {
            return;
        }
        let (_, config, stream) = state.stream.take().unwrap();
        stream.reset();
        if failed {
            state.failed = Some(config);
        }
        self.keyframe_pending.store(false, Ordering::Release);
    }

    fn is_owner(&self, owner: u64) -> bool {
        self.state
            .lock()
            .unwrap()
            .stream
            .as_ref()
            .map(|entry| entry.0)
            == Some(owner)
    }

    fn reset(&self) {
        let mut state = self.state.lock().unwrap();
        if let Some((_, _, stream)) = state.stream.take() {
            stream.reset();
        }
        state.desired = None;
        state.failed = None;
        self.keyframe_pending.store(false, Ordering::Release);
    }

    fn suspend(&self) {
        let mut state = self.state.lock().unwrap();
        if let Some((_, _, stream)) = state.stream.take() {
            stream.reset();
        }
        self.keyframe_pending.store(false, Ordering::Release);
    }

    fn push(&self, payload: &[u8], keyframe: bool) -> GpuPacketRoute {
        let current = self.state.lock().unwrap().stream.clone();
        let Some((owner, _, stream)) = current else {
            return GpuPacketRoute::Cpu;
        };
        match stream.push(payload.to_vec(), keyframe) {
            PushResult::Queued => {
                if keyframe {
                    self.keyframe_pending.store(false, Ordering::Release);
                }
                GpuPacketRoute::Gpu
            }
            PushResult::AwaitingKeyframe => GpuPacketRoute::RequestKeyframe,
            PushResult::Closed => {
                self.release(owner, true);
                if keyframe {
                    GpuPacketRoute::Cpu
                } else {
                    GpuPacketRoute::RequestKeyframe
                }
            }
        }
    }

    fn should_request_keyframe(&self) -> bool {
        !self.keyframe_pending.swap(true, Ordering::AcqRel)
    }
}

#[cfg(all(target_os = "linux", feature = "gpu-video"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GpuPacketRoute {
    Cpu,
    Gpu,
    RequestKeyframe,
}

const BACKGROUND_FPS: u8 = 5;
const MIN_BACKGROUND_BITRATE_KBPS: u32 = 100;
const VIEW_LIMIT_DELAY: Duration = Duration::from_millis(400);
const MIN_VIEW_SHORT: u16 = 360;
const FIT_SNAP: f32 = 1.04;

fn effective_settings(
    mut settings: QualitySettings,
    visible: bool,
    view_limit: u16,
    paused: bool,
) -> QualitySettings {
    settings.video_paused = paused;
    if (!visible || paused) && settings.fps > BACKGROUND_FPS {
        // Preserve the bytes per frame when throttling a background session.
        let fps = u64::from(settings.fps);
        let bitrate = u64::from(settings.bitrate_kbps) * u64::from(BACKGROUND_FPS);
        settings.bitrate_kbps = ((bitrate + fps / 2) / fps) as u32;
        settings.bitrate_kbps = settings.bitrate_kbps.max(MIN_BACKGROUND_BITRATE_KBPS);
        settings.fps = BACKGROUND_FPS;
    }
    if view_limit != 0 && (settings.max_short == 0 || view_limit < settings.max_short) {
        settings.max_short = view_limit;
    }
    settings
}

fn view_max_short(screen: [u32; 2], viewport: [f32; 2], device_scale: f64) -> u16 {
    let [width, height] = screen;
    let scale = if device_scale.is_finite() && device_scale > 0. {
        device_scale as f32
    } else {
        1.
    };
    let [viewport_width, viewport_height] = [viewport[0] * scale, viewport[1] * scale];
    if width == 0
        || height == 0
        || viewport_width <= 0.
        || viewport_height <= 0.
        || !viewport_width.is_finite()
        || !viewport_height.is_finite()
    {
        return 0;
    }
    let fit = (viewport_width / width as f32).min(viewport_height / height as f32);
    if fit >= 1. {
        return 0;
    }
    ((width.min(height) as f32 * fit + 1e-6).floor() as u32)
        .clamp(u32::from(MIN_VIEW_SHORT), u32::from(u16::MAX)) as u16
}

fn current_display_size(snapshot: &RemoteSnapshot) -> Option<[u32; 2]> {
    snapshot
        .displays
        .iter()
        .find(|display| display.index == snapshot.current_display)
        .or_else(|| snapshot.displays.get(usize::from(snapshot.current_display)))
        .map(|display| [display.width, display.height])
}

enum ViewLimitCommand {
    Request(u16),
    Stop,
}

#[derive(Clone, Default)]
struct ViewLimitSink {
    tx: Option<mpsc::Sender<ViewLimitCommand>>,
}

impl ViewLimitSink {
    fn request(&self, limit: u16) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(ViewLimitCommand::Request(limit));
        }
    }
}

struct ViewLimitBackend {
    sink: ViewLimitSink,
    worker: Option<thread::JoinHandle<()>>,
}

impl ViewLimitBackend {
    fn new(
        service: Weak<ControllerService>,
        session: Arc<SessionState>,
        settings: Arc<Mutex<QualitySettings>>,
    ) -> anyhow::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("airhand-view-limit".into())
            .spawn(move || {
                while let Ok(command) = rx.recv() {
                    let ViewLimitCommand::Request(mut limit) = command else {
                        break;
                    };
                    loop {
                        match rx.recv_timeout(VIEW_LIMIT_DELAY) {
                            Ok(ViewLimitCommand::Request(next)) => limit = next,
                            Ok(ViewLimitCommand::Stop) => return,
                            Err(mpsc::RecvTimeoutError::Timeout) => break,
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    }
                    if session.view_limit.swap(u32::from(limit), Ordering::AcqRel)
                        == u32::from(limit)
                    {
                        continue;
                    }
                    let sid = session.sid.load(Ordering::Acquire);
                    if sid == 0 {
                        continue;
                    }
                    let Some(service) = service.upgrade() else {
                        return;
                    };
                    let settings = effective_settings(
                        *settings.lock().unwrap(),
                        session.visible.load(Ordering::Acquire),
                        limit,
                        session.window_hidden.load(Ordering::Acquire),
                    );
                    let _ = service.command(Command::Settings { sid, settings });
                }
            })?;
        Ok(Self {
            sink: ViewLimitSink { tx: Some(tx) },
            worker: Some(worker),
        })
    }

    fn sink(&self) -> ViewLimitSink {
        self.sink.clone()
    }

    fn stop(&mut self) {
        if let Some(tx) = &self.sink.tx {
            let _ = tx.send(ViewLimitCommand::Stop);
        }
        self.sink.tx = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for ViewLimitBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

fn reset_disconnected(shared: &mut Shared, quality: QualitySettings) -> WakeCallback {
    shared.frame = None;
    shared.cursor_image = None;
    shared.cursor_slots.fill(None);
    shared.mutate(|snapshot| {
        let server_online = snapshot.server_online;
        let server_problem = snapshot.server_problem.clone();
        let unusable_codecs = snapshot.unusable_codecs.clone();
        *snapshot = RemoteSnapshot {
            server_online,
            server_problem,
            unusable_codecs,
            phase: RemotePhase::Idle,
            quality,
            ..Default::default()
        };
    })
}

struct ConnectingState {
    target_code: Option<u32>,
    quality: QualitySettings,
    resume: Option<ResumeToken>,
    host_key: Option<String>,
    known_host_name: String,
    known_host_os: String,
    clipboard_sync: bool,
    audio_enabled: bool,
    mic_enabled: bool,
    av_sync_enabled: bool,
}

fn prepare_connecting(shared: &mut Shared, next: ConnectingState) -> WakeCallback {
    shared.first_image = FirstImage::Pending;
    let preserve_workspace = !shared.snapshot.host_name.trim().is_empty();
    if !preserve_workspace {
        shared.frame = None;
        shared.cursor_image = None;
        shared.cursor_slots.fill(None);
    }
    shared.mutate(|snapshot| {
        if preserve_workspace {
            snapshot.phase = RemotePhase::Connecting;
            snapshot.status = "正在重新建立端到端会话".into();
            snapshot.retryable = false;
            snapshot.target_code = next.target_code;
            snapshot.quality = next.quality;
            snapshot.resume = next.resume;
            snapshot.host_key = next.host_key;
            snapshot.clipboard_sync = next.clipboard_sync;
            snapshot.audio_enabled = next.audio_enabled;
            snapshot.mic_enabled = next.mic_enabled;
            snapshot.av_sync_enabled = next.av_sync_enabled;
        } else {
            let server_online = snapshot.server_online;
            let server_problem = snapshot.server_problem.clone();
            let unusable_codecs = snapshot.unusable_codecs.clone();
            *snapshot = RemoteSnapshot {
                server_online,
                server_problem,
                unusable_codecs,
                phase: RemotePhase::Connecting,
                status: "正在建立端到端会话".into(),
                target_code: next.target_code,
                quality: next.quality,
                resume: next.resume,
                host_key: next.host_key,
                host_name: next.known_host_name,
                host_os: next.known_host_os,
                clipboard_sync: next.clipboard_sync,
                audio_enabled: next.audio_enabled,
                mic_enabled: next.mic_enabled,
                av_sync_enabled: next.av_sync_enabled,
                ..Default::default()
            };
        }
    })
}

const ENHANCE_WGSL: &str = r#"
fn source_at(pixel: vec2f, source_size: vec2f, surface_size: vec2f) -> vec3f {
    let point = clamp(pixel, vec2f(0.5), source_size - vec2f(0.5));
    let source_origin = plico.values[2].xy;
    return plico_backdrop_at((source_origin + point) / surface_size).rgb;
}

fn catmull_rom(position: vec2f, source_size: vec2f, surface_size: vec2f) -> vec3f {
    let t1 = floor(position - vec2f(0.5)) + vec2f(0.5);
    let f = position - t1;
    let w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
    let w1 = vec2f(1.0) + f * f * (-2.5 + 1.5 * f);
    let w2 = f * (0.5 + f * (2.0 - 1.5 * f));
    let w3 = f * f * (-0.5 + 0.5 * f);
    let w12 = w1 + w2;
    let t0 = t1 - vec2f(1.0);
    let t3 = t1 + vec2f(2.0);
    let t12 = t1 + w2 / w12;
    var color =
        (source_at(vec2f(t0.x, t0.y), source_size, surface_size) * w0.x
            + source_at(vec2f(t12.x, t0.y), source_size, surface_size) * w12.x
            + source_at(vec2f(t3.x, t0.y), source_size, surface_size) * w3.x) * w0.y
        + (source_at(vec2f(t0.x, t12.y), source_size, surface_size) * w0.x
            + source_at(vec2f(t12.x, t12.y), source_size, surface_size) * w12.x
            + source_at(vec2f(t3.x, t12.y), source_size, surface_size) * w3.x) * w12.y
        + (source_at(vec2f(t0.x, t3.y), source_size, surface_size) * w0.x
            + source_at(vec2f(t12.x, t3.y), source_size, surface_size) * w12.x
            + source_at(vec2f(t3.x, t3.y), source_size, surface_size) * w3.x) * w3.y;

    let base = floor(t1) + vec2f(0.5);
    let a = source_at(base, source_size, surface_size);
    let b = source_at(base + vec2f(1.0, 0.0), source_size, surface_size);
    let d = source_at(base + vec2f(0.0, 1.0), source_size, surface_size);
    let e = source_at(base + vec2f(1.0, 1.0), source_size, surface_size);
    return clamp(color, min(min(a, b), min(d, e)), max(max(a, b), max(d, e)));
}

fn luma(color: vec3f) -> f32 {
    return dot(color, vec3f(0.2126, 0.7152, 0.0722));
}

fn plico_effect(uv: vec2f) -> vec4f {
    let source_size = plico.values[0].yz;
    let peak = plico.values[0].x;
    let output_rect = plico.values[1];
    if (uv.x < output_rect.x || uv.y < output_rect.y
        || uv.x > output_rect.x + output_rect.z || uv.y > output_rect.y + output_rect.w) {
        return vec4f(0.0);
    }

    let surface_size = max(plico.resolution_time_scale.xy, vec2f(1.0));
    let position = (uv - output_rect.xy) / output_rect.zw * source_size;
    let center = catmull_rom(position, source_size, surface_size);
    let step = source_size / max(output_rect.zw * surface_size, vec2f(1.0));
    let a = luma(source_at(position + step * vec2f(-1.0, -1.0), source_size, surface_size));
    let b = luma(source_at(position + step * vec2f(0.0, -1.0), source_size, surface_size));
    let c = luma(source_at(position + step * vec2f(1.0, -1.0), source_size, surface_size));
    let d = luma(source_at(position + step * vec2f(-1.0, 0.0), source_size, surface_size));
    let e = luma(center);
    let f = luma(source_at(position + step * vec2f(1.0, 0.0), source_size, surface_size));
    let g = luma(source_at(position + step * vec2f(-1.0, 1.0), source_size, surface_size));
    let h = luma(source_at(position + step * vec2f(0.0, 1.0), source_size, surface_size));
    let i = luma(source_at(position + step * vec2f(1.0, 1.0), source_size, surface_size));
    var minimum = min(min(min(d, e), min(f, b)), h);
    minimum += min(minimum, min(min(a, c), min(g, i)));
    var maximum = max(max(max(d, e), max(f, b)), h);
    maximum += max(maximum, max(max(a, c), max(g, i)));
    let amplitude = sqrt(clamp(min(minimum, 2.0 - maximum) / max(maximum, 0.00001), 0.0, 1.0));
    let weight = amplitude * peak;
    let sharpened_luma = (e + weight * (b + d + f + h)) / (1.0 + 4.0 * weight);
    return vec4f(clamp(center + vec3f(sharpened_luma - e), vec3f(0.0), vec3f(1.0)), 1.0);
}
"#;

fn enhancement_shader() -> Option<ShaderEffectSource> {
    static SOURCE: LazyLock<Result<ShaderEffectSource, String>> =
        LazyLock::new(|| ShaderEffectSource::with_backdrop(ENHANCE_WGSL, true));
    SOURCE.as_ref().ok().cloned()
}

#[derive(Clone, Debug, PartialEq)]
struct EnhancementPlan {
    source_rect: [f64; 4],
    values: Arc<[f32]>,
}

fn enhancement_plan(
    level: EnhanceLevel,
    source: [u32; 2],
    target: [f32; 4],
    viewport: [f32; 2],
    device_scale: f64,
) -> Option<EnhancementPlan> {
    let [source_width, source_height] = source;
    let [left, top, target_width, target_height] = target;
    let [viewport_width, viewport_height] = viewport;
    if level == EnhanceLevel::Off
        || source_width == 0
        || source_height == 0
        || target_width <= 0.
        || target_height <= 0.
        || viewport_width <= 0.
        || viewport_height <= 0.
        || !device_scale.is_finite()
        || device_scale <= 0.
    {
        return None;
    }
    let source_logical = [
        f64::from(source_width) / device_scale,
        f64::from(source_height) / device_scale,
    ];
    let target_physical = [
        f64::from(target_width) * device_scale,
        f64::from(target_height) * device_scale,
    ];
    // 与 Tauri 一样只增强 1:1 或放大的画面。源图先以物理 1:1 放在目标区域
    // 左上角，shader 再完全覆盖它；放不进 surface 时回退普通绘制，避免裁源。
    if target_physical[0] + 0.5 < f64::from(source_width)
        || target_physical[1] + 0.5 < f64::from(source_height)
        || left < 0.
        || top < 0.
        || f64::from(left) + source_logical[0] > f64::from(viewport_width) + 0.5
        || f64::from(top) + source_logical[1] > f64::from(viewport_height) + 0.5
    {
        return None;
    }
    Some(EnhancementPlan {
        source_rect: [
            f64::from(left),
            f64::from(top),
            source_logical[0],
            source_logical[1],
        ],
        values: vec![
            level.peak(),
            source_width as f32,
            source_height as f32,
            0.,
            left / viewport_width,
            top / viewport_height,
            target_width / viewport_width,
            target_height / viewport_height,
            left * device_scale as f32,
            top * device_scale as f32,
            0.,
            0.,
        ]
        .into(),
    })
}

enum DecodeCommand {
    Reset,
    Frame {
        packet: Vec<u8>,
        arrived: Instant,
        generation: u64,
    },
    Stop,
}

struct Presentation {
    image: WidgetRasterImage,
    width: u32,
    height: u32,
    due: Instant,
    generation: u64,
    sync: crate::avsync::AvSyncStats,
}

struct PresentationState {
    pending: plico_video::LiveFrameQueue<Presentation>,
    stop: bool,
}

impl Default for PresentationState {
    fn default() -> Self {
        Self {
            // Four decoded RGBA frames already cost ~32 MiB at 1080p.
            pending: plico_video::LiveFrameQueue::new(4),
            stop: false,
        }
    }
}

#[derive(Default)]
struct Presenter {
    state: Mutex<PresentationState>,
    changed: Condvar,
}

impl Presenter {
    fn push(&self, presentation: Presentation) {
        let mut state = self.state.lock().unwrap();
        let before = state.pending.next_deadline();
        state.pending.push(presentation.due, presentation);
        if state.pending.next_deadline() == before {
            return;
        }
        drop(state);
        self.changed.notify_one();
    }

    fn clear(&self) {
        self.state.lock().unwrap().pending.clear();
        self.changed.notify_one();
    }

    fn stop(&self) {
        self.state.lock().unwrap().stop = true;
        self.changed.notify_one();
    }
}

pub struct RemoteBackend {
    // The service must be dropped before the runtime that owns its tasks.
    service: Arc<ControllerService>,
    runtime: Arc<tokio::runtime::Runtime>,
    shared: Arc<Mutex<Shared>>,
    session: Arc<SessionState>,
    decoder: mpsc::SyncSender<DecodeCommand>,
    worker: Option<thread::JoinHandle<()>>,
    presenter: Arc<Presenter>,
    presenter_worker: Option<thread::JoinHandle<()>>,
    audio: AudioBackend,
    av_sync: Arc<AvSync>,
    microphone: MicrophoneBackend,
    settings: Arc<Mutex<QualitySettings>>,
    failed_codecs: Arc<Mutex<Vec<Codec>>>,
    view_limit: ViewLimitBackend,
    cursor_visibility: CursorVisibilityControl,
    #[cfg(all(target_os = "linux", feature = "gpu-video"))]
    gpu_video: Arc<GpuVideoControl>,
}

/// 一个控制端进程只维护一条到信令服务器的连接；每个标签页在它上面建立独立会话。
#[derive(Clone)]
pub struct ControllerHub {
    window_hidden: Arc<AtomicBool>,
    service: Arc<ControllerService>,
    runtime: Arc<tokio::runtime::Runtime>,
    sessions: Arc<Mutex<Vec<Weak<Mutex<Shared>>>>>,
    server: Arc<Mutex<ServerState>>,
    failed_codecs: Arc<Mutex<Vec<Codec>>>,
    cursor_visibility: CursorVisibilityControl,
}

fn apply_server_state(shared: &mut Shared, state: &ServerState) -> WakeCallback {
    shared.mutate(|snapshot| match state {
        ServerState::Connecting => {
            snapshot.server_online = false;
            snapshot.server_problem = None;
            snapshot.status = "正在连接中转服务器".into();
        }
        ServerState::Connected => {
            snapshot.server_online = true;
            snapshot.server_problem = None;
            match snapshot.phase {
                RemotePhase::Idle => snapshot.status = "中转服务器已连接".into(),
                RemotePhase::Waiting => {
                    snapshot.retry_signal = snapshot.retry_signal.wrapping_add(1);
                    snapshot.status = "服务器已恢复，准备重新连接".into();
                }
                RemotePhase::Reconnecting
                    if snapshot
                        .problem
                        .as_ref()
                        .is_some_and(problem_waits_for_server) =>
                {
                    snapshot.retry_signal = snapshot.retry_signal.wrapping_add(1);
                    snapshot.status = "服务器已恢复，准备重新连接".into();
                }
                _ => {}
            }
        }
        ServerState::Disconnected { reason } => {
            snapshot.server_online = false;
            snapshot.server_problem = Some(reason.clone());
            snapshot.status = format!("服务器断开：{reason}");
        }
    })
}

pub(crate) fn problem_waits_for_server(problem: &Problem) -> bool {
    matches!(
        problem,
        Problem::NotConnected | Problem::ServerLost { .. } | Problem::ServerUnreachable { .. }
    )
}

impl ControllerHub {
    pub fn new(
        config: Arc<LinkConfig>,
        identity: airhand_link::secure::Identity,
    ) -> anyhow::Result<Self> {
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_name("airhand-net")
                .build()?,
        );
        let sessions = Arc::new(Mutex::new(Vec::<Weak<Mutex<Shared>>>::new()));
        let server = Arc::new(Mutex::new(ServerState::Connecting));
        let failed_codecs = Arc::new(Mutex::new(Vec::new()));
        let cursor_visibility = CursorVisibilityControl::default();
        let report_sessions = sessions.clone();
        let report_server = server.clone();
        let report = Arc::new(move |state: ServerState| {
            *report_server.lock().unwrap() = state.clone();
            let mut sessions = report_sessions.lock().unwrap();
            sessions.retain(|session| {
                let Some(session) = session.upgrade() else {
                    return false;
                };
                let wake = apply_server_state(&mut session.lock().unwrap(), &state);
                wake();
                true
            });
        });
        let online_sessions = sessions.clone();
        let host_online = Arc::new(move |code: u32| {
            let mut sessions = online_sessions.lock().unwrap();
            sessions.retain(|session| {
                let Some(session) = session.upgrade() else {
                    return false;
                };
                let wake = {
                    let mut shared = session.lock().unwrap();
                    if shared.snapshot.target_code != Some(code)
                        || shared.snapshot.phase != RemotePhase::Waiting
                    {
                        return true;
                    }
                    shared.mutate(|snapshot| {
                        snapshot.retry_signal = snapshot.retry_signal.wrapping_add(1);
                        snapshot.status = "远端已上线，准备重新连接".into();
                    })
                };
                wake();
                true
            });
        });
        let service = Arc::new(ControllerService::start(
            config,
            runtime.handle().clone(),
            report,
            host_online,
            identity,
        ));
        Ok(Self {
            service,
            runtime,
            sessions,
            server,
            failed_codecs,
            cursor_visibility,
            window_hidden: Arc::default(),
        })
    }

    pub(crate) fn terminal_transport(&self) -> crate::terminal::Transport {
        crate::terminal::Transport {
            service: self.service.clone(),
            runtime: self.runtime.handle().clone(),
        }
    }

    pub fn cursor_visibility(&self) -> CursorVisibilityControl {
        self.cursor_visibility.clone()
    }

    pub fn open_session(&self) -> anyhow::Result<RemoteBackend> {
        RemoteBackend::from_hub(self)
    }

    pub fn set_window_hidden(&self, hidden: bool) -> bool {
        self.window_hidden.swap(hidden, Ordering::AcqRel) != hidden
    }
}

impl RemoteBackend {
    fn from_hub(hub: &ControllerHub) -> anyhow::Result<Self> {
        let runtime = hub.runtime.clone();
        let shared = Arc::new(Mutex::new(Shared {
            frame: None,
            first_image: FirstImage::default(),
            cursor_image: None,
            revision: 0,
            snapshot: RemoteSnapshot {
                status: "正在连接中转服务器".into(),
                unusable_codecs: hub.failed_codecs.lock().unwrap().clone(),
                ..Default::default()
            },
            wake: Arc::new(|| {}),
            cursor_slots: vec![None; usize::from(CURSOR_SLOTS)],
            view_mode: ViewMode::Fit,
            enhance: EnhanceLevel::Off,
            local_cursor: true,
        }));
        // 与 report 回调使用同一锁顺序，注册期间不会漏掉一次服务器状态变化。
        let server = hub.server.lock().unwrap();
        let mut sessions = hub.sessions.lock().unwrap();
        apply_server_state(&mut shared.lock().unwrap(), &server);
        sessions.push(Arc::downgrade(&shared));
        drop(sessions);
        drop(server);
        let service = hub.service.clone();
        let session = Arc::new(SessionState {
            sid: AtomicU32::new(0),
            last_seq: AtomicU32::new(0),
            generation: AtomicU64::new(0),
            audio_packets: AtomicU64::new(0),
            connected_once: AtomicBool::new(false),
            visible: AtomicBool::new(true),
            window_hidden: hub.window_hidden.clone(),
            foreground: AtomicBool::new(true),
            grid: AtomicBool::new(false),
            view_limit: AtomicU32::new(0),
        });
        #[cfg(all(target_os = "linux", feature = "gpu-video"))]
        let gpu_video = Arc::new(GpuVideoControl::new());
        let av_sync = Arc::new(AvSync::new());
        let settings = Arc::new(Mutex::new(QualitySettings::default()));
        let failed_codecs = hub.failed_codecs.clone();
        let view_limit =
            ViewLimitBackend::new(Arc::downgrade(&service), session.clone(), settings.clone())?;
        let audio_shared = shared.clone();
        let audio_sync = av_sync.clone();
        let audio = AudioBackend::new(
            Arc::new(move |result| {
                let wake = {
                    let mut shared = audio_shared.lock().unwrap();
                    shared.mutate(|snapshot| {
                        snapshot.audio_error = result.err();
                    })
                };
                wake();
            }),
            Arc::new(move |clock| audio_sync.on_audio_clock(clock)),
        )?;
        let (decoder, receiver) = mpsc::sync_channel(8);
        let decoder_shared = shared.clone();
        let decoder_sync = av_sync.clone();
        let decoder_audio = audio.sink();
        let decoder_session = session.clone();
        let decoder_service = Arc::downgrade(&service);
        let decoder_settings = settings.clone();
        let decoder_failed_codecs = failed_codecs.clone();
        let decoder_sessions = hub.sessions.clone();
        let presenter = Arc::new(Presenter::default());
        let presentation_shared = shared.clone();
        let presentation_session = session.clone();
        let presentation_queue = presenter.clone();
        let presenter_worker = thread::Builder::new()
            .name("airhand-video-present".into())
            .spawn(move || {
                presentation_loop(
                    presentation_queue,
                    presentation_shared,
                    presentation_session,
                )
            })?;
        let decoder_presenter = presenter.clone();
        let worker = thread::Builder::new()
            .name("airhand-video".into())
            .spawn(move || {
                decode_loop(
                    receiver,
                    DecoderContext {
                        recovery: DecoderRecovery {
                            shared: decoder_shared,
                            service: decoder_service,
                            session: decoder_session,
                            settings: decoder_settings,
                            failed_codecs: decoder_failed_codecs,
                            sessions: decoder_sessions,
                        },
                        av_sync: decoder_sync,
                        audio: decoder_audio,
                        presenter: decoder_presenter,
                    },
                )
            })?;

        let microphone_service = Arc::downgrade(&service);
        let microphone_session = session.clone();
        let microphone = MicrophoneBackend::new(
            Arc::new(move |packet| {
                let sid = microphone_session.sid.load(Ordering::Acquire);
                if sid != 0
                    && let Some(service) = microphone_service.upgrade()
                {
                    let _ = service.mic(sid, packet.into());
                }
            }),
            {
                let shared = shared.clone();
                let service = Arc::downgrade(&service);
                let session = session.clone();
                Arc::new(move |result| {
                    let (remote_enabled, wake) = {
                        let mut shared = shared.lock().unwrap();
                        let mut remote_enabled = false;
                        let wake = shared.mutate(|snapshot| {
                            remote_enabled = apply_microphone_report(
                                snapshot,
                                result,
                                session.foreground.load(Ordering::Acquire),
                            );
                        });
                        (remote_enabled, wake)
                    };
                    let sid = session.sid.load(Ordering::Acquire);
                    if sid != 0
                        && let Some(service) = service.upgrade()
                    {
                        let _ = service.command(Command::Mic {
                            sid,
                            enabled: remote_enabled,
                        });
                    }
                    wake();
                })
            },
        )?;

        Ok(Self {
            service,
            runtime,
            shared,
            session,
            decoder,
            worker: Some(worker),
            presenter,
            presenter_worker: Some(presenter_worker),
            audio,
            av_sync,
            microphone,
            settings,
            failed_codecs,
            view_limit,
            cursor_visibility: hub.cursor_visibility.clone(),
            #[cfg(all(target_os = "linux", feature = "gpu-video"))]
            gpu_video,
        })
    }

    pub fn surface(&self) -> RemoteSurface {
        RemoteSurface {
            shared: self.shared.clone(),
            service: Arc::downgrade(&self.service),
            session: self.session.clone(),
            revision: 0,
            geometry: WidgetGeometry::default(),
            cursor_hidden: false,
            last_pointer: None,
            delta_fraction: (0., 0.),
            wheel_fraction: (0., 0.),
            view_mode: ViewMode::Fit,
            pan: (0., 0.),
            enhance_id: ShaderEffectId::new(),
            cursor_visibility: self.cursor_visibility.clone(),
            cursor_position: None,
            pointer_inside: false,
            remote_cursor_hidden: false,
            held_pointer_buttons: 0,
            view_limit: self.view_limit.sink(),
            last_view_limit: None,
            relative_suppressed: Arc::new(AtomicBool::new(false)),
            escape_hold_generation: Arc::new(AtomicU64::new(0)),
            lock_shortcut_held: false,
            held_keys: BTreeSet::new(),
            #[cfg(all(target_os = "linux", feature = "gpu-video"))]
            gpu_control: self.gpu_video.clone(),
            #[cfg(all(target_os = "linux", feature = "gpu-video"))]
            gpu_context: None,
            #[cfg(all(target_os = "linux", feature = "gpu-video"))]
            gpu: None,
        }
    }

    pub fn grid_session(&self, id: u64, label: String) -> GridSession {
        GridSession {
            id,
            label,
            shared: self.shared.clone(),
            view_limit: self.view_limit.sink(),
        }
    }

    pub fn snapshot(&self) -> RemoteSnapshot {
        self.shared.lock().unwrap().snapshot.clone()
    }

    pub fn dismiss_notice(&self) {
        let wake = {
            let mut shared = self.shared.lock().unwrap();
            clear_notice(&mut shared)
        };
        wake();
    }

    pub fn set_wake_callback(&self, wake: WakeCallback) {
        self.shared.lock().unwrap().wake = wake;
    }

    pub fn connect(&self, code: String, options: RemoteConnectOptions) {
        let RemoteConnectOptions {
            pairing,
            mut settings,
            resume,
            host_key,
            known_host_name,
            known_host_os,
            clipboard_sync,
            audio_enabled,
            mic_enabled,
            av_sync_enabled,
        } = options;
        self.stop_transport();
        let supported = available_local_codecs(&self.failed_codecs.lock().unwrap());
        if !supported.contains(&settings.codec) {
            settings.codec = supported[0];
        }
        *self.settings.lock().unwrap() = settings;
        let generation = self.session.generation.fetch_add(1, Ordering::AcqRel) + 1;
        #[cfg(all(target_os = "linux", feature = "gpu-video"))]
        self.gpu_video.reset();
        self.session.sid.store(0, Ordering::Release);
        self.session.last_seq.store(0, Ordering::Release);
        self.session.audio_packets.store(0, Ordering::Release);
        let _ = self.decoder.try_send(DecodeCommand::Reset);
        self.audio.sink().reset();
        let foreground = self.session.foreground.load(Ordering::Acquire);
        self.audio.sink().enabled(audio_enabled && foreground);
        if let Some(extra) = self.av_sync.reset() {
            self.audio.sink().extra_delay(extra);
        }
        if let Some(extra) = self
            .av_sync
            .set_enabled(av_sync_enabled && audio_enabled && foreground)
        {
            self.audio.sink().extra_delay(extra);
        }
        self.microphone.sink().enabled(false);
        let connected_once = self.session.connected_once.load(Ordering::Acquire);
        {
            let wake = {
                let mut shared = self.shared.lock().unwrap();
                prepare_connecting(
                    &mut shared,
                    ConnectingState {
                        target_code: code.parse().ok(),
                        quality: settings,
                        resume,
                        host_key: host_key.clone(),
                        known_host_name,
                        known_host_os,
                        clipboard_sync,
                        audio_enabled,
                        mic_enabled,
                        av_sync_enabled,
                    },
                )
            };
            wake();
        }

        let service = self.service.clone();
        let shared = self.shared.clone();
        let session = self.session.clone();
        let decoder = self.decoder.clone();
        let audio = self.audio.sink();
        let connected_audio = audio.clone();
        let connected_av_sync = self.av_sync.clone();
        let microphone = self.microphone.sink();
        let requested_settings = self.settings.clone();
        let failed_codecs = self.failed_codecs.clone();
        #[cfg(all(target_os = "linux", feature = "gpu-video"))]
        let gpu_video = self.gpu_video.clone();
        self.runtime.spawn(async move {
            // ControllerService connects to the signal server in the background.
            for _ in 0..100 {
                if session.generation.load(Ordering::Acquire) != generation {
                    return;
                }
                if shared.lock().unwrap().snapshot.server_online {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if session.generation.load(Ordering::Acquire) != generation {
                return;
            }
            let ui: Arc<dyn SessionUi> = Arc::new(SessionSink {
                shared: shared.clone(),
                service: Arc::downgrade(&service),
                session: session.clone(),
                decoder,
                audio,
                microphone: microphone.clone(),
                settings: requested_settings.clone(),
                failed_codecs,
                generation,
                #[cfg(all(target_os = "linux", feature = "gpu-video"))]
                gpu_video,
            });
            let connection_settings = || {
                effective_settings(
                    *requested_settings.lock().unwrap(),
                    session.visible.load(Ordering::Acquire),
                    session.view_limit.load(Ordering::Acquire) as u16,
                    session.window_hidden.load(Ordering::Acquire),
                )
            };
            let mut sent_settings = connection_settings();
            let audio_wanted = || {
                session.foreground.load(Ordering::Acquire)
                    && shared.lock().unwrap().snapshot.audio_enabled
            };
            let mut send_audio = audio_wanted();
            let clipboard_wanted = || shared.lock().unwrap().snapshot.clipboard_sync;
            let mut sent_clipboard_sync = clipboard_wanted();
            let mut result = service
                .connect(
                    &code,
                    ConnectOptions {
                        resume,
                        host_key: host_key.clone(),
                        pairing: pairing.clone(),
                        settings: sent_settings,
                        audio: send_audio,
                        ..ConnectOptions::default()
                    },
                    ui.clone(),
                    Frontend::Desktop {
                        clipboard: airhand_lib::native_frontend::clipboard_sync(),
                        sync: sent_clipboard_sync,
                    },
                )
                .await;
            if should_retry_without_resume(result.as_ref().err(), resume, connected_once)
                && session.generation.load(Ordering::Acquire) == generation
            {
                let wake = {
                    let mut state = shared.lock().unwrap();
                    state.mutate(|snapshot| {
                        snapshot.resume = None;
                        snapshot.status = "已保存的恢复凭证失效，正在使用控制码重新连接".into();
                    })
                };
                wake();
                sent_settings = connection_settings();
                send_audio = audio_wanted();
                sent_clipboard_sync = clipboard_wanted();
                result = service
                    .connect(
                        &code,
                        ConnectOptions {
                            resume: None,
                            host_key,
                            pairing,
                            settings: sent_settings,
                            audio: send_audio,
                            ..ConnectOptions::default()
                        },
                        ui,
                        Frontend::Desktop {
                            clipboard: airhand_lib::native_frontend::clipboard_sync(),
                            sync: sent_clipboard_sync,
                        },
                    )
                    .await;
            }
            let wake = match result {
                Ok(info) => {
                    if session.generation.load(Ordering::Acquire) != generation {
                        service.disconnect(info.sid);
                        return;
                    }
                    session.sid.store(info.sid, Ordering::Release);
                    if session.generation.load(Ordering::Acquire) != generation {
                        session.sid.store(0, Ordering::Release);
                        service.disconnect(info.sid);
                        return;
                    }
                    let current_settings = connection_settings();
                    let settings_result = service.command(Command::Settings {
                        sid: info.sid,
                        settings: current_settings,
                    });
                    if sent_settings.video_paused && !current_settings.video_paused {
                        let _ = service.command(Command::Keyframe {
                            sid: info.sid,
                            stream: DESKTOP_STREAM,
                        });
                    }
                    let clipboard_sync = clipboard_wanted();
                    if clipboard_sync != sent_clipboard_sync {
                        let _ = service.command(Command::ClipboardSync {
                            sid: info.sid,
                            enabled: clipboard_sync,
                        });
                    }
                    if std::env::var_os("PLICO_VIDEO_DEBUG").is_some() {
                        eprintln!(
                            "airhand controller session {} initial settings: {:?} codec={:?} paused={}",
                            info.sid, settings_result, current_settings.codec, current_settings.video_paused
                        );
                    }
                    let seq = session.last_seq.load(Ordering::Acquire);
                    if seq != 0 {
                        let _ = service.ack(info.sid, DESKTOP_STREAM, seq);
                    }
                    let audio_on = audio_wanted();
                    if audio_on != send_audio {
                        let _ = service.command(Command::Audio {
                            sid: info.sid,
                            enabled: audio_on,
                        });
                    }
                    connected_audio.enabled(audio_on);
                    let sync_on = audio_on && shared.lock().unwrap().snapshot.av_sync_enabled;
                    if let Some(extra) = connected_av_sync.set_enabled(sync_on) {
                        connected_audio.extra_delay(extra);
                    }
                    let (mic_enabled, mic_state) = {
                        let state = shared.lock().unwrap();
                        (state.snapshot.mic_enabled, state.snapshot.mic_state)
                    };
                    let mic_wanted = mic_enabled
                        && session.foreground.load(Ordering::Acquire)
                        && mic_state.is_some_and(|state| state != MicState::Unsupported);
                    if mic_wanted {
                        let _ = service.command(Command::Mic {
                            sid: info.sid,
                            enabled: true,
                        });
                    }
                    microphone.enabled(mic_wanted && mic_state == Some(MicState::Ready));
                    let mut state = shared.lock().unwrap();
                    if session.generation.load(Ordering::Acquire) != generation {
                        drop(state);
                        session.sid.store(0, Ordering::Release);
                        service.disconnect(info.sid);
                        return;
                    }
                    session.connected_once.store(true, Ordering::Release);
                    state.mutate(|snapshot| {
                        apply_connect_result(
                            snapshot,
                            info.host_name,
                            info.host_os,
                            info.safety,
                            info.resume,
                            info.host_key,
                        );
                    })
                }
                Err(error) => {
                    let mut state = shared.lock().unwrap();
                    if session.generation.load(Ordering::Acquire) != generation {
                        return;
                    }
                    let retry = should_retry_connect_failure(&error, connected_once);
                    state.mutate(|snapshot| {
                        apply_session_failure(snapshot, error, retry, connected_once)
                    })
                }
            };
            wake();
        });
    }

    fn stop_transport(&self) {
        self.session.generation.fetch_add(1, Ordering::AcqRel);
        #[cfg(all(target_os = "linux", feature = "gpu-video"))]
        self.gpu_video.reset();
        self.presenter.clear();
        self.audio.sink().enabled(false);
        if let Some(extra) = self.av_sync.set_enabled(false) {
            self.audio.sink().extra_delay(extra);
        }
        self.av_sync.reset();
        self.microphone.sink().enabled(false);
        let sid = self.session.sid.swap(0, Ordering::AcqRel);
        if sid != 0 {
            self.service.disconnect(sid);
        }
    }

    pub fn disconnect(&self) {
        self.stop_transport();
        self.session.connected_once.store(false, Ordering::Release);
        let quality = *self.settings.lock().unwrap();
        let wake = reset_disconnected(&mut self.shared.lock().unwrap(), quality);
        wake();
    }

    pub fn select_display(&self, index: u8) {
        let sid = self.session.sid.load(Ordering::Acquire);
        if sid != 0 {
            let _ = self.service.command(Command::Input {
                sid,
                events: vec![InputEvent::ReleaseAll],
            });
            let _ = self.service.command(Command::Display { sid, index });
        }
    }

    pub fn send_combo(&self, keys: &[&str]) {
        self.send_input(combo_events(keys));
    }

    pub fn send_system(&self, action: SystemAction) {
        let allowed = self
            .shared
            .lock()
            .unwrap()
            .snapshot
            .actions
            .contains(&action);
        if allowed {
            self.send_input(vec![InputEvent::System { action }]);
        }
    }

    fn send_input(&self, events: Vec<InputEvent>) {
        let sid = self.session.sid.load(Ordering::Acquire);
        if sid != 0 && !events.is_empty() {
            let _ = self.service.command(Command::Input { sid, events });
        }
    }

    pub fn update_quality(&self, mut settings: QualitySettings) {
        let remote_codecs = self.shared.lock().unwrap().snapshot.host_codecs.clone();
        let local_codecs = available_local_codecs(&self.failed_codecs.lock().unwrap());
        let mut requested = self.settings.lock().unwrap();
        settings = retain_supported_codec(
            settings.sanitized(),
            *requested,
            &local_codecs,
            &remote_codecs,
        );
        *requested = settings;
        drop(requested);
        let sid = self.session.sid.load(Ordering::Acquire);
        if sid != 0 {
            let _ = self.service.command(Command::Settings {
                sid,
                settings: effective_settings(
                    settings,
                    self.session.visible.load(Ordering::Acquire),
                    self.session.view_limit.load(Ordering::Acquire) as u16,
                    self.session.window_hidden.load(Ordering::Acquire),
                ),
            });
        }
        let wake = {
            let mut shared = self.shared.lock().unwrap();
            shared.mutate(|snapshot| snapshot.quality = settings)
        };
        wake();
    }

    pub fn set_clipboard_sync(&self, enabled: bool) {
        let wake = {
            let mut shared = self.shared.lock().unwrap();
            if shared.snapshot.clipboard_sync == enabled {
                return;
            }
            shared.mutate(|snapshot| snapshot.clipboard_sync = enabled)
        };
        wake();
        let sid = self.session.sid.load(Ordering::Acquire);
        if sid != 0 {
            let _ = self
                .service
                .command(Command::ClipboardSync { sid, enabled });
        }
    }

    pub fn set_audio(&self, enabled: bool) {
        let (av_sync_enabled, wake) = {
            let mut shared = self.shared.lock().unwrap();
            if shared.snapshot.audio_enabled == enabled {
                return;
            }
            let av_sync_enabled = shared.snapshot.av_sync_enabled;
            let wake = shared.mutate(|snapshot| apply_audio_preference(snapshot, enabled));
            (av_sync_enabled, wake)
        };
        wake();
        let sid = self.session.sid.load(Ordering::Acquire);
        let actual = sid != 0 && enabled && self.session.foreground.load(Ordering::Acquire);
        if sid != 0 {
            let _ = self.service.command(Command::Audio {
                sid,
                enabled: actual,
            });
        }
        self.audio.sink().enabled(actual);
        if let Some(extra) = self.av_sync.set_enabled(actual && av_sync_enabled) {
            self.audio.sink().extra_delay(extra);
        }
    }

    /// 多会话标签切换：后台会话继续保留画面和连接，但不占用声音输出或麦克风。
    pub fn set_foreground(&self, foreground: bool) {
        self.session.foreground.store(foreground, Ordering::Release);
        let snapshot = self.shared.lock().unwrap().snapshot.clone();
        let sid = self.session.sid.load(Ordering::Acquire);
        let audio_on = sid != 0 && foreground && snapshot.audio_enabled;
        self.audio.sink().enabled(audio_on);
        if let Some(extra) = self
            .av_sync
            .set_enabled(audio_on && snapshot.av_sync_enabled)
        {
            self.audio.sink().extra_delay(extra);
        }
        let remote_mic_on = sid != 0
            && foreground
            && snapshot.mic_enabled
            && snapshot
                .mic_state
                .is_some_and(|state| state != MicState::Unsupported);
        self.microphone
            .sink()
            .enabled(remote_mic_on && snapshot.mic_state == Some(MicState::Ready));
        if sid != 0 {
            let _ = self.service.command(Command::Audio {
                sid,
                enabled: audio_on,
            });
            let _ = self.service.command(Command::Mic {
                sid,
                enabled: remote_mic_on,
            });
        }
    }

    /// 不在屏幕上的会话保持连接但降到 5 fps；重新显示时恢复用户设置并请求关键帧。
    /// 与 foreground 分开：总览中的所有会话都可见，但仍只有当前会话能播放声音和使用麦克风。
    pub fn set_visible(&self, visible: bool) {
        if self.session.visible.swap(visible, Ordering::AcqRel) == visible {
            return;
        }
        self.refresh_video_settings(visible);
    }

    pub fn refresh_video_settings(&self, request_keyframe: bool) {
        let sid = self.session.sid.load(Ordering::Acquire);
        if sid == 0 {
            return;
        }
        let settings = effective_settings(
            *self.settings.lock().unwrap(),
            self.session.visible.load(Ordering::Acquire),
            self.session.view_limit.load(Ordering::Acquire) as u16,
            self.session.window_hidden.load(Ordering::Acquire),
        );
        let _ = self.service.command(Command::Settings { sid, settings });
        if request_keyframe && !settings.video_paused {
            let _ = self.service.command(Command::Keyframe {
                sid,
                stream: DESKTOP_STREAM,
            });
        }
    }

    /// The overview composes several CPU raster frames. Suspend the single-session
    /// external texture while a tile for this backend participates in that grid.
    pub fn set_grid_mode(&self, grid: bool) {
        if self.session.grid.swap(grid, Ordering::AcqRel) == grid {
            return;
        }
        #[cfg(all(target_os = "linux", feature = "gpu-video"))]
        self.gpu_video.suspend();
        let wake = self.shared.lock().unwrap().wake.clone();
        wake();
        let sid = self.session.sid.load(Ordering::Acquire);
        if sid != 0 {
            let _ = self.service.command(Command::Keyframe {
                sid,
                stream: DESKTOP_STREAM,
            });
        }
    }

    pub fn set_av_sync(&self, enabled: bool) {
        if self.shared.lock().unwrap().snapshot.av_sync_enabled == enabled {
            return;
        }
        #[cfg(all(target_os = "linux", feature = "gpu-video"))]
        self.gpu_video.suspend();
        #[cfg(all(target_os = "linux", feature = "gpu-video"))]
        {
            let sid = self.session.sid.load(Ordering::Acquire);
            if sid != 0 {
                let _ = self.service.command(Command::Keyframe {
                    sid,
                    stream: DESKTOP_STREAM,
                });
            }
        }
        let audio_enabled = self.shared.lock().unwrap().snapshot.audio_enabled;
        let foreground = self.session.foreground.load(Ordering::Acquire);
        if let Some(extra) = self
            .av_sync
            .set_enabled(enabled && audio_enabled && foreground)
        {
            self.audio.sink().extra_delay(extra);
        }
        let stats = self.av_sync.stats();
        let wake = {
            let mut shared = self.shared.lock().unwrap();
            shared.mutate(|snapshot| {
                snapshot.av_sync_enabled = enabled;
                snapshot.av_skew_ms = stats.skew_ms;
                snapshot.av_video_delay_ms = stats.video_delay_ms;
                snapshot.av_extra_audio_ms = stats.extra_audio_ms;
            })
        };
        wake();
    }

    pub fn set_view_mode(&self, mode: ViewMode) {
        let wake = {
            let mut shared = self.shared.lock().unwrap();
            if shared.view_mode == mode {
                return;
            }
            shared.view_mode = mode;
            shared.revision = shared.revision.wrapping_add(1);
            shared.wake.clone()
        };
        wake();
    }

    pub fn set_enhance(&self, level: EnhanceLevel) {
        if self.shared.lock().unwrap().enhance == level {
            return;
        }
        #[cfg(all(target_os = "linux", feature = "gpu-video"))]
        self.gpu_video.suspend();
        #[cfg(all(target_os = "linux", feature = "gpu-video"))]
        {
            let sid = self.session.sid.load(Ordering::Acquire);
            if sid != 0 {
                let _ = self.service.command(Command::Keyframe {
                    sid,
                    stream: DESKTOP_STREAM,
                });
            }
        }
        let wake = {
            let mut shared = self.shared.lock().unwrap();
            shared.enhance = level;
            shared.revision = shared.revision.wrapping_add(1);
            shared.wake.clone()
        };
        wake();
    }

    pub fn set_local_cursor(&self, enabled: bool) {
        let wake = {
            let mut shared = self.shared.lock().unwrap();
            if shared.local_cursor == enabled {
                return;
            }
            shared.local_cursor = enabled;
            shared.revision = shared.revision.wrapping_add(1);
            shared.wake.clone()
        };
        wake();
    }

    pub fn toggle_mouse_lock(&self) {
        let wake = {
            let mut shared = self.shared.lock().unwrap();
            shared.mutate(|snapshot| snapshot.mouse_locked = !snapshot.mouse_locked)
        };
        wake();
    }

    pub fn set_mic(&self, enabled: bool) {
        let state = self.shared.lock().unwrap().snapshot.mic_state;
        if state.is_none() || state == Some(MicState::Unsupported) {
            return;
        }
        let wake = {
            let mut shared = self.shared.lock().unwrap();
            if shared.snapshot.mic_enabled == enabled {
                return;
            }
            shared.mutate(|snapshot| apply_mic_preference(snapshot, enabled))
        };
        wake();
        let sid = self.session.sid.load(Ordering::Acquire);
        let actual = sid != 0 && enabled && self.session.foreground.load(Ordering::Acquire);
        if sid != 0 {
            let _ = self.service.command(Command::Mic {
                sid,
                enabled: actual,
            });
        }
        self.microphone
            .sink()
            .enabled(actual && state == Some(MicState::Ready));
    }

    pub fn type_clipboard(&self) {
        let sid = self.session.sid.load(Ordering::Acquire);
        if sid == 0 {
            return;
        }
        let service = self.service.clone();
        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            let text =
                tokio::task::spawn_blocking(airhand_lib::native_frontend::clipboard_text).await;
            let status = match text {
                Ok(Ok(text)) if !text.is_empty() => {
                    let (events, total) = text_events(&text);
                    for event in events {
                        let _ = service.command(Command::Input {
                            sid,
                            events: vec![event],
                        });
                    }
                    format!("已向远端输入 {total} 个字符")
                }
                Ok(Ok(_)) => "本机剪贴板没有文本".into(),
                Ok(Err(_)) | Err(_) => "无法读取本机剪贴板文本".into(),
            };
            let wake = {
                let mut shared = shared.lock().unwrap();
                shared.mutate(|snapshot| snapshot.status = status)
            };
            wake();
        });
    }

    pub fn stop_retrying(&self) {
        let wake = {
            let mut shared = self.shared.lock().unwrap();
            shared.mutate(|snapshot| {
                snapshot.retryable = false;
                snapshot.phase = RemotePhase::Failed;
                snapshot.status = "多次自动重连仍然失败，请手动重试".into();
            })
        };
        wake();
    }

    pub fn wake_retry_after(&self, delay: Duration) {
        let shared = self.shared.clone();
        let generation = self.session.generation.load(Ordering::Acquire);
        let session = self.session.clone();
        self.runtime.spawn(async move {
            tokio::time::sleep(delay).await;
            if session.generation.load(Ordering::Acquire) != generation {
                return;
            }
            let wake = {
                let mut shared = shared.lock().unwrap();
                if !shared.snapshot.retryable
                    || !matches!(
                        shared.snapshot.phase,
                        RemotePhase::Waiting | RemotePhase::Reconnecting
                    )
                {
                    return;
                }
                shared.mutate(|snapshot| {
                    snapshot.retry_signal = snapshot.retry_signal.wrapping_add(1);
                })
            };
            wake();
        });
    }
}

fn text_events(text: &str) -> (Vec<InputEvent>, usize) {
    let normalized = text.replace("\r\n", "\n").replace('\n', "\r");
    let total = normalized.chars().count();
    let mut events = Vec::with_capacity(total.div_ceil(512));
    let mut piece = String::new();
    let mut count = 0_usize;
    for character in normalized.chars() {
        piece.push(character);
        count += 1;
        if count == 512 {
            events.push(InputEvent::Text {
                text: std::mem::take(&mut piece),
            });
            count = 0;
        }
    }
    if !piece.is_empty() {
        events.push(InputEvent::Text { text: piece });
    }
    (events, total)
}

impl Drop for RemoteBackend {
    fn drop(&mut self) {
        self.view_limit.stop();
        self.disconnect();
        let _ = self.decoder.send(DecodeCommand::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.presenter.stop();
        if let Some(worker) = self.presenter_worker.take() {
            let _ = worker.join();
        }
    }
}

struct SessionSink {
    shared: Arc<Mutex<Shared>>,
    service: Weak<ControllerService>,
    session: Arc<SessionState>,
    decoder: mpsc::SyncSender<DecodeCommand>,
    audio: AudioSink,
    microphone: MicrophoneSink,
    settings: Arc<Mutex<QualitySettings>>,
    failed_codecs: Arc<Mutex<Vec<Codec>>>,
    generation: u64,
    #[cfg(all(target_os = "linux", feature = "gpu-video"))]
    gpu_video: Arc<GpuVideoControl>,
}

impl SessionUi for SessionSink {
    fn packet(&self, packet: Vec<u8>) -> Result<(), UiClosed> {
        if self.session.generation.load(Ordering::Acquire) != self.generation {
            return Err(UiClosed);
        }
        match Kind::of(&packet) {
            Some(Kind::Audio) => {
                let packets = self.session.audio_packets.fetch_add(1, Ordering::Relaxed) + 1;
                self.audio.packet(packet);
                if packets.is_multiple_of(25) {
                    let wake = {
                        let mut state = self.shared.lock().unwrap();
                        state.mutate(|snapshot| {
                            let played = self.audio.played_frames();
                            snapshot.audio_packets = packets;
                            snapshot.audio_played_frames = played;
                            snapshot.audio_target_ms = self.audio.target_ms();
                            if packets >= 50 && played == 0 {
                                snapshot.audio_error = Some("声音设备没有开始播放".into());
                            }
                        })
                    };
                    wake();
                }
                return Ok(());
            }
            Some(Kind::Cursor) => {
                if let Some(cursor) = decode_cursor_packet(&packet) {
                    let wake = {
                        let mut state = self.shared.lock().unwrap();
                        apply_cursor_packet(&mut state, cursor)
                    };
                    wake();
                }
                return Ok(());
            }
            Some(Kind::Video) => {}
            _ => return Ok(()),
        }
        let Some(header) = VideoHeader::decode(&packet) else {
            return Ok(());
        };
        if header.stream != DESKTOP_STREAM {
            return Ok(());
        }
        self.session.last_seq.store(header.seq, Ordering::Release);
        let sid = self.session.sid.load(Ordering::Acquire);
        if sid != 0
            && let Some(service) = self.service.upgrade()
        {
            let _ = service.ack(sid, header.stream, header.seq);
        }
        #[cfg(all(target_os = "linux", feature = "gpu-video"))]
        if let Some(payload) = media::payload(&packet) {
            match self.gpu_video.push(payload, header.key) {
                GpuPacketRoute::Gpu => {
                    self.shared.lock().unwrap().first_image = FirstImage::Ready;
                    return Ok(());
                }
                GpuPacketRoute::RequestKeyframe => {
                    if sid != 0
                        && self.gpu_video.should_request_keyframe()
                        && let Some(service) = self.service.upgrade()
                    {
                        let _ = service.command(Command::Keyframe {
                            sid,
                            stream: DESKTOP_STREAM,
                        });
                    }
                    return Ok(());
                }
                GpuPacketRoute::Cpu => {}
            }
        }
        if self
            .decoder
            .try_send(DecodeCommand::Frame {
                packet,
                arrived: Instant::now(),
                generation: self.generation,
            })
            .is_err()
            && header.key
        {
            let wake = {
                let mut state = self.shared.lock().unwrap();
                state.mutate(|snapshot| snapshot.status = "视频解码队列繁忙".into())
            };
            wake();
        }
        Ok(())
    }

    fn event(&self, event: SessionEvent) -> Result<(), UiClosed> {
        if self.session.generation.load(Ordering::Acquire) != self.generation {
            return Err(UiClosed);
        }
        if std::env::var_os("PLICO_VIDEO_DEBUG").is_some() {
            match &event {
                SessionEvent::Hello { hostname, .. } => {
                    eprintln!("airhand video session hello from {hostname}");
                }
                SessionEvent::Encoder {
                    codec,
                    name,
                    width,
                    height,
                    hardware,
                    stream: DESKTOP_STREAM,
                } => eprintln!(
                    "airhand video encoder: {codec:?} {name} {width}x{height} hardware={hardware}"
                ),
                SessionEvent::Notice { notice } => eprintln!("airhand video notice: {notice:?}"),
                SessionEvent::Displays { displays, .. } => {
                    eprintln!("airhand video displays: {}", displays.len());
                }
                SessionEvent::Closed { reason, retry } => {
                    eprintln!("airhand video session closed: {reason} retry={retry}");
                }
                _ => {}
            }
        }
        if matches!(event, SessionEvent::Closed { .. }) {
            invalidate_closed_session(&self.session);
            self.audio.enabled(false);
            self.microphone.enabled(false);
            #[cfg(all(target_os = "linux", feature = "gpu-video"))]
            self.gpu_video.reset();
        }
        #[cfg(all(target_os = "linux", feature = "gpu-video"))]
        if let SessionEvent::Encoder {
            codec,
            width,
            height,
            stream: DESKTOP_STREAM,
            ..
        } = &event
        {
            if let Some(config) = GpuVideoConfig::for_encoder(*codec, *width, *height) {
                self.gpu_video.update(config);
            } else {
                self.gpu_video.reset();
            }
        }
        let quality_update = match &event {
            SessionEvent::Hello { codecs, .. } => {
                let mut settings = self.settings.lock().unwrap();
                let local = available_local_codecs(&self.failed_codecs.lock().unwrap());
                let codec = compatible_codec(settings.codec, &local, codecs);
                (settings.codec != codec).then(|| {
                    settings.codec = codec;
                    *settings
                })
            }
            _ => None,
        };
        let mut retry_sid = None;
        let mut microphone_enabled = None;
        let mut remote_microphone_enabled = None;
        let wake = {
            let mut state = self.shared.lock().unwrap();
            match &event {
                SessionEvent::Encoder {
                    stream: DESKTOP_STREAM,
                    ..
                } => {
                    state.first_image.encoder_started(Instant::now());
                }
                SessionEvent::Stats { .. }
                    if !self.session.window_hidden.load(Ordering::Acquire) =>
                {
                    let sid = self.session.sid.load(Ordering::Acquire);
                    if sid != 0 && state.first_image.retry_due(Instant::now()) {
                        retry_sid = Some(sid);
                    }
                }
                _ => {}
            }
            state.mutate(|snapshot| match event {
                SessionEvent::Hello {
                    hostname,
                    os,
                    version,
                    displays,
                    current,
                    codecs,
                    platform,
                    actions,
                    ..
                } => {
                    snapshot.host_name = hostname;
                    snapshot.host_os = os;
                    snapshot.host_version = version;
                    snapshot.host_codecs = codecs;
                    snapshot.displays = displays;
                    snapshot.current_display = current;
                    snapshot.platform = Some(platform);
                    snapshot.actions = actions;
                    if let Some(settings) = quality_update {
                        snapshot.quality = settings;
                    }
                    snapshot.phase = RemotePhase::Connected;
                    snapshot.problem = None;
                    snapshot.status = "正在接收远程桌面".into();
                }
                SessionEvent::Encoder {
                    codec,
                    name,
                    width,
                    height,
                    hardware,
                    stream: DESKTOP_STREAM,
                } => {
                    snapshot.codec = format!("{codec:?} · {name}");
                    snapshot.encoder_codec = Some(codec);
                    snapshot.encoder_hardware = Some(hardware);
                    snapshot.encoder_width = width;
                    snapshot.encoder_height = height;
                    snapshot.width = width;
                    snapshot.height = height;
                }
                SessionEvent::Stats {
                    fps,
                    kbps,
                    rtt_ms,
                    width,
                    height,
                    frames,
                    direct,
                    ..
                } => {
                    snapshot.fps = fps;
                    snapshot.kbps = kbps;
                    snapshot.rtt_ms = rtt_ms;
                    snapshot.width = width.into();
                    snapshot.height = height.into();
                    snapshot.frames = frames;
                    snapshot.direct = direct;
                }
                SessionEvent::Displays {
                    displays, current, ..
                } => {
                    snapshot.displays = displays;
                    snapshot.current_display = current;
                }
                SessionEvent::Mic { state, detail } => {
                    snapshot.mic_state = Some(state);
                    snapshot.mic_detail = detail;
                    let wanted = snapshot.mic_enabled
                        && self.session.foreground.load(Ordering::Acquire)
                        && state != MicState::Unsupported;
                    remote_microphone_enabled = Some(wanted);
                    microphone_enabled = Some(wanted && state == MicState::Ready);
                }
                SessionEvent::Notice { notice } => apply_notice(snapshot, notice),
                SessionEvent::Closed { reason, retry } => {
                    apply_session_failure(
                        snapshot,
                        reason,
                        retry,
                        self.session.connected_once.load(Ordering::Acquire),
                    );
                }
                _ => {}
            })
        };
        if let Some(sid) = retry_sid
            && let Some(service) = self.service.upgrade()
        {
            if std::env::var_os("PLICO_VIDEO_DEBUG").is_some() {
                eprintln!(
                    "airhand video waiting for first image, requesting keyframe, last seq={}",
                    self.session.last_seq.load(Ordering::Acquire)
                );
            }
            let _ = service.command(Command::Keyframe {
                sid,
                stream: DESKTOP_STREAM,
            });
        }
        if let Some(enabled) = microphone_enabled {
            self.microphone.enabled(enabled);
        }
        if let Some(enabled) = remote_microphone_enabled {
            let sid = self.session.sid.load(Ordering::Acquire);
            if sid != 0
                && let Some(service) = self.service.upgrade()
            {
                let _ = service.command(Command::Mic { sid, enabled });
            }
        }
        if let Some(settings) = quality_update {
            let sid = self.session.sid.load(Ordering::Acquire);
            if sid != 0
                && let Some(service) = self.service.upgrade()
            {
                let _ = service.command(Command::Settings {
                    sid,
                    settings: effective_settings(
                        settings,
                        self.session.visible.load(Ordering::Acquire),
                        self.session.view_limit.load(Ordering::Acquire) as u16,
                        self.session.window_hidden.load(Ordering::Acquire),
                    ),
                });
            }
        }
        wake();
        Ok(())
    }
}

fn retain_supported_codec(
    mut requested: QualitySettings,
    current: QualitySettings,
    local: &[Codec],
    remote: &[Codec],
) -> QualitySettings {
    if !codec_supported_by_both(requested.codec, local, remote) {
        requested.codec = current.codec;
    }
    requested
}

pub(crate) fn codec_supported_by_both(codec: Codec, local: &[Codec], remote: &[Codec]) -> bool {
    local.contains(&codec)
        && if remote.is_empty() {
            codec == Codec::H264
        } else {
            remote.contains(&codec)
        }
}

fn available_local_codecs(failed: &[Codec]) -> Vec<Codec> {
    supported_codecs()
        .into_iter()
        .filter(|codec| !failed.contains(codec))
        .collect()
}

fn compatible_codec(requested: Codec, local: &[Codec], remote: &[Codec]) -> Codec {
    if local.contains(&requested) && remote.contains(&requested) {
        requested
    } else {
        best_codec(local, remote)
    }
}

struct DecodedCursorPacket {
    visible: bool,
    in_frame: bool,
    selection: Option<(u8, Option<CursorShape>)>,
}

fn decode_cursor_packet(packet: &[u8]) -> Option<DecodedCursorPacket> {
    if Kind::of(packet) != Some(Kind::Cursor) {
        return None;
    }
    let flags = packet[1];
    let has_shape = flags & 2 != 0;
    let cached = flags & 4 != 0;
    if has_shape && cached {
        return None;
    }
    let selection = if has_shape || cached {
        let slot = packet[2];
        if slot >= CURSOR_SLOTS {
            return None;
        }
        let image = if has_shape {
            let width = u16::from_le_bytes([packet[8], packet[9]]);
            let height = u16::from_le_bytes([packet[10], packet[11]]);
            let hot_x = u16::from_le_bytes([packet[12], packet[13]]);
            let hot_y = u16::from_le_bytes([packet[14], packet[15]]);
            let rgba = media::payload(packet)?;
            let expected = usize::from(width)
                .checked_mul(usize::from(height))?
                .checked_mul(4)?;
            if width == 0
                || height == 0
                || hot_x >= width
                || hot_y >= height
                || rgba.len() != expected
            {
                return None;
            }
            Some(CursorShape {
                width,
                height,
                hot_x,
                hot_y,
                rgba: rgba.to_vec(),
            })
        } else {
            if !media::payload(packet)?.is_empty() {
                return None;
            }
            None
        };
        Some((slot, image))
    } else {
        None
    };
    Some(DecodedCursorPacket {
        visible: flags & 1 != 0,
        in_frame: flags & 8 != 0,
        selection,
    })
}

fn apply_cursor_packet(shared: &mut Shared, packet: DecodedCursorPacket) -> WakeCallback {
    let mut selected = None;
    if let Some((slot, image)) = packet.selection {
        if let Some(image) = image {
            shared.cursor_slots[usize::from(slot)] = Some(image);
        }
        if let Some(shape) = shared.cursor_slots[usize::from(slot)].clone() {
            if let Ok(image) = WidgetRasterImage::from_rgba8(
                u32::from(shape.width),
                u32::from(shape.height),
                shape.rgba.clone(),
            ) {
                shared.cursor_image = Some(image);
            }
            selected = Some((slot, shape.width, shape.height, shape.hot_x, shape.hot_y));
        }
    }
    shared.mutate(|snapshot| {
        snapshot.cursor.visible = packet.visible;
        snapshot.cursor.in_frame = packet.in_frame;
        if let Some((slot, width, height, hot_x, hot_y)) = selected {
            snapshot.cursor.slot = Some(slot);
            snapshot.cursor.width = width;
            snapshot.cursor.height = height;
            snapshot.cursor.hot_x = hot_x;
            snapshot.cursor.hot_y = hot_y;
        }
    })
}

fn apply_notice(snapshot: &mut RemoteSnapshot, notice: NoticeView) {
    match notice {
        NoticeView::CaptureRecovered => {
            if matches!(snapshot.notice, Some(RemoteNoticeState::CaptureFailed(_))) {
                snapshot.notice = None;
            }
        }
        NoticeView::AudioRecovered => {
            snapshot.remote_audio_error = None;
            if matches!(snapshot.notice, Some(RemoteNoticeState::AudioFailed(_))) {
                snapshot.notice = None;
            }
        }
        NoticeView::MissingPermissions {
            screen: false,
            input: false,
        } => {
            if matches!(
                snapshot.notice,
                Some(
                    RemoteNoticeState::MissingPermissions { .. }
                        | RemoteNoticeState::AndroidNoInput
                        | RemoteNoticeState::WaylandPermission
                )
            ) {
                snapshot.notice = None;
            }
        }
        NoticeView::MissingPermissions { .. } if snapshot.platform == Some(Platform::Android) => {
            snapshot.notice = Some(RemoteNoticeState::AndroidNoInput);
        }
        NoticeView::MissingPermissions { .. } if snapshot.platform == Some(Platform::Linux) => {
            snapshot.notice = Some(RemoteNoticeState::WaylandPermission);
        }
        NoticeView::MissingPermissions { screen, input } => {
            snapshot.notice = Some(RemoteNoticeState::MissingPermissions { screen, input });
        }
        NoticeView::AudioFailed { detail } => {
            snapshot.remote_audio_error = Some(detail.clone());
            if snapshot.notice.is_none()
                || matches!(snapshot.notice, Some(RemoteNoticeState::AudioFailed(_)))
            {
                snapshot.notice = Some(RemoteNoticeState::AudioFailed(detail));
            }
        }
        NoticeView::Awdl { .. } | NoticeView::WindowsToGo => {}
        NoticeView::NoDisplays => snapshot.notice = Some(RemoteNoticeState::NoDisplays),
        NoticeView::Wayland => snapshot.notice = Some(RemoteNoticeState::Wayland),
        NoticeView::CaptureFailed { detail } => {
            snapshot.notice = Some(RemoteNoticeState::CaptureFailed(detail));
        }
    }
}

fn should_retry_without_resume(
    problem: Option<&Problem>,
    resume: Option<ResumeToken>,
    connected_once: bool,
) -> bool {
    problem == Some(&Problem::Kicked) && resume.is_some() && !connected_once
}

fn should_retry_connect_failure(problem: &Problem, connected_once: bool) -> bool {
    connected_once || *problem == Problem::HostOffline
}

fn invalidate_closed_session(session: &SessionState) {
    session.sid.store(0, Ordering::Release);
    session.generation.fetch_add(1, Ordering::AcqRel);
}

fn apply_microphone_report(
    snapshot: &mut RemoteSnapshot,
    result: Result<(), String>,
    foreground: bool,
) -> bool {
    snapshot.mic_error = result.err();
    snapshot.mic_error.is_none()
        && snapshot.mic_enabled
        && foreground
        && snapshot.mic_state == Some(MicState::Ready)
}

fn apply_audio_preference(snapshot: &mut RemoteSnapshot, enabled: bool) {
    snapshot.audio_enabled = enabled;
    if !enabled {
        snapshot.audio_error = None;
        snapshot.remote_audio_error = None;
        if matches!(snapshot.notice, Some(RemoteNoticeState::AudioFailed(_))) {
            snapshot.notice = None;
        }
    }
}

fn apply_mic_preference(snapshot: &mut RemoteSnapshot, enabled: bool) {
    snapshot.mic_enabled = enabled;
    if enabled {
        snapshot.mic_error = None;
    }
}

fn clear_notice(shared: &mut Shared) -> WakeCallback {
    shared.mutate(|snapshot| snapshot.notice = None)
}

fn apply_failure(snapshot: &mut RemoteSnapshot, reason: Problem, retry: bool) {
    if matches!(&reason, Problem::Kicked | Problem::CodeChanged) {
        snapshot.resume = None;
    }
    let waiting = reason == Problem::HostOffline;
    let give_up = matches!(
        reason,
        Problem::CodeNotFound
            | Problem::InvalidCode
            | Problem::RateLimited
            | Problem::Kicked
            | Problem::CodeChanged
            | Problem::HostKeyChanged
            | Problem::PairingRequired
            | Problem::PairingFailed
            | Problem::PairingUnavailable
            | Problem::PeerIncompatible { .. }
    );
    snapshot.retryable = retry && !give_up;
    snapshot.mouse_locked = false;
    snapshot.problem = Some(reason.clone());
    snapshot.phase = if waiting && snapshot.retryable {
        RemotePhase::Waiting
    } else if snapshot.retryable {
        RemotePhase::Reconnecting
    } else {
        RemotePhase::Failed
    };
    snapshot.status = if waiting && snapshot.retryable {
        "远端当前离线，将在上线后自动连接".into()
    } else if snapshot.retryable {
        format!("连接中断，准备自动重连：{reason}")
    } else {
        format!("连接已结束：{reason}")
    };
}

fn apply_session_failure(
    snapshot: &mut RemoteSnapshot,
    reason: Problem,
    retry: bool,
    connected_once: bool,
) {
    if !connected_once && reason != Problem::HostOffline {
        snapshot.host_name.clear();
        snapshot.host_os.clear();
    }
    apply_failure(snapshot, reason, retry);
}

fn apply_connect_result(
    snapshot: &mut RemoteSnapshot,
    host_name: String,
    host_os: String,
    safety: String,
    resume: ResumeToken,
    host_key: String,
) {
    snapshot.host_name = host_name;
    snapshot.host_os = host_os;
    snapshot.safety = safety;
    snapshot.resume = Some(resume);
    snapshot.host_key = Some(host_key);
    snapshot.retryable = false;
    snapshot.problem = None;
    if snapshot.phase == RemotePhase::Connected {
        snapshot.status = "正在接收远程桌面".into();
    } else if snapshot.phase != RemotePhase::AwaitingApproval {
        snapshot.status = "端到端会话已建立，等待远程桌面".into();
    }
}

fn combo_events(keys: &[&str]) -> Vec<InputEvent> {
    let mut events = Vec::with_capacity(keys.len() * 2);
    events.extend(keys.iter().map(|code| InputEvent::Key {
        code: (*code).to_owned(),
        down: true,
        caps_lock: None,
    }));
    events.extend(keys.iter().rev().map(|code| InputEvent::Key {
        code: (*code).to_owned(),
        down: false,
        caps_lock: None,
    }));
    events
}

fn is_remote_modifier(code: &str) -> bool {
    matches!(
        code,
        "ShiftLeft"
            | "ShiftRight"
            | "ControlLeft"
            | "ControlRight"
            | "AltLeft"
            | "AltRight"
            | "MetaLeft"
            | "MetaRight"
            | "CapsLock"
            | "Fn"
    )
}

/// Normalize native key edges to the same stream as the Tauri controller.
///
/// macOS reports Caps Lock as an alternating state edge rather than a regular
/// down/up pair. It can also omit ordinary key-up events while Command is held.
/// Turning each Caps Lock edge into a tap and flushing non-modifiers before the
/// Command release keeps the remote keyboard state from getting stuck.
fn remote_key_events(
    code: &str,
    phase: plico_renderer::KeyPhase,
    repeat: bool,
    macos: bool,
    held: &mut BTreeSet<String>,
) -> Vec<InputEvent> {
    if macos && code == "CapsLock" {
        return combo_events(&["CapsLock"]);
    }

    let down = phase == plico_renderer::KeyPhase::Down;
    if down {
        if repeat && !held.contains(code) {
            return Vec::new();
        }
        held.insert(code.to_owned());
        return vec![InputEvent::Key {
            code: code.to_owned(),
            down: true,
            caps_lock: None,
        }];
    }

    held.remove(code);
    let mut events = Vec::new();
    if macos && matches!(code, "MetaLeft" | "MetaRight") {
        let swallowed = held
            .iter()
            .filter(|held_code| !is_remote_modifier(held_code))
            .cloned()
            .collect::<Vec<_>>();
        for held_code in swallowed {
            held.remove(&held_code);
            events.push(InputEvent::Key {
                code: held_code,
                down: false,
                caps_lock: None,
            });
        }
    }
    events.push(InputEvent::Key {
        code: code.to_owned(),
        down: false,
        caps_lock: None,
    });
    events
}

fn accumulated_wheel_event(
    delta_x: f64,
    delta_y: f64,
    precise_pixels: bool,
    remainder: &mut (f64, f64),
) -> Option<InputEvent> {
    if !delta_x.is_finite() || !delta_y.is_finite() {
        return None;
    }
    // Match the Tauri/Web input path: precise pixel deltas get a small
    // sensitivity adjustment, while line deltas are already normalized to 40
    // logical pixels by Plico's native shell.
    let factor = if precise_pixels { 1.2 } else { 1.0 };
    remainder.0 += delta_x * factor;
    remainder.1 -= delta_y * factor;
    let whole_x = remainder.0.trunc();
    let whole_y = remainder.1.trunc();
    remainder.0 -= whole_x;
    remainder.1 -= whole_y;
    let dx = whole_x.clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
    let dy = whole_y.clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
    (dx != 0 || dy != 0).then_some(InputEvent::Wheel { dx, dy })
}

// AppKit in Plico 0.10.1 supplies logical keys without physical codes.
// Only translate unambiguous names and US-layout symbols for the remote surface.
#[cfg(any(target_os = "macos", test))]
fn appkit_code(key: &str) -> Option<String> {
    let code = match key {
        " " | "Space" => "Space",
        "Enter" | "Tab" | "Escape" | "Backspace" | "Delete" | "Home" | "End" | "PageUp"
        | "PageDown" | "ArrowUp" | "ArrowDown" | "ArrowLeft" | "ArrowRight" => key,
        "-" | "_" => "Minus",
        "=" | "+" => "Equal",
        "[" | "{" => "BracketLeft",
        "]" | "}" => "BracketRight",
        "\\" | "|" => "Backslash",
        ";" | ":" => "Semicolon",
        "'" | "\"" => "Quote",
        "," | "<" => "Comma",
        "." | ">" => "Period",
        "/" | "?" => "Slash",
        "`" | "~" => "Backquote",
        _ if key.len() == 1 => {
            let ch = key.as_bytes()[0];
            if ch.is_ascii_alphabetic() {
                return Some(format!("Key{}", ch.to_ascii_uppercase() as char));
            }
            let digit = "0123456789".find(key).or_else(|| ")!@#$%^&*(".find(key))?;
            return Some(format!("Digit{digit}"));
        }
        _ => return None,
    };
    Some(code.to_owned())
}

fn logical_mouse_button(code: &str, key: &str) -> Option<MouseButton> {
    // Plico's native and web shells expose mouse history buttons as logical
    // BrowserBack/BrowserForward keys with no physical code so application
    // routers can consume them. A real keyboard browser key still has a code
    // and must continue through the ordinary remote-key path.
    if !code.is_empty() {
        return None;
    }
    match key {
        "BrowserBack" => Some(MouseButton::Back),
        "BrowserForward" => Some(MouseButton::Forward),
        _ => None,
    }
}

const DECODE_FAILURES_BEFORE_FALLBACK: u8 = 3;

struct DecoderRecovery {
    shared: Arc<Mutex<Shared>>,
    service: Weak<ControllerService>,
    session: Arc<SessionState>,
    settings: Arc<Mutex<QualitySettings>>,
    failed_codecs: Arc<Mutex<Vec<Codec>>>,
    sessions: Arc<Mutex<Vec<Weak<Mutex<Shared>>>>>,
}

struct DecoderContext {
    recovery: DecoderRecovery,
    av_sync: Arc<AvSync>,
    audio: AudioSink,
    presenter: Arc<Presenter>,
}

fn handle_decoder_failure(
    codec: Codec,
    detail: String,
    generation: u64,
    recovery: &DecoderRecovery,
) -> bool {
    if recovery.session.generation.load(Ordering::Acquire) != generation {
        return false;
    }
    if codec == Codec::H264 {
        let wake = {
            let mut state = recovery.shared.lock().unwrap();
            state.mutate(|snapshot| {
                snapshot.status = format!("H264 解码失败：{detail}");
                snapshot.notice = Some(RemoteNoticeState::VideoDecodeFailed { codec, detail });
            })
        };
        wake();
        return false;
    }

    let failures = {
        let mut failures = recovery.failed_codecs.lock().unwrap();
        if !failures.contains(&codec) {
            failures.push(codec);
        }
        failures.clone()
    };
    {
        let mut registered = recovery.sessions.lock().unwrap();
        registered.retain(|candidate| {
            let Some(candidate) = candidate.upgrade() else {
                return false;
            };
            let wake = {
                let mut state = candidate.lock().unwrap();
                state.mutate(|snapshot| snapshot.unusable_codecs = failures.clone())
            };
            wake();
            true
        });
    }

    let remote = recovery.shared.lock().unwrap().snapshot.host_codecs.clone();
    let local = available_local_codecs(&failures);
    let mut requested = recovery.settings.lock().unwrap();
    if requested.codec != codec {
        return false;
    }
    let to = compatible_codec(codec, &local, &remote);
    if to == codec {
        return false;
    }
    requested.codec = to;
    let next = *requested;
    drop(requested);
    let wake = {
        let mut state = recovery.shared.lock().unwrap();
        state.mutate(|snapshot| {
            snapshot.quality = next;
            snapshot.status = format!("解码器失败，已从 {codec:?} 切换到 {to:?}");
            snapshot.notice = Some(RemoteNoticeState::CodecFallback {
                from: codec,
                to,
                detail,
            });
        })
    };
    wake();

    let sid = recovery.session.sid.load(Ordering::Acquire);
    if sid != 0
        && let Some(service) = recovery.service.upgrade()
    {
        let _ = service.command(Command::Settings {
            sid,
            settings: effective_settings(
                next,
                recovery.session.visible.load(Ordering::Acquire),
                recovery.session.view_limit.load(Ordering::Acquire) as u16,
                recovery.session.window_hidden.load(Ordering::Acquire),
            ),
        });
        let _ = service.command(Command::Keyframe {
            sid,
            stream: DESKTOP_STREAM,
        });
    }
    true
}

// Airhand keyframes are complete, independently decodable access units.
// A quiet desktop may send nothing else until we explicitly ask for a retry.
fn check_keyframe_output<T>(
    output: anyhow::Result<Option<T>>,
    key: bool,
) -> anyhow::Result<Option<T>> {
    match output {
        Ok(None) if key => anyhow::bail!("decoder returned no image for a keyframe"),
        other => other,
    }
}

fn decode_loop(receiver: mpsc::Receiver<DecodeCommand>, context: DecoderContext) {
    let DecoderContext {
        recovery,
        av_sync,
        audio,
        presenter,
    } = context;
    let DecoderRecovery {
        shared,
        service,
        session,
        settings,
        failed_codecs,
        ..
    } = &recovery;
    let mut decoder: Option<(Codec, VideoDecoder)> = None;
    let debug = std::env::var_os("PLICO_VIDEO_DEBUG").is_some();
    let mut first_image = true;
    let mut decode_ms = 4.0;
    let mut consecutive_failure: Option<(Codec, u8)> = None;
    while let Ok(command) = receiver.recv() {
        match command {
            DecodeCommand::Stop => {
                presenter.clear();
                break;
            }
            DecodeCommand::Reset => {
                decoder = None;
                decode_ms = 4.0;
                consecutive_failure = None;
                presenter.clear();
            }
            DecodeCommand::Frame {
                packet,
                arrived,
                generation,
            } => {
                let Some(header) = VideoHeader::decode(&packet) else {
                    continue;
                };
                let Some(payload) = media::payload(&packet) else {
                    continue;
                };
                if session.generation.load(Ordering::Acquire) != generation {
                    continue;
                }
                let codec_failed = failed_codecs.lock().unwrap().contains(&header.codec);
                let codec_still_requested = settings.lock().unwrap().codec == header.codec;
                if codec_failed && !codec_still_requested {
                    continue;
                }
                if decoder
                    .as_ref()
                    .is_none_or(|(codec, _)| *codec != header.codec)
                {
                    first_image = true;
                    consecutive_failure = None;
                    if debug {
                        eprintln!(
                            "airhand video first packet: {:?} seq={} key={} {}x{} bytes={}",
                            header.codec,
                            header.seq,
                            header.key,
                            header.width,
                            header.height,
                            payload.len()
                        );
                    }
                    match VideoDecoder::open(header.codec) {
                        Ok(opened) => decoder = Some((header.codec, opened)),
                        Err(error) => {
                            handle_decoder_failure(
                                header.codec,
                                format!("无法打开解码器：{error:#}"),
                                generation,
                                &recovery,
                            );
                            continue;
                        }
                    }
                }
                let active_decoder = &mut decoder.as_mut().unwrap().1;
                let queued_ms = arrived.elapsed().as_secs_f64() * 1_000.0;
                let timing =
                    av_sync.video_timing(header.capture_us, arrived, decode_ms + queued_ms);
                if let Some(extra) = timing.extra_audio_ms {
                    audio.extra_delay(extra);
                }
                if session.generation.load(Ordering::Acquire) != generation {
                    continue;
                }
                let decoding = Instant::now();
                let output = active_decoder.decode(payload, header.key);
                if session.generation.load(Ordering::Acquire) != generation {
                    continue;
                }
                match check_keyframe_output(output, header.key) {
                    Ok(Some(frame)) => {
                        consecutive_failure = None;
                        let elapsed_ms = decoding.elapsed().as_secs_f64() * 1_000.0;
                        decode_ms += (elapsed_ms - decode_ms) * 0.1;
                        if let Ok(image) =
                            WidgetRasterImage::from_rgba8(frame.width, frame.height, frame.rgba)
                        {
                            if first_image && debug {
                                eprintln!(
                                    "airhand video first decoded image: {:?} {}x{}",
                                    header.codec, frame.width, frame.height
                                );
                                first_image = false;
                            }
                            presenter.push(Presentation {
                                image,
                                width: frame.width,
                                height: frame.height,
                                due: timing.due,
                                generation,
                                sync: av_sync.stats(),
                            });
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        if debug {
                            eprintln!(
                                "airhand video decode failed: {:?} seq={} key={} {error:#}",
                                header.codec, header.seq, header.key
                            );
                        }
                        let failures = match consecutive_failure {
                            Some((codec, failures)) if codec == header.codec => {
                                failures.saturating_add(1)
                            }
                            _ => 1,
                        };
                        consecutive_failure = Some((header.codec, failures));
                        let wake = {
                            let mut state = shared.lock().unwrap();
                            state.mutate(|snapshot| {
                                snapshot.status = format!(
                                    "{:?} 解码失败（{failures}/{DECODE_FAILURES_BEFORE_FALLBACK}）：{error:#}",
                                    header.codec
                                )
                            })
                        };
                        wake();
                        let sid = session.sid.load(Ordering::Acquire);
                        // A codec switch requests its own keyframe. Bound retries
                        // even when there is no fallback codec left.
                        if failures < DECODE_FAILURES_BEFORE_FALLBACK
                            && !session.window_hidden.load(Ordering::Acquire)
                            && sid != 0
                            && let Some(service) = service.upgrade()
                        {
                            let _ = service.command(Command::Keyframe {
                                sid,
                                stream: DESKTOP_STREAM,
                            });
                        }
                        if failures >= DECODE_FAILURES_BEFORE_FALLBACK
                            && handle_decoder_failure(
                                header.codec,
                                format!("{error:#}"),
                                generation,
                                &recovery,
                            )
                        {
                            decoder = None;
                            consecutive_failure = None;
                        }
                    }
                }
            }
        }
    }
}

fn presentation_loop(
    presenter: Arc<Presenter>,
    shared: Arc<Mutex<Shared>>,
    session: Arc<SessionState>,
) {
    let mut state = presenter.state.lock().unwrap();
    while !state.stop {
        let now = Instant::now();
        let Some(presentation) = state.pending.take_due(now) else {
            state = match state.pending.next_deadline() {
                Some(due) => presenter.changed.wait_timeout(state, due - now).unwrap().0,
                None => presenter.changed.wait(state).unwrap(),
            };
            continue;
        };
        drop(state);
        if session.generation.load(Ordering::Acquire) == presentation.generation {
            let wake = {
                let mut shared = shared.lock().unwrap();
                if let FirstImage::Waiting { start, .. } = shared.first_image
                    && std::env::var_os("PLICO_VIDEO_DEBUG").is_some()
                {
                    eprintln!(
                        "airhand video first image ready for display: {}x{} after {} ms",
                        presentation.width,
                        presentation.height,
                        start.elapsed().as_millis()
                    );
                }
                shared.first_image = FirstImage::Ready;
                shared.frame = Some(presentation.image);
                shared.mutate(|snapshot| {
                    snapshot.width = presentation.width;
                    snapshot.height = presentation.height;
                    snapshot.frames = snapshot.frames.saturating_add(1);
                    if matches!(
                        snapshot.notice,
                        Some(RemoteNoticeState::VideoDecodeFailed { .. })
                    ) {
                        snapshot.notice = None;
                    }
                    snapshot.status = "远程桌面实时画面".into();
                    snapshot.av_skew_ms = presentation.sync.skew_ms;
                    snapshot.av_video_delay_ms = presentation.sync.video_delay_ms;
                    snapshot.av_extra_audio_ms = presentation.sync.extra_audio_ms;
                })
            };
            wake();
        }
        state = presenter.state.lock().unwrap();
    }
}

pub struct RemoteSurface {
    shared: Arc<Mutex<Shared>>,
    service: Weak<ControllerService>,
    session: Arc<SessionState>,
    revision: u64,
    geometry: WidgetGeometry,
    cursor_hidden: bool,
    last_pointer: Option<(f64, f64)>,
    delta_fraction: (f64, f64),
    wheel_fraction: (f64, f64),
    view_mode: ViewMode,
    pan: (f32, f32),
    enhance_id: ShaderEffectId,
    cursor_visibility: CursorVisibilityControl,
    cursor_position: Option<(f64, f64)>,
    pointer_inside: bool,
    /// Effective remote cursor state. A shown update is deferred while a mouse
    /// button is held so games cannot bounce relative mode during camera drag.
    remote_cursor_hidden: bool,
    /// Native button bitset from the latest pointer event.
    held_pointer_buttons: u32,
    view_limit: ViewLimitSink,
    last_view_limit: Option<u16>,
    relative_suppressed: Arc<AtomicBool>,
    escape_hold_generation: Arc<AtomicU64>,
    lock_shortcut_held: bool,
    /// Keys believed to be down on the remote side. macOS can omit ordinary
    /// key-up events while Command is held, so releasing Command flushes them.
    held_keys: BTreeSet<String>,
    #[cfg(all(target_os = "linux", feature = "gpu-video"))]
    gpu_control: Arc<GpuVideoControl>,
    #[cfg(all(target_os = "linux", feature = "gpu-video"))]
    gpu_context: Option<GpuContext>,
    #[cfg(all(target_os = "linux", feature = "gpu-video"))]
    gpu: Option<GpuRemoteVideo>,
}

#[cfg(all(target_os = "linux", feature = "gpu-video"))]
struct GpuRemoteVideo {
    player: GpuPlayer,
    surface: GpuVideoSurface,
    config: GpuVideoConfig,
    _stream: Arc<LiveStream>,
    owner: u64,
    control: Arc<GpuVideoControl>,
    announced: bool,
}

#[cfg(all(target_os = "linux", feature = "gpu-video"))]
impl Drop for GpuRemoteVideo {
    fn drop(&mut self) {
        self.control.release(self.owner, false);
    }
}

pub struct GridSession {
    pub id: u64,
    label: String,
    shared: Arc<Mutex<Shared>>,
    view_limit: ViewLimitSink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GridAction {
    Select(u64),
    Close(u64),
    Add,
}

struct RemoteGridSurface {
    sessions: Vec<GridSession>,
    add_label: String,
    revisions: Vec<u64>,
    view_limits: Vec<Option<u16>>,
    geometry: WidgetGeometry,
    action: Option<GridAction>,
}

enum SurfaceTarget {
    Session(Box<RemoteSurface>),
    Grid(Box<RemoteGridSurface>),
}

impl SurfaceTarget {
    fn set_gpu_context(&mut self, context: Option<GpuContext>) {
        match self {
            Self::Session(surface) => surface.set_gpu_context(context),
            Self::Grid(_) => {}
        }
    }

    fn set_wake_callback(&mut self, wake: WakeCallback) {
        match self {
            Self::Session(surface) => surface.set_wake_callback(wake),
            Self::Grid(grid) => {
                for session in &grid.sessions {
                    session.shared.lock().unwrap().wake = wake.clone();
                }
            }
        }
    }

    fn poll_async_changes(&mut self) -> WidgetChanges {
        match self {
            Self::Session(surface) => surface.poll_async_changes(),
            Self::Grid(grid) => grid.poll_async_changes(),
        }
    }

    fn layout_changed(&mut self, geometry: WidgetGeometry) {
        match self {
            Self::Session(surface) => surface.layout_changed(geometry),
            Self::Grid(grid) => grid.layout_changed(geometry),
        }
    }

    fn paint(&mut self, cx: &mut PaintContext<'_>) {
        match self {
            Self::Session(surface) => surface.paint(cx),
            Self::Grid(grid) => grid.paint(cx),
        }
    }

    fn handle_event(&mut self, event: &UiEvent) -> WidgetEventResult {
        match self {
            Self::Session(surface) => surface.handle_event(event),
            Self::Grid(grid) => grid.handle_event(event),
        }
    }

    fn focus_changed(&mut self, focused: bool) -> WidgetChanges {
        match self {
            Self::Session(surface) => surface.focus_changed(focused),
            Self::Grid(_) => WidgetChanges::empty(),
        }
    }
}

struct SwitchState {
    target: SurfaceTarget,
    wake: WakeCallback,
    generation: u64,
    geometry: WidgetGeometry,
    gpu_context: Option<GpuContext>,
}

/// 固定注册给 Plico 的原生 surface，在切换标签时把事件和绘制转发给当前会话。
pub struct SwitchingRemoteSurface {
    state: Arc<Mutex<SwitchState>>,
    generation: u64,
}

#[derive(Clone)]
pub struct RemoteSurfaceSelector {
    state: Arc<Mutex<SwitchState>>,
}

impl SwitchingRemoteSurface {
    // The selector and widget are two handles owned by the same UI thread. Arc is
    // retained because Plico's callback handles are Arc-based; the GPU engine itself
    // is intentionally thread-affine and never crosses this boundary.
    #[allow(clippy::arc_with_non_send_sync)]
    pub fn new(surface: RemoteSurface) -> (Self, RemoteSurfaceSelector) {
        let state = Arc::new(Mutex::new(SwitchState {
            target: SurfaceTarget::Session(Box::new(surface)),
            wake: Arc::new(|| {}),
            generation: 0,
            geometry: WidgetGeometry::default(),
            gpu_context: None,
        }));
        (
            Self {
                state: state.clone(),
                generation: 0,
            },
            RemoteSurfaceSelector { state },
        )
    }

    #[doc(hidden)]
    #[allow(clippy::arc_with_non_send_sync)]
    pub fn preview_grid(count: usize) -> Self {
        let palette = [[36_u8, 48, 82], [63, 40, 86], [25, 73, 76], [79, 55, 35]];
        let sessions = (0..count.max(1))
            .map(|index| {
                let (width, height) = (640_u32, 360_u32);
                let mut rgba = vec![0; (width * height * 4) as usize];
                let base = palette[index % palette.len()];
                for y in 0..height {
                    for x in 0..width {
                        let offset = ((y * width + x) * 4) as usize;
                        let panel = x > 55 && x < width - 55 && y > 52 && y < height - 48;
                        let bar = panel && y < 84;
                        let color = if bar {
                            [32, 36, 48]
                        } else if panel {
                            [226, 230, 238]
                        } else {
                            base
                        };
                        rgba[offset..offset + 4]
                            .copy_from_slice(&[color[0], color[1], color[2], 255]);
                    }
                }
                let frame = WidgetRasterImage::from_rgba8(width, height, rgba).unwrap();
                let shared = Arc::new(Mutex::new(shared_for_preview(frame)));
                GridSession {
                    id: index as u64 + 1,
                    label: format!(
                        "{} · Live",
                        ["Studio", "Laptop", "Server", "Lab"][index % 4]
                    ),
                    shared,
                    view_limit: ViewLimitSink::default(),
                }
            })
            .collect::<Vec<_>>();
        let revisions = vec![0; sessions.len()];
        Self {
            state: Arc::new(Mutex::new(SwitchState {
                target: SurfaceTarget::Grid(Box::new(RemoteGridSurface {
                    sessions,
                    add_label: "添加设备".into(),
                    revisions,
                    view_limits: vec![None; count.max(1)],
                    geometry: WidgetGeometry::default(),
                    action: None,
                })),
                wake: Arc::new(|| {}),
                generation: 0,
                geometry: WidgetGeometry::default(),
                gpu_context: None,
            })),
            generation: 0,
        }
    }

    #[doc(hidden)]
    pub fn preview_enhanced(level: EnhanceLevel) -> Self {
        let (width, height) = (320_u32, 180_u32);
        let mut rgba = vec![0_u8; width as usize * height as usize * 4];
        for y in 0..height {
            for x in 0..width {
                let offset = ((y * width + x) * 4) as usize;
                let checker = ((x / 20 + y / 20) % 2) as u8;
                let grid = x % 40 == 0 || y % 40 == 0;
                let panel = (28..292).contains(&x) && (38..142).contains(&y);
                let line = (52..54).contains(&y) || (76..78).contains(&y);
                let color = if line && panel {
                    [246, 248, 255]
                } else if grid {
                    [96, 103, 132]
                } else if panel {
                    [if checker == 0 { 31 } else { 38 }, 43, 61]
                } else {
                    [10, 12, 20]
                };
                rgba[offset..offset + 4].copy_from_slice(&[color[0], color[1], color[2], 255]);
            }
        }
        let frame = WidgetRasterImage::from_rgba8(width, height, rgba).unwrap();
        let mut shared = shared_for_preview(frame);
        shared.enhance = level;
        shared.local_cursor = true;
        let surface = RemoteSurface {
            shared: Arc::new(Mutex::new(shared)),
            service: Weak::new(),
            session: Arc::new(SessionState {
                sid: AtomicU32::new(0),
                last_seq: AtomicU32::new(0),
                generation: AtomicU64::new(0),
                audio_packets: AtomicU64::new(0),
                connected_once: AtomicBool::new(false),
                visible: AtomicBool::new(true),
                window_hidden: Arc::default(),
                foreground: AtomicBool::new(true),
                grid: AtomicBool::new(false),
                view_limit: AtomicU32::new(0),
            }),
            revision: 0,
            geometry: WidgetGeometry::default(),
            cursor_hidden: false,
            last_pointer: None,
            delta_fraction: (0., 0.),
            wheel_fraction: (0., 0.),
            view_mode: ViewMode::Fit,
            pan: (0., 0.),
            enhance_id: ShaderEffectId::new(),
            cursor_visibility: CursorVisibilityControl::default(),
            cursor_position: None,
            pointer_inside: false,
            remote_cursor_hidden: false,
            held_pointer_buttons: 0,
            view_limit: ViewLimitSink::default(),
            last_view_limit: None,
            relative_suppressed: Arc::new(AtomicBool::new(false)),
            escape_hold_generation: Arc::new(AtomicU64::new(0)),
            lock_shortcut_held: false,
            held_keys: BTreeSet::new(),
            #[cfg(all(target_os = "linux", feature = "gpu-video"))]
            gpu_control: Arc::new(GpuVideoControl::new()),
            #[cfg(all(target_os = "linux", feature = "gpu-video"))]
            gpu_context: None,
            #[cfg(all(target_os = "linux", feature = "gpu-video"))]
            gpu: None,
        };
        Self::new(surface).0
    }
}

#[doc(hidden)]
fn shared_for_preview(frame: WidgetRasterImage) -> Shared {
    Shared {
        frame: Some(frame),
        first_image: FirstImage::default(),
        cursor_image: None,
        revision: 0,
        snapshot: RemoteSnapshot::default(),
        wake: Arc::new(|| {}),
        cursor_slots: vec![None; usize::from(CURSOR_SLOTS)],
        view_mode: ViewMode::Fit,
        enhance: EnhanceLevel::Off,
        local_cursor: true,
    }
}

impl RemoteSurfaceSelector {
    pub fn select(&self, mut surface: RemoteSurface) {
        let wake = {
            let mut state = self.state.lock().unwrap();
            if let SurfaceTarget::Session(previous) = &state.target {
                previous.cursor_visibility.set_hidden(false);
                previous.cursor_visibility.set_relative(false);
            }
            surface.cursor_visibility.set_hidden(false);
            surface.cursor_visibility.set_relative(false);
            surface.set_wake_callback(state.wake.clone());
            surface.layout_changed(state.geometry);
            surface.set_gpu_context(state.gpu_context.clone());
            state.target = SurfaceTarget::Session(Box::new(surface));
            state.generation = state.generation.wrapping_add(1);
            state.wake.clone()
        };
        wake();
    }

    pub fn select_grid(&self, sessions: Vec<GridSession>, add_label: String) {
        let wake = {
            let mut state = self.state.lock().unwrap();
            if let SurfaceTarget::Session(previous) = &state.target {
                previous.cursor_visibility.set_hidden(false);
                previous.cursor_visibility.set_relative(false);
            }
            let revisions = sessions
                .iter()
                .map(|session| session.shared.lock().unwrap().revision)
                .collect();
            let mut target = SurfaceTarget::Grid(Box::new(RemoteGridSurface {
                view_limits: vec![None; sessions.len()],
                sessions,
                add_label,
                revisions,
                geometry: WidgetGeometry::default(),
                action: None,
            }));
            target.set_wake_callback(state.wake.clone());
            target.layout_changed(state.geometry);
            state.target = target;
            state.generation = state.generation.wrapping_add(1);
            state.wake.clone()
        };
        wake();
    }

    pub fn take_grid_action(&self) -> Option<GridAction> {
        let mut state = self.state.lock().unwrap();
        match &mut state.target {
            SurfaceTarget::Grid(grid) => grid.action.take(),
            SurfaceTarget::Session(_) => None,
        }
    }
}

impl Widget for SwitchingRemoteSurface {
    fn set_gpu_context(&mut self, context: Option<GpuContext>) {
        let mut state = self.state.lock().unwrap();
        state.gpu_context = context.clone();
        state.target.set_gpu_context(context);
    }

    fn set_wake_callback(&mut self, wake: WakeCallback) {
        let mut state = self.state.lock().unwrap();
        state.wake = wake.clone();
        state.target.set_wake_callback(wake);
    }

    fn poll_async_changes(&mut self) -> WidgetChanges {
        let mut state = self.state.lock().unwrap();
        let switched = state.generation != self.generation;
        self.generation = state.generation;
        let changes = state.target.poll_async_changes();
        if switched {
            changes | WidgetChanges::REDRAW
        } else {
            changes
        }
    }

    fn layout_changed(&mut self, geometry: WidgetGeometry) {
        let mut state = self.state.lock().unwrap();
        state.geometry = geometry;
        state.target.layout_changed(geometry);
    }

    fn paint(&mut self, cx: &mut PaintContext<'_>) {
        self.state.lock().unwrap().target.paint(cx);
    }

    fn handle_event(&mut self, event: &UiEvent) -> WidgetEventResult {
        self.state.lock().unwrap().target.handle_event(event)
    }

    fn focus_changed(&mut self, focused: bool) -> WidgetChanges {
        self.state.lock().unwrap().target.focus_changed(focused)
    }
}

fn grid_shape(count: usize) -> (usize, usize) {
    let columns = match count {
        0 | 1 => 1,
        2..=4 => 2,
        5..=9 => 3,
        _ => 4,
    };
    (columns, count.max(1).div_ceil(columns))
}

impl RemoteGridSurface {
    const GAP: f32 = 10.;
    const LABEL_HEIGHT: f32 = 28.;

    fn cell_rect(&self, index: usize) -> [f32; 4] {
        // Tauri always appends one "Add device" tile to the live sessions.
        let (columns, rows) = grid_shape(self.sessions.len() + 1);
        let [width, height] = self.geometry.content_size;
        let cell_width =
            ((width - Self::GAP * (columns.saturating_sub(1)) as f32) / columns as f32).max(0.);
        let cell_height =
            ((height - Self::GAP * (rows.saturating_sub(1)) as f32) / rows as f32).max(0.);
        let column = index % columns;
        let row = index / columns;
        [
            column as f32 * (cell_width + Self::GAP),
            row as f32 * (cell_height + Self::GAP),
            cell_width,
            cell_height,
        ]
    }

    fn action_at(&self, x: f64, y: f64) -> Option<GridAction> {
        for (index, session) in self.sessions.iter().enumerate() {
            let [left, top, width, height] = self.cell_rect(index);
            if x < f64::from(left)
                || y < f64::from(top)
                || x > f64::from(left + width)
                || y > f64::from(top + height)
            {
                continue;
            }
            let close_left = left + (width - 36.).max(0.);
            let label_top = top + (height - Self::LABEL_HEIGHT).max(0.);
            return Some(if x >= f64::from(close_left) && y >= f64::from(label_top) {
                GridAction::Close(session.id)
            } else {
                GridAction::Select(session.id)
            });
        }
        let [left, top, width, height] = self.cell_rect(self.sessions.len());
        (x >= f64::from(left)
            && y >= f64::from(top)
            && x <= f64::from(left + width)
            && y <= f64::from(top + height))
        .then_some(GridAction::Add)
    }

    fn request_view_limits(&mut self) {
        for index in 0..self.sessions.len() {
            let [_, _, width, height] = self.cell_rect(index);
            let viewport = [width, (height - Self::LABEL_HEIGHT).max(0.)];
            let desired = {
                let shared = self.sessions[index].shared.lock().unwrap();
                current_display_size(&shared.snapshot)
                    .map(|screen| view_max_short(screen, viewport, self.geometry.device_scale))
            };
            let Some(desired) = desired else {
                continue;
            };
            if self.view_limits[index] == Some(desired) {
                continue;
            }
            self.view_limits[index] = Some(desired);
            self.sessions[index].view_limit.request(desired);
        }
    }

    fn poll_async_changes(&mut self) -> WidgetChanges {
        let mut changed = false;
        for (index, session) in self.sessions.iter().enumerate() {
            let revision = session.shared.lock().unwrap().revision;
            if self.revisions.get(index).copied() != Some(revision) {
                self.revisions[index] = revision;
                changed = true;
            }
        }
        if changed {
            self.request_view_limits();
            WidgetChanges::REDRAW
        } else {
            WidgetChanges::empty()
        }
    }

    fn layout_changed(&mut self, geometry: WidgetGeometry) {
        self.geometry = geometry;
        self.request_view_limits();
    }

    fn paint(&mut self, cx: &mut PaintContext<'_>) {
        for (index, session) in self.sessions.iter().enumerate() {
            let frame = session.shared.lock().unwrap().frame.clone();
            let [left, top, width, height] = self.cell_rect(index);
            let image_area_height = (height - Self::LABEL_HEIGHT).max(0.);
            if let Some(frame) = frame {
                let [image_width, image_height] = frame.dimensions();
                if image_width > 0 && image_height > 0 && width > 0. && image_area_height > 0. {
                    let scale =
                        (width / image_width as f32).min(image_area_height / image_height as f32);
                    let draw_width = image_width as f32 * scale;
                    let draw_height = image_height as f32 * scale;
                    cx.draw_raster_image_in(
                        &frame,
                        [
                            f64::from(left + (width - draw_width) / 2.),
                            f64::from(top + (image_area_height - draw_height) / 2.),
                            f64::from(draw_width),
                            f64::from(draw_height),
                        ],
                    );
                }
            }
            let layout = plico_renderer::text::layout_text_styled(
                cx.text(),
                Arc::from(session.label.as_str()),
                12.,
                600.,
                false,
                None,
                plico_renderer::style::TextAlign::Start,
                [241, 243, 250, 255],
                Arc::from([]),
                None,
                Some((width - 48.).max(0.)),
            );
            cx.draw_text_layout(
                &layout,
                [f64::from(left + 8.), f64::from(top + height - 21.)],
            );
            let close = plico_renderer::text::layout_text_styled(
                cx.text(),
                Arc::from("×"),
                16.,
                500.,
                false,
                None,
                plico_renderer::style::TextAlign::Center,
                [177, 183, 203, 255],
                Arc::from([]),
                None,
                Some(28.),
            );
            cx.draw_text_layout(
                &close,
                [f64::from(left + width - 32.), f64::from(top + height - 23.)],
            );
        }

        let [left, top, width, height] = self.cell_rect(self.sessions.len());
        let plus = plico_renderer::text::layout_text_styled(
            cx.text(),
            Arc::from("+"),
            28.,
            450.,
            false,
            None,
            plico_renderer::style::TextAlign::Center,
            [145, 151, 255, 255],
            Arc::from([]),
            None,
            Some(width.max(0.)),
        );
        let label = plico_renderer::text::layout_text_styled(
            cx.text(),
            Arc::from(self.add_label.as_str()),
            12.,
            600.,
            false,
            None,
            plico_renderer::style::TextAlign::Center,
            [177, 183, 203, 255],
            Arc::from([]),
            None,
            Some(width.max(0.)),
        );
        let center_y = top + height / 2.;
        cx.draw_text_layout(&plus, [f64::from(left), f64::from(center_y - 34.)]);
        cx.draw_text_layout(&label, [f64::from(left), f64::from(center_y + 7.)]);
    }

    fn handle_event(&mut self, event: &UiEvent) -> WidgetEventResult {
        if let UiEvent::Pointer(pointer) = event
            && pointer.phase == PointerPhase::Down
            && pointer.button == Some(PointerButton::Primary)
            && let Some(action) = self.action_at(pointer.position.x, pointer.position.y)
        {
            self.action = Some(action);
            return WidgetEventResult::HANDLED;
        }
        WidgetEventResult::IGNORED
    }
}

impl RemoteSurface {
    #[cfg(all(target_os = "linux", feature = "gpu-video"))]
    fn request_gpu_keyframe(&self) {
        let sid = self.session.sid.load(Ordering::Acquire);
        if sid != 0
            && let Some(service) = self.service.upgrade()
        {
            let _ = service.command(Command::Keyframe {
                sid,
                stream: DESKTOP_STREAM,
            });
        }
    }

    #[cfg(all(target_os = "linux", feature = "gpu-video"))]
    fn gpu_eligible(&self) -> bool {
        if self.gpu_context.is_none() || self.session.grid.load(Ordering::Acquire) {
            return false;
        }
        let shared = self.shared.lock().unwrap();
        shared.snapshot.phase == RemotePhase::Connected
            && shared.enhance == EnhanceLevel::Off
            && !shared.snapshot.av_sync_enabled
    }

    #[cfg(all(target_os = "linux", feature = "gpu-video"))]
    fn start_gpu_video(&mut self, config: GpuVideoConfig) -> Result<(), String> {
        let (player, mut surface) = GpuPlayer::with_options(PlayerOptions {
            width: config.width,
            height: config.height,
            muted: true,
            prefer_zero_copy: true,
            referrer: None,
            user_agent: None,
        })
        .map_err(|error| error.to_string())?;
        let stream = Arc::new(
            player
                .open_live(config.format)
                .map_err(|error| error.to_string())?,
        );
        let wake = self.shared.lock().unwrap().wake.clone();
        surface.set_wake_callback(wake);
        surface.set_gpu_context(self.gpu_context.clone());
        let owner = self.gpu_control.install(config, stream.clone());
        self.gpu = Some(GpuRemoteVideo {
            player,
            surface,
            config,
            _stream: stream,
            owner,
            control: self.gpu_control.clone(),
            announced: false,
        });
        self.request_gpu_keyframe();
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "gpu-video"))]
    fn poll_gpu_video(&mut self) -> WidgetChanges {
        let eligible = self.gpu_eligible();
        let owned = self
            .gpu
            .as_ref()
            .is_some_and(|gpu| self.gpu_control.is_owner(gpu.owner));
        if (!eligible || !owned) && self.gpu.take().is_some() {
            self.request_gpu_keyframe();
        }
        if !eligible {
            return WidgetChanges::empty();
        }
        let Some(config) = self.gpu_control.desired() else {
            return WidgetChanges::empty();
        };
        if self.gpu.as_ref().is_some_and(|gpu| gpu.config != config) {
            self.gpu.take();
        }
        if self.gpu.is_none()
            && !self.gpu_control.is_failed(config)
            && let Err(error) = self.start_gpu_video(config)
        {
            self.gpu_control.mark_failed(config);
            self.request_gpu_keyframe();
            let wake = {
                let mut shared = self.shared.lock().unwrap();
                shared.mutate(|snapshot| {
                    snapshot.status = format!("GPU 视频初始化失败，已回退软件路径：{error}");
                })
            };
            wake();
            return WidgetChanges::REDRAW;
        }

        let Some(gpu) = &mut self.gpu else {
            return WidgetChanges::empty();
        };
        let mut changes = gpu.surface.poll_async_changes();
        let snapshot = gpu.player.snapshot();
        if let Some(error) = snapshot.error {
            let owner = gpu.owner;
            self.gpu_control.release(owner, true);
            self.gpu.take();
            self.request_gpu_keyframe();
            let wake = {
                let mut shared = self.shared.lock().unwrap();
                shared.mutate(|remote| {
                    remote.status = format!("GPU 视频不可用，已回退软件解码：{error}");
                })
            };
            wake();
            return WidgetChanges::REDRAW;
        }
        if gpu.surface.has_frame() && !gpu.announced {
            gpu.announced = true;
            let decoder = snapshot.hwdec.unwrap_or_else(|| "软件解码".into());
            let wake = {
                let mut shared = self.shared.lock().unwrap();
                shared.mutate(|remote| {
                    remote.status = format!("GPU 直出实时画面 · {decoder}");
                })
            };
            wake();
            changes |= WidgetChanges::REDRAW;
        }
        changes
    }

    fn send(&self, events: Vec<InputEvent>) {
        let sid = self.session.sid.load(Ordering::Acquire);
        if sid == 0 || events.is_empty() {
            return;
        }
        if let Some(service) = self.service.upgrade() {
            let _ = service.command(Command::Input { sid, events });
        }
    }

    fn image_rect(&mut self, dimensions: [u32; 2]) -> [f32; 4] {
        let [iw, ih] = dimensions;
        let [w, h] = self.geometry.content_size;
        if iw == 0 || ih == 0 || w <= 0. || h <= 0. {
            return [0.; 4];
        }
        let scale = match self.view_mode {
            ViewMode::Fit => {
                let fit = (w / iw as f32).min(h / ih as f32);
                if (1. ..FIT_SNAP).contains(&fit) {
                    1.
                } else {
                    fit
                }
            }
            ViewMode::Original => 1.0,
        };
        let (dw, dh) = (iw as f32 * scale, ih as f32 * scale);
        let limits = (((dw - w) / 2.).max(0.), ((dh - h) / 2.).max(0.));
        self.pan.0 = self.pan.0.clamp(-limits.0, limits.0);
        self.pan.1 = self.pan.1.clamp(-limits.1, limits.1);
        [
            (w - dw) / 2. + self.pan.0,
            (h - dh) / 2. + self.pan.1,
            dw,
            dh,
        ]
    }

    fn position(&mut self, x: f64, y: f64) -> Option<(f32, f32)> {
        #[cfg(all(target_os = "linux", feature = "gpu-video"))]
        let gpu_dimensions = self
            .gpu
            .as_ref()
            .filter(|gpu| gpu.surface.has_frame())
            .map(|gpu| [gpu.config.width, gpu.config.height]);
        #[cfg(not(all(target_os = "linux", feature = "gpu-video")))]
        let gpu_dimensions: Option<[u32; 2]> = None;
        let dimensions = gpu_dimensions.or_else(|| {
            self.shared
                .lock()
                .unwrap()
                .frame
                .as_ref()
                .map(WidgetRasterImage::dimensions)
        })?;
        let [left, top, width, height] = self.image_rect(dimensions);
        if width <= 0. || height <= 0. {
            return None;
        }
        let (x, y) = (x as f32, y as f32);
        if x < left || y < top || x > left + width || y > top + height {
            return None;
        }
        let nx = (x - left) / width;
        let ny = (y - top) / height;
        Some((nx, ny))
    }

    fn sync_view_mode(&mut self, mode: ViewMode) {
        if self.view_mode != mode {
            self.view_mode = mode;
            self.pan = (0., 0.);
            self.last_pointer = None;
        }
    }

    fn request_view_limit(&mut self) {
        let desired = {
            let shared = self.shared.lock().unwrap();
            if shared.view_mode == ViewMode::Original {
                Some(0)
            } else {
                current_display_size(&shared.snapshot).map(|screen| {
                    view_max_short(
                        screen,
                        self.geometry.content_size,
                        self.geometry.device_scale,
                    )
                })
            }
        };
        let Some(desired) = desired else {
            return;
        };
        if self.last_view_limit == Some(desired) {
            return;
        }
        self.last_view_limit = Some(desired);
        self.view_limit.request(desired);
    }

    fn sync_relative_state(&mut self, cursor_visible: bool, mouse_locked: bool) -> bool {
        let shown_is_deferred =
            cursor_visible && self.remote_cursor_hidden && self.held_pointer_buttons != 0;
        self.remote_cursor_hidden = stable_remote_cursor_hidden(
            self.remote_cursor_hidden,
            !cursor_visible,
            self.held_pointer_buttons,
        );
        if cursor_visible && !shown_is_deferred {
            self.relative_suppressed.store(false, Ordering::Release);
        }
        let relative = relative_mode(
            !self.remote_cursor_hidden,
            mouse_locked,
            self.relative_suppressed.load(Ordering::Acquire),
        );
        if relative != self.cursor_hidden {
            self.cursor_hidden = relative;
            self.last_pointer = None;
            self.delta_fraction = (0., 0.);
            if !relative {
                self.cursor_visibility.set_relative(false);
            }
        }
        relative
    }

    fn set_manual_mouse_lock(&self, locked: bool) {
        self.relative_suppressed.store(false, Ordering::Release);
        let wake = {
            let mut shared = self.shared.lock().unwrap();
            if shared.snapshot.mouse_locked == locked {
                return;
            }
            shared.mutate(|snapshot| snapshot.mouse_locked = locked)
        };
        wake();
    }

    fn release_relative_mouse(&self) {
        self.relative_suppressed.store(true, Ordering::Release);
        self.cursor_visibility.set_relative(false);
        self.cursor_visibility.set_hidden(false);
        let wake = {
            let mut shared = self.shared.lock().unwrap();
            shared.mutate(|snapshot| snapshot.mouse_locked = false)
        };
        wake();
    }

    fn cancel_escape_hold(&self) {
        self.escape_hold_generation.fetch_add(1, Ordering::AcqRel);
    }

    fn start_escape_hold(&self) {
        let generation = self
            .escape_hold_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let current = self.escape_hold_generation.clone();
        let shared = self.shared.clone();
        let suppressed = self.relative_suppressed.clone();
        let cursor_visibility = self.cursor_visibility.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(1));
            if current.load(Ordering::Acquire) != generation {
                return;
            }
            suppressed.store(true, Ordering::Release);
            cursor_visibility.set_relative(false);
            cursor_visibility.set_hidden(false);
            let wake = {
                let mut shared = shared.lock().unwrap();
                if shared.snapshot.phase != RemotePhase::Connected {
                    return;
                }
                shared.mutate(|snapshot| snapshot.mouse_locked = false)
            };
            wake();
        });
    }
}

impl Widget for RemoteSurface {
    fn set_gpu_context(&mut self, context: Option<GpuContext>) {
        #[cfg(all(target_os = "linux", feature = "gpu-video"))]
        {
            if self.gpu.take().is_some() {
                self.request_gpu_keyframe();
            }
            self.gpu_context = context;
        }
        #[cfg(not(all(target_os = "linux", feature = "gpu-video")))]
        let _ = context;
    }

    fn set_wake_callback(&mut self, wake: WakeCallback) {
        self.shared.lock().unwrap().wake = wake.clone();
        #[cfg(all(target_os = "linux", feature = "gpu-video"))]
        if let Some(gpu) = &mut self.gpu {
            gpu.surface.set_wake_callback(wake);
        }
    }

    fn poll_async_changes(&mut self) -> WidgetChanges {
        #[cfg(all(target_os = "linux", feature = "gpu-video"))]
        let gpu_changes = self.poll_gpu_video();
        #[cfg(not(all(target_os = "linux", feature = "gpu-video")))]
        let gpu_changes = WidgetChanges::empty();
        let revision = self.shared.lock().unwrap().revision;
        if revision == self.revision {
            return gpu_changes;
        }
        self.revision = revision;
        gpu_changes | WidgetChanges::REDRAW
    }

    fn layout_changed(&mut self, geometry: WidgetGeometry) {
        self.geometry = geometry;
        self.cursor_visibility.set_region(geometry);
        self.request_view_limit();
    }

    fn paint(&mut self, cx: &mut PaintContext<'_>) {
        self.request_view_limit();
        let (
            frame,
            mode,
            enhance,
            cursor,
            cursor_image,
            connected,
            display_width,
            local_cursor,
            mouse_locked,
        ) = {
            let shared = self.shared.lock().unwrap();
            let display_width = shared
                .snapshot
                .displays
                .iter()
                .find(|display| display.index == shared.snapshot.current_display)
                .or_else(|| {
                    shared
                        .snapshot
                        .displays
                        .get(usize::from(shared.snapshot.current_display))
                })
                .map(|display| display.width);
            (
                shared.frame.clone(),
                shared.view_mode,
                shared.enhance,
                shared.snapshot.cursor.clone(),
                shared.cursor_image.clone(),
                shared.snapshot.phase == RemotePhase::Connected,
                display_width,
                shared.local_cursor,
                shared.snapshot.mouse_locked,
            )
        };
        self.sync_view_mode(mode);
        let mut image_target = None;
        let mut source_width = 0;
        #[cfg(all(target_os = "linux", feature = "gpu-video"))]
        let gpu_dimensions = self
            .gpu
            .as_ref()
            .filter(|gpu| gpu.surface.has_frame())
            .map(|gpu| [gpu.config.width, gpu.config.height]);
        #[cfg(not(all(target_os = "linux", feature = "gpu-video")))]
        let gpu_dimensions: Option<[u32; 2]> = None;
        if let Some(dimensions) = gpu_dimensions {
            let [left, top, width, height] = self.image_rect(dimensions);
            source_width = display_width.unwrap_or(dimensions[0]);
            image_target = Some([left, top, width, height]);
            #[cfg(all(target_os = "linux", feature = "gpu-video"))]
            if let Some(gpu) = &mut self.gpu {
                gpu.surface.paint_in(
                    cx,
                    [
                        f64::from(left),
                        f64::from(top),
                        f64::from(width),
                        f64::from(height),
                    ],
                );
            }
        } else if let Some(frame) = frame {
            let [left, top, width, height] = self.image_rect(frame.dimensions());
            source_width = display_width.unwrap_or(frame.dimensions()[0]);
            image_target = Some([left, top, width, height]);
            let target = [left, top, width, height];
            if let Some(plan) = enhancement_plan(
                enhance,
                frame.dimensions(),
                target,
                cx.size(),
                cx.device_scale(),
            ) && let Some(shader) = enhancement_shader()
            {
                cx.draw_raster_image_in(&frame, plan.source_rect);
                cx.draw_shader_effect(self.enhance_id, shader, 0., plan.values);
            } else {
                cx.draw_raster_image_in(
                    &frame,
                    [left as f64, top as f64, width as f64, height as f64],
                );
            }
        }
        let relative = self.sync_relative_state(cursor.visible, mouse_locked);
        let (hide_native, custom_visible) = cursor_presentation(
            connected,
            &cursor,
            local_cursor,
            cursor_image.is_some(),
            self.cursor_position.is_some() && image_target.is_some(),
            relative,
        );
        self.cursor_visibility
            .set_hidden(self.pointer_inside && hide_native);
        if custom_visible
            && let (Some(pointer), Some(image), Some(target)) =
                (self.cursor_position, cursor_image, image_target)
            && let Some(rect) = cursor_draw_rect(pointer, source_width, target[2], &cursor)
        {
            cx.draw_raster_image_in(&image, rect);
        }
    }

    fn handle_event(&mut self, event: &UiEvent) -> WidgetEventResult {
        if self.shared.lock().unwrap().snapshot.phase != RemotePhase::Connected {
            self.pointer_inside = false;
            self.remote_cursor_hidden = false;
            self.held_pointer_buttons = 0;
            self.cancel_escape_hold();
            self.lock_shortcut_held = false;
            self.held_keys.clear();
            self.last_pointer = None;
            self.cursor_position = None;
            self.cursor_visibility.set_hidden(false);
            self.cursor_visibility.set_relative(false);
            self.delta_fraction = (0., 0.);
            self.wheel_fraction = (0., 0.);
            return WidgetEventResult::IGNORED;
        }
        match event {
            UiEvent::Pointer(pointer) => {
                self.pointer_inside =
                    !matches!(pointer.phase, PointerPhase::Leave | PointerPhase::Cancel);
                if pointer.phase == PointerPhase::Down {
                    self.relative_suppressed.store(false, Ordering::Release);
                }
                let settle_after = matches!(pointer.phase, PointerPhase::Up | PointerPhase::Cancel);
                if !settle_after {
                    self.held_pointer_buttons = pointer.buttons;
                }
                let (cursor_visible, mouse_locked) = {
                    let shared = self.shared.lock().unwrap();
                    (shared.snapshot.cursor.visible, shared.snapshot.mouse_locked)
                };
                let relative = self.sync_relative_state(cursor_visible, mouse_locked);
                let position = (pointer.position.x, pointer.position.y);
                let mut events = Vec::new();
                if relative {
                    self.cursor_position = None;
                    self.cursor_visibility.set_hidden(true);
                    self.cursor_visibility.set_relative(true);
                    if pointer.phase == PointerPhase::Move
                        && self.cursor_visibility.consume_warp(position)
                    {
                        self.last_pointer = Some(position);
                        return WidgetEventResult::HANDLED;
                    }
                    if pointer.phase == PointerPhase::Move
                        && let Some(previous) = self.last_pointer
                        && let Some(delta) = relative_delta(
                            previous,
                            position,
                            self.geometry.device_scale,
                            &mut self.delta_fraction,
                        )
                    {
                        events.push(delta);
                    }
                    if !matches!(pointer.phase, PointerPhase::Leave | PointerPhase::Cancel) {
                        self.last_pointer = Some(position);
                    }
                } else if !matches!(pointer.phase, PointerPhase::Leave | PointerPhase::Cancel) {
                    self.cursor_visibility.set_relative(false);
                    if let Some((x, y)) = self.position(position.0, position.1) {
                        self.cursor_position = Some(position);
                        let shared = self.shared.lock().unwrap();
                        let local_cursor_allowed =
                            shared.local_cursor || !shared.snapshot.cursor.in_frame;
                        let custom = local_cursor_allowed && shared.cursor_image.is_some();
                        self.cursor_visibility
                            .set_hidden(!local_cursor_allowed || custom);
                        events.push(InputEvent::MouseMove {
                            x,
                            y,
                            stream: DESKTOP_STREAM,
                        });
                    } else {
                        self.cursor_position = None;
                        self.cursor_visibility.set_hidden(false);
                    }
                }
                if matches!(pointer.phase, PointerPhase::Down | PointerPhase::Up)
                    && let Some(button) = pointer.button.and_then(remote_button)
                {
                    events.push(InputEvent::MouseButton {
                        button,
                        down: pointer.phase == PointerPhase::Down,
                    });
                }
                if matches!(pointer.phase, PointerPhase::Leave | PointerPhase::Cancel) {
                    self.pointer_inside = false;
                    self.last_pointer = None;
                    self.cursor_position = None;
                    self.cursor_visibility.set_hidden(false);
                    self.cursor_visibility.set_relative(false);
                }
                if pointer.phase == PointerPhase::Cancel {
                    self.held_keys.clear();
                    events.push(InputEvent::ReleaseAll);
                }
                self.send(events);
                if settle_after {
                    self.held_pointer_buttons = if pointer.phase == PointerPhase::Cancel {
                        0
                    } else {
                        pointer.buttons
                    };
                    self.sync_relative_state(cursor_visible, mouse_locked);
                }
                let wake = {
                    let mut shared = self.shared.lock().unwrap();
                    (shared.snapshot.pointer_buttons != self.held_pointer_buttons).then(|| {
                        shared.mutate(|snapshot| {
                            snapshot.pointer_buttons = self.held_pointer_buttons;
                        })
                    })
                };
                if let Some(wake) = wake {
                    wake();
                }
                WidgetEventResult::HANDLED
            }
            UiEvent::Wheel(wheel) => {
                let (frame, mode) = {
                    let shared = self.shared.lock().unwrap();
                    (shared.frame.clone(), shared.view_mode)
                };
                self.sync_view_mode(mode);
                if mode == ViewMode::Original
                    && let Some(frame) = frame
                {
                    let [iw, ih] = frame.dimensions();
                    let [w, h] = self.geometry.content_size;
                    if iw as f32 > w || ih as f32 > h {
                        let horizontal = if wheel.modifiers.shift() && wheel.delta_x == 0. {
                            wheel.delta_y
                        } else {
                            wheel.delta_x
                        };
                        self.pan.0 -= horizontal as f32;
                        if !wheel.modifiers.shift() || wheel.delta_x != 0. {
                            self.pan.1 -= wheel.delta_y as f32;
                        }
                        self.image_rect(frame.dimensions());
                        return WidgetEventResult::HANDLED;
                    }
                }
                if let Some(event) = accumulated_wheel_event(
                    wheel.delta_x,
                    wheel.delta_y,
                    wheel.delta_mode == plico_renderer::WheelDeltaMode::Pixel,
                    &mut self.wheel_fraction,
                ) {
                    self.send(vec![event]);
                }
                WidgetEventResult::HANDLED
            }
            UiEvent::Key(key)
                if logical_mouse_button(&key.code, &key.key_without_modifiers).is_some() =>
            {
                let button = logical_mouse_button(&key.code, &key.key_without_modifiers)
                    .expect("guard accepted a logical mouse button");
                let down = key.phase == plico_renderer::KeyPhase::Down;
                let mask = match button {
                    MouseButton::Back => 1 << 4,
                    MouseButton::Forward => 1 << 5,
                    _ => unreachable!("logical history button mapping returned another button"),
                };
                if down {
                    self.held_pointer_buttons |= mask;
                } else {
                    self.held_pointer_buttons &= !mask;
                }
                self.send(vec![InputEvent::MouseButton { button, down }]);
                let (cursor_visible, mouse_locked) = {
                    let shared = self.shared.lock().unwrap();
                    (shared.snapshot.cursor.visible, shared.snapshot.mouse_locked)
                };
                self.sync_relative_state(cursor_visible, mouse_locked);
                WidgetEventResult::handled_consuming_key_text()
            }
            #[cfg(target_os = "macos")]
            UiEvent::Key(key) if key.code.is_empty() => {
                let Some(code) = appkit_code(&key.key_without_modifiers) else {
                    return WidgetEventResult::IGNORED;
                };
                let mut physical = key.clone();
                physical.code = code;
                self.handle_event(&UiEvent::Key(physical))
            }
            #[cfg(target_os = "macos")]
            UiEvent::ModifiersChanged(mods) => {
                use plico_renderer::KeyPhase;
                let mut events = Vec::new();
                for (code, down) in [
                    ("ShiftLeft", mods.shift()),
                    ("ControlLeft", mods.control()),
                    ("AltLeft", mods.alt()),
                    ("MetaLeft", mods.meta()),
                ] {
                    if down != self.held_keys.contains(code) {
                        let phase = if down { KeyPhase::Down } else { KeyPhase::Up };
                        events.extend(remote_key_events(
                            code,
                            phase,
                            false,
                            true,
                            &mut self.held_keys,
                        ));
                    }
                }
                self.send(events);
                WidgetEventResult::HANDLED
            }
            UiEvent::Key(key) if !key.code.is_empty() => {
                let lock_shortcut = key.code == "KeyM"
                    && key.modifiers.control()
                    && key.modifiers.alt()
                    && key.modifiers.shift()
                    && !key.modifiers.meta();
                if key.phase == plico_renderer::KeyPhase::Up
                    && key.code == "KeyM"
                    && self.lock_shortcut_held
                {
                    self.lock_shortcut_held = false;
                    return WidgetEventResult::handled_consuming_key_text();
                }
                if key.phase == plico_renderer::KeyPhase::Down && lock_shortcut {
                    self.lock_shortcut_held = true;
                    if !key.repeat {
                        let (cursor_visible, mouse_locked) = {
                            let shared = self.shared.lock().unwrap();
                            (shared.snapshot.cursor.visible, shared.snapshot.mouse_locked)
                        };
                        let relative = relative_mode(
                            cursor_visible,
                            mouse_locked,
                            self.relative_suppressed.load(Ordering::Acquire),
                        );
                        if relative {
                            self.release_relative_mouse();
                        } else {
                            self.set_manual_mouse_lock(true);
                        }
                    }
                    return WidgetEventResult::handled_consuming_key_text();
                }
                let (cursor_visible, mouse_locked) = {
                    let shared = self.shared.lock().unwrap();
                    (shared.snapshot.cursor.visible, shared.snapshot.mouse_locked)
                };
                let relative = relative_mode(
                    cursor_visible,
                    mouse_locked,
                    self.relative_suppressed.load(Ordering::Acquire),
                );
                if key.code == "Escape" && relative {
                    match key.phase {
                        plico_renderer::KeyPhase::Down if key.repeat => {
                            return WidgetEventResult::handled_consuming_key_text();
                        }
                        plico_renderer::KeyPhase::Down => self.start_escape_hold(),
                        plico_renderer::KeyPhase::Up => self.cancel_escape_hold(),
                    }
                }
                let events = remote_key_events(
                    &key.code,
                    key.phase,
                    key.repeat,
                    cfg!(target_os = "macos"),
                    &mut self.held_keys,
                );
                self.send(events);
                WidgetEventResult::handled_consuming_key_text()
            }
            UiEvent::Focus(false) => {
                self.pointer_inside = false;
                self.held_pointer_buttons = 0;
                self.cancel_escape_hold();
                self.lock_shortcut_held = false;
                self.held_keys.clear();
                self.set_manual_mouse_lock(false);
                self.relative_suppressed.store(true, Ordering::Release);
                self.last_pointer = None;
                self.cursor_position = None;
                self.cursor_visibility.set_hidden(false);
                self.cursor_visibility.set_relative(false);
                self.delta_fraction = (0., 0.);
                self.wheel_fraction = (0., 0.);
                self.send(vec![InputEvent::ReleaseAll]);
                WidgetEventResult::HANDLED
            }
            _ => WidgetEventResult::IGNORED,
        }
    }

    fn focus_changed(&mut self, focused: bool) -> WidgetChanges {
        if !focused {
            let _ = self.handle_event(&UiEvent::Focus(false));
        }
        WidgetChanges::empty()
    }
}

fn relative_delta(
    previous: (f64, f64),
    current: (f64, f64),
    device_scale: f64,
    fraction: &mut (f64, f64),
) -> Option<InputEvent> {
    let scale = if device_scale.is_finite() && device_scale > 0. {
        device_scale
    } else {
        1.
    };
    fraction.0 += (current.0 - previous.0) * scale;
    fraction.1 += (current.1 - previous.1) * scale;
    let dx = fraction.0.trunc().clamp(i32::MIN as f64, i32::MAX as f64) as i32;
    let dy = fraction.1.trunc().clamp(i32::MIN as f64, i32::MAX as f64) as i32;
    if dx == 0 && dy == 0 {
        return None;
    }
    fraction.0 -= f64::from(dx);
    fraction.1 -= f64::from(dy);
    Some(InputEvent::MouseDelta { dx, dy })
}

fn cursor_draw_rect(
    pointer: (f64, f64),
    source_width: u32,
    target_width: f32,
    cursor: &RemoteCursorSnapshot,
) -> Option<[f64; 4]> {
    if source_width == 0
        || target_width <= 0.
        || cursor.width == 0
        || cursor.height == 0
        || cursor.hot_x >= cursor.width
        || cursor.hot_y >= cursor.height
    {
        return None;
    }
    let maximum = 128. / f64::from(cursor.width.max(cursor.height));
    let scale = (f64::from(target_width) / f64::from(source_width))
        .clamp(0.35, 2.)
        .min(maximum);
    let width = f64::from(cursor.width) * scale;
    let height = f64::from(cursor.height) * scale;
    Some([
        pointer.0 - f64::from(cursor.hot_x) * scale,
        pointer.1 - f64::from(cursor.hot_y) * scale,
        width,
        height,
    ])
}

fn cursor_presentation(
    connected: bool,
    cursor: &RemoteCursorSnapshot,
    local_cursor: bool,
    has_shape: bool,
    pointer_over_frame: bool,
    relative: bool,
) -> (bool, bool) {
    if !connected {
        return (false, false);
    }
    if relative {
        return (true, false);
    }
    let local_cursor_allowed = local_cursor || !cursor.in_frame;
    let draw_custom = cursor.visible && local_cursor_allowed && has_shape && pointer_over_frame;
    let hide_native = !local_cursor_allowed || draw_custom;
    (hide_native, draw_custom)
}

fn relative_mode(cursor_visible: bool, mouse_locked: bool, suppressed: bool) -> bool {
    mouse_locked || (!cursor_visible && !suppressed)
}

fn stable_remote_cursor_hidden(current: bool, hidden_now: bool, held_buttons: u32) -> bool {
    hidden_now || (current && held_buttons != 0)
}

fn remote_button(button: PointerButton) -> Option<MouseButton> {
    match button {
        PointerButton::Primary => Some(MouseButton::Left),
        PointerButton::Secondary => Some(MouseButton::Right),
        PointerButton::Auxiliary => Some(MouseButton::Middle),
        PointerButton::Other(4) => Some(MouseButton::Back),
        PointerButton::Other(5) => Some(MouseButton::Forward),
        PointerButton::Other(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared_with(snapshot: RemoteSnapshot) -> Shared {
        Shared {
            frame: None,
            first_image: FirstImage::default(),
            cursor_image: None,
            revision: 0,
            snapshot,
            wake: Arc::new(|| {}),
            cursor_slots: vec![None; usize::from(CURSOR_SLOTS)],
            view_mode: ViewMode::Fit,
            enhance: EnhanceLevel::Off,
            local_cursor: true,
        }
    }

    fn surface_with(shared: Arc<Mutex<Shared>>) -> RemoteSurface {
        RemoteSurface {
            shared,
            service: Weak::new(),
            session: Arc::new(SessionState {
                sid: AtomicU32::new(0),
                last_seq: AtomicU32::new(0),
                generation: AtomicU64::new(0),
                audio_packets: AtomicU64::new(0),
                connected_once: AtomicBool::new(false),
                visible: AtomicBool::new(true),
                window_hidden: Arc::default(),
                foreground: AtomicBool::new(true),
                grid: AtomicBool::new(false),
                view_limit: AtomicU32::new(0),
            }),
            revision: 0,
            geometry: WidgetGeometry::default(),
            cursor_hidden: false,
            last_pointer: None,
            delta_fraction: (0., 0.),
            wheel_fraction: (0., 0.),
            view_mode: ViewMode::Fit,
            pan: (0., 0.),
            enhance_id: ShaderEffectId::new(),
            cursor_visibility: CursorVisibilityControl::default(),
            cursor_position: None,
            pointer_inside: false,
            remote_cursor_hidden: false,
            held_pointer_buttons: 0,
            view_limit: ViewLimitSink::default(),
            last_view_limit: None,
            relative_suppressed: Arc::new(AtomicBool::new(false)),
            escape_hold_generation: Arc::new(AtomicU64::new(0)),
            lock_shortcut_held: false,
            held_keys: BTreeSet::new(),
            #[cfg(all(target_os = "linux", feature = "gpu-video"))]
            gpu_control: Arc::new(GpuVideoControl::new()),
            #[cfg(all(target_os = "linux", feature = "gpu-video"))]
            gpu_context: None,
            #[cfg(all(target_os = "linux", feature = "gpu-video"))]
            gpu: None,
        }
    }

    #[cfg(all(target_os = "linux", feature = "gpu-video"))]
    #[test]
    fn gpu_live_formats_follow_the_negotiated_codec() {
        for (codec, expected) in [
            (Codec::H264, LiveFormat::H264),
            (Codec::H265, LiveFormat::Hevc),
        ] {
            assert_eq!(
                GpuVideoConfig::for_encoder(codec, 1_920, 1_080).map(|config| config.format),
                Some(expected)
            );
        }
        assert!(GpuVideoConfig::for_encoder(Codec::AV1, 1_920, 1_080).is_none());
    }

    #[cfg(all(target_os = "linux", feature = "gpu-video"))]
    #[test]
    fn gpu_failure_is_scoped_to_one_encoder_configuration() {
        let control = GpuVideoControl::new();
        let h264 = GpuVideoConfig {
            format: LiveFormat::H264,
            width: 1_280,
            height: 720,
        };
        let hevc = GpuVideoConfig {
            format: LiveFormat::Hevc,
            width: 1_920,
            height: 1_080,
        };
        assert!(control.update(h264));
        control.mark_failed(h264);
        assert!(control.is_failed(h264));
        assert!(!control.update(h264));
        assert!(control.update(hevc));
        assert!(!control.is_failed(hevc));
        assert!(control.should_request_keyframe());
        assert!(!control.should_request_keyframe());
    }

    #[cfg(all(target_os = "linux", feature = "gpu-video"))]
    #[test]
    fn gpu_path_yields_to_grid_enhancement_and_av_sync() {
        let shared = Arc::new(Mutex::new(shared_with(RemoteSnapshot {
            phase: RemotePhase::Connected,
            ..Default::default()
        })));
        let mut surface = surface_with(shared.clone());
        surface.gpu_context = Some(GpuContext::new("test", ()));
        assert!(surface.gpu_eligible());

        surface.session.grid.store(true, Ordering::Release);
        assert!(!surface.gpu_eligible());
        surface.session.grid.store(false, Ordering::Release);
        shared.lock().unwrap().enhance = EnhanceLevel::Medium;
        assert!(!surface.gpu_eligible());
        {
            let mut shared = shared.lock().unwrap();
            shared.enhance = EnhanceLevel::Off;
            shared.snapshot.av_sync_enabled = true;
        }
        assert!(!surface.gpu_eligible());
    }

    #[test]
    fn disconnect_reset_clears_media_and_preserves_relay_state() {
        let mut shared = shared_with(RemoteSnapshot {
            server_online: true,
            server_problem: Some(Problem::ServerLost {
                detail: "brief outage".into(),
            }),
            phase: RemotePhase::Connected,
            target_code: Some(482_913),
            resume: Some([7; 16]),
            unusable_codecs: vec![Codec::AV1],
            frames: 42,
            ..Default::default()
        });
        shared.frame = Some(WidgetRasterImage::from_rgba8(1, 1, vec![1, 2, 3, 255]).unwrap());
        shared.cursor_slots[0] = Some(CursorShape {
            width: 1,
            height: 1,
            hot_x: 0,
            hot_y: 0,
            rgba: vec![255; 4],
        });
        let quality = QualitySettings {
            fps: 60,
            ..Default::default()
        };

        reset_disconnected(&mut shared, quality)();

        assert!(shared.frame.is_none());
        assert!(shared.cursor_slots.iter().all(Option::is_none));
        assert!(shared.snapshot.server_online);
        assert!(shared.snapshot.server_problem.is_some());
        assert_eq!(shared.snapshot.phase, RemotePhase::Idle);
        assert_eq!(shared.snapshot.quality, quality);
        assert_eq!(shared.snapshot.target_code, None);
        assert_eq!(shared.snapshot.resume, None);
        assert_eq!(shared.snapshot.frames, 0);
        assert_eq!(shared.snapshot.unusable_codecs, [Codec::AV1]);
    }

    #[test]
    fn dismissing_a_notice_keeps_the_problem_detail_and_allows_later_notices() {
        let mut shared = shared_with(RemoteSnapshot {
            notice: Some(RemoteNoticeState::AudioFailed("device busy".into())),
            remote_audio_error: Some("device busy".into()),
            ..Default::default()
        });

        clear_notice(&mut shared)();

        assert!(shared.snapshot.notice.is_none());
        assert_eq!(
            shared.snapshot.remote_audio_error.as_deref(),
            Some("device busy")
        );
        apply_notice(
            &mut shared.snapshot,
            NoticeView::CaptureFailed {
                detail: "display changed".into(),
            },
        );
        assert_eq!(
            shared.snapshot.notice,
            Some(RemoteNoticeState::CaptureFailed("display changed".into()))
        );
    }

    #[test]
    fn microphone_failure_preserves_user_intent_and_reenables_after_recovery() {
        let mut snapshot = RemoteSnapshot {
            mic_state: Some(MicState::Ready),
            mic_enabled: true,
            ..Default::default()
        };

        assert!(!apply_microphone_report(
            &mut snapshot,
            Err("device unplugged".into()),
            true,
        ));
        assert!(snapshot.mic_enabled, "the user's preference must survive");
        assert_eq!(snapshot.mic_error.as_deref(), Some("device unplugged"));

        assert!(apply_microphone_report(&mut snapshot, Ok(()), true));
        assert!(snapshot.mic_error.is_none());
        assert!(!apply_microphone_report(&mut snapshot, Ok(()), false));
    }

    #[test]
    fn offline_preferences_survive_transport_status_updates() {
        let mut snapshot = RemoteSnapshot {
            audio_enabled: true,
            audio_error: Some("output stopped".into()),
            remote_audio_error: Some("capture stopped".into()),
            notice: Some(RemoteNoticeState::AudioFailed("capture stopped".into())),
            mic_enabled: true,
            mic_error: Some("input stopped".into()),
            ..Default::default()
        };

        apply_audio_preference(&mut snapshot, false);
        assert!(!snapshot.audio_enabled);
        assert!(snapshot.audio_error.is_none());
        assert!(snapshot.remote_audio_error.is_none());
        assert!(snapshot.notice.is_none());

        apply_mic_preference(&mut snapshot, false);
        assert!(!snapshot.mic_enabled);
        assert_eq!(snapshot.mic_error.as_deref(), Some("input stopped"));
        apply_mic_preference(&mut snapshot, true);
        assert!(snapshot.mic_enabled);
        assert!(snapshot.mic_error.is_none());
    }

    #[test]
    fn reconnect_preserves_the_established_workspace_but_a_first_connect_starts_clean() {
        let quality = QualitySettings {
            fps: 60,
            ..Default::default()
        };
        let next = || ConnectingState {
            target_code: Some(482_913),
            quality,
            resume: Some([7; 16]),
            host_key: Some("ab".repeat(32)),
            known_host_name: String::new(),
            known_host_os: String::new(),
            clipboard_sync: true,
            audio_enabled: true,
            mic_enabled: false,
            av_sync_enabled: true,
        };
        let image = WidgetRasterImage::from_rgba8(1, 1, vec![1, 2, 3, 255]).unwrap();
        let mut established = shared_with(RemoteSnapshot {
            phase: RemotePhase::Failed,
            host_name: "studio".into(),
            problem: Some(Problem::HostEnded),
            frames: 42,
            ..Default::default()
        });
        established.frame = Some(image.clone());

        prepare_connecting(&mut established, next())();

        assert_eq!(established.snapshot.phase, RemotePhase::Connecting);
        assert_eq!(established.snapshot.host_name, "studio");
        assert_eq!(established.snapshot.problem, Some(Problem::HostEnded));
        assert_eq!(established.snapshot.frames, 42);
        assert_eq!(established.frame.as_ref().unwrap().dimensions(), [1, 1]);
        assert_eq!(established.snapshot.quality, quality);

        let mut first = shared_with(RemoteSnapshot {
            server_online: true,
            phase: RemotePhase::Failed,
            unusable_codecs: vec![Codec::AV1],
            frames: 9,
            ..Default::default()
        });
        first.frame = Some(image);
        prepare_connecting(&mut first, next())();
        assert!(first.frame.is_none());
        assert!(first.snapshot.host_name.is_empty());
        assert_eq!(first.snapshot.frames, 0);
        assert_eq!(first.snapshot.phase, RemotePhase::Connecting);
        assert!(first.snapshot.server_online);
        assert_eq!(first.snapshot.unusable_codecs, [Codec::AV1]);
    }

    #[test]
    fn saved_identity_is_visible_while_the_first_connection_waits() {
        let mut shared = shared_with(RemoteSnapshot::default());
        prepare_connecting(
            &mut shared,
            ConnectingState {
                target_code: Some(482_913),
                quality: QualitySettings::default(),
                resume: Some([7; 16]),
                host_key: Some("ab".repeat(32)),
                known_host_name: "studio".into(),
                known_host_os: "Linux".into(),
                clipboard_sync: true,
                audio_enabled: true,
                mic_enabled: false,
                av_sync_enabled: false,
            },
        )();

        assert_eq!(shared.snapshot.host_name, "studio");
        assert_eq!(shared.snapshot.host_os, "Linux");
        assert_eq!(shared.snapshot.phase, RemotePhase::Connecting);
        assert!(shared.frame.is_none());
    }

    #[test]
    fn connect_result_never_marks_the_desktop_live_before_hello() {
        for phase in [RemotePhase::Connecting, RemotePhase::AwaitingApproval] {
            let status = if phase == RemotePhase::AwaitingApproval {
                "等待远端用户同意"
            } else {
                "正在建立端到端会话"
            };
            let mut snapshot = RemoteSnapshot {
                phase,
                status: status.into(),
                problem: Some(Problem::HostUnresponsive),
                retryable: true,
                ..Default::default()
            };
            apply_connect_result(
                &mut snapshot,
                "studio".into(),
                "Linux".into(),
                "123-456".into(),
                [7; 16],
                "ab".repeat(32),
            );

            assert_eq!(snapshot.phase, phase);
            assert_eq!(snapshot.host_name, "studio");
            assert_eq!(snapshot.safety, "123-456");
            assert_eq!(snapshot.resume, Some([7; 16]));
            assert!(snapshot.problem.is_none());
            assert!(!snapshot.retryable);
            if phase == RemotePhase::AwaitingApproval {
                assert_eq!(snapshot.status, status);
            }
        }

        let mut live = RemoteSnapshot {
            phase: RemotePhase::Connected,
            status: "Hello arrived first".into(),
            ..Default::default()
        };
        apply_connect_result(
            &mut live,
            "studio".into(),
            "Linux".into(),
            "123-456".into(),
            [7; 16],
            "ab".repeat(32),
        );
        assert_eq!(live.phase, RemotePhase::Connected);
        assert_eq!(live.status, "正在接收远程桌面");
    }

    #[test]
    fn revoked_saved_resume_falls_back_once_only_before_a_session_was_established() {
        let resume = Some([7; 16]);
        assert!(should_retry_without_resume(
            Some(&Problem::Kicked),
            resume,
            false
        ));
        assert!(!should_retry_without_resume(
            Some(&Problem::Kicked),
            resume,
            true
        ));
        assert!(!should_retry_without_resume(
            Some(&Problem::Kicked),
            None,
            false
        ));
        assert!(!should_retry_without_resume(
            Some(&Problem::HostOffline),
            resume,
            false
        ));
    }

    #[test]
    fn initial_connect_retries_only_when_the_host_is_offline() {
        assert!(should_retry_connect_failure(&Problem::HostOffline, false));
        for problem in [
            Problem::HostBusy,
            Problem::HostUnresponsive,
            Problem::ServerTimeout,
            Problem::PairingRequired,
        ] {
            assert!(
                !should_retry_connect_failure(&problem, false),
                "{problem:?}"
            );
            assert!(should_retry_connect_failure(&problem, true), "{problem:?}");
        }
    }

    #[test]
    fn saved_metadata_only_survives_waiting_or_an_established_workspace() {
        let known = || RemoteSnapshot {
            host_name: "studio".into(),
            host_os: "Linux".into(),
            ..Default::default()
        };

        let mut initial_failure = known();
        apply_session_failure(&mut initial_failure, Problem::HostBusy, false, false);
        assert!(initial_failure.host_name.is_empty());
        assert!(initial_failure.host_os.is_empty());

        let mut waiting = known();
        apply_session_failure(&mut waiting, Problem::HostOffline, true, false);
        assert_eq!(waiting.host_name, "studio");
        assert_eq!(waiting.phase, RemotePhase::Waiting);

        let mut established = known();
        apply_session_failure(&mut established, Problem::HostUnresponsive, true, true);
        assert_eq!(established.host_name, "studio");
        assert_eq!(established.phase, RemotePhase::Reconnecting);
    }

    #[test]
    fn kicked_and_code_changed_revoke_only_the_resume_credential() {
        for reason in [Problem::Kicked, Problem::CodeChanged] {
            let host_key = "ab".repeat(32);
            let mut snapshot = RemoteSnapshot {
                resume: Some([7; 16]),
                host_key: Some(host_key.clone()),
                ..Default::default()
            };
            apply_failure(&mut snapshot, reason, false);
            assert_eq!(snapshot.resume, None);
            assert_eq!(snapshot.host_key.as_deref(), Some(host_key.as_str()));
        }

        let mut transient = RemoteSnapshot {
            resume: Some([7; 16]),
            ..Default::default()
        };
        apply_failure(&mut transient, Problem::HostUnresponsive, true);
        assert_eq!(transient.resume, Some([7; 16]));
    }

    #[test]
    fn remote_surface_does_not_capture_input_while_the_session_is_not_live() {
        use plico_renderer::{KeyEvent, KeyLocation, KeyPhase, Modifiers};

        let shared = Arc::new(Mutex::new(shared_with(RemoteSnapshot {
            phase: RemotePhase::Reconnecting,
            ..Default::default()
        })));
        let mut surface = surface_with(shared.clone());
        let key = UiEvent::Key(KeyEvent {
            phase: KeyPhase::Down,
            key: "a".into(),
            code: "KeyA".into(),
            key_without_modifiers: "a".into(),
            text: Some("a".into()),
            text_with_all_modifiers: Some("a".into()),
            location: KeyLocation::Standard,
            modifiers: Modifiers::empty(),
            repeat: false,
            synthetic: false,
        });

        assert_eq!(surface.handle_event(&key), WidgetEventResult::IGNORED);
        shared.lock().unwrap().snapshot.phase = RemotePhase::Connected;
        assert!(surface.handle_event(&key).is_handled());
    }

    #[test]
    fn enhancement_levels_roundtrip_and_shader_validates() {
        for level in EnhanceLevel::ALL {
            assert_eq!(EnhanceLevel::parse(level.as_str()), level);
        }
        assert_eq!(EnhanceLevel::parse("unknown"), EnhanceLevel::Off);
        let shader = ShaderEffectSource::with_backdrop(ENHANCE_WGSL, true);
        assert!(shader.is_ok(), "{}", shader.unwrap_err());
        assert!(enhancement_shader().is_some());
    }

    #[test]
    fn enhancement_only_runs_at_native_size_or_upscaled() {
        assert!(
            enhancement_plan(
                EnhanceLevel::Off,
                [320, 180],
                [0., 0., 640., 360.],
                [640., 360.],
                1.,
            )
            .is_none()
        );
        assert!(
            enhancement_plan(
                EnhanceLevel::Medium,
                [640, 360],
                [0., 0., 320., 180.],
                [320., 180.],
                1.,
            )
            .is_none()
        );

        let plan = enhancement_plan(
            EnhanceLevel::Medium,
            [320, 180],
            [0., 45., 640., 360.],
            [640., 450.],
            1.,
        )
        .unwrap();
        assert_eq!(plan.source_rect, [0., 45., 320., 180.]);
        assert_eq!(
            plan.values.as_ref(),
            &[-0.10, 320., 180., 0., 0., 0.1, 1., 0.8, 0., 45., 0., 0.]
        );
    }

    #[test]
    fn shared_controller_server_state_reaches_waiting_sessions() {
        let mut shared = shared_with(RemoteSnapshot {
            phase: RemotePhase::Waiting,
            retry_signal: 7,
            server_problem: Some(Problem::ServerLost {
                detail: "offline".into(),
            }),
            ..Default::default()
        });
        apply_server_state(&mut shared, &ServerState::Connected);
        assert!(shared.snapshot.server_online);
        assert!(shared.snapshot.server_problem.is_none());
        assert_eq!(shared.snapshot.retry_signal, 8);

        apply_server_state(
            &mut shared,
            &ServerState::Disconnected {
                reason: Problem::ServerLost {
                    detail: "again".into(),
                },
            },
        );
        assert!(!shared.snapshot.server_online);
        assert!(matches!(
            shared.snapshot.server_problem,
            Some(Problem::ServerLost { .. })
        ));

        apply_server_state(&mut shared, &ServerState::Connecting);
        assert!(shared.snapshot.server_problem.is_none());

        let mut relay_recovery = shared_with(RemoteSnapshot {
            phase: RemotePhase::Reconnecting,
            problem: Some(Problem::ServerLost {
                detail: "offline".into(),
            }),
            retry_signal: 3,
            ..Default::default()
        });
        apply_server_state(&mut relay_recovery, &ServerState::Connected);
        assert_eq!(relay_recovery.snapshot.retry_signal, 4);

        let mut peer_recovery = shared_with(RemoteSnapshot {
            phase: RemotePhase::Reconnecting,
            problem: Some(Problem::HostUnresponsive),
            retry_signal: 3,
            ..Default::default()
        });
        apply_server_state(&mut peer_recovery, &ServerState::Connected);
        assert_eq!(peer_recovery.snapshot.retry_signal, 3);
    }

    #[test]
    fn grid_layout_maps_each_tile_and_leaves_gaps_inert() {
        assert_eq!(grid_shape(1), (1, 1));
        assert_eq!(grid_shape(2), (2, 1));
        assert_eq!(grid_shape(4), (2, 2));
        assert_eq!(grid_shape(5), (3, 2));
        assert_eq!(grid_shape(10), (4, 3));

        let sessions = (1..=4)
            .map(|id| GridSession {
                id,
                label: format!("Session {id}"),
                shared: Arc::new(Mutex::new(shared_with(RemoteSnapshot::default()))),
                view_limit: ViewLimitSink::default(),
            })
            .collect::<Vec<_>>();
        let mut grid = RemoteGridSurface {
            revisions: vec![0; sessions.len()],
            view_limits: vec![None; sessions.len()],
            sessions,
            add_label: "Add device".into(),
            geometry: WidgetGeometry {
                content_size: [810., 610.],
                ..Default::default()
            },
            action: None,
        };
        for (index, id) in (1..=4).enumerate() {
            let [left, top, width, height] = grid.cell_rect(index);
            assert_eq!(
                grid.action_at(f64::from(left + width / 2.), f64::from(top + height / 2.)),
                Some(GridAction::Select(id))
            );
            assert_eq!(
                grid.action_at(f64::from(left + width - 12.), f64::from(top + height - 12.)),
                Some(GridAction::Close(id))
            );
        }
        let first = grid.cell_rect(0);
        assert_eq!(
            grid.action_at(f64::from(first[0] + first[2] + 5.), 20.),
            None
        );
        let add = grid.cell_rect(grid.sessions.len());
        assert_eq!(
            grid.action_at(
                f64::from(add[0] + add[2] / 2.),
                f64::from(add[1] + add[3] / 2.)
            ),
            Some(GridAction::Add)
        );
        grid.sessions[2].shared.lock().unwrap().revision = 1;
        assert_eq!(grid.poll_async_changes(), WidgetChanges::REDRAW);
        assert!(grid.poll_async_changes().is_empty());
    }

    #[test]
    fn switched_grid_inherits_the_current_surface_geometry() {
        let shared = Arc::new(Mutex::new(shared_with(RemoteSnapshot::default())));
        let (mut switching, selector) = SwitchingRemoteSurface::new(surface_with(shared.clone()));
        let geometry = WidgetGeometry {
            content_size: [900., 600.],
            ..Default::default()
        };
        switching.layout_changed(geometry);
        selector.select_grid(
            vec![GridSession {
                id: 7,
                label: "Session 7".into(),
                shared,
                view_limit: ViewLimitSink::default(),
            }],
            "Add device".into(),
        );
        let state = selector.state.lock().unwrap();
        let SurfaceTarget::Grid(grid) = &state.target else {
            panic!("expected grid target");
        };
        assert_eq!(grid.geometry.content_size, [900., 600.]);
    }

    #[test]
    fn switching_surface_forwards_focus_loss_to_release_remote_input() {
        let shared = Arc::new(Mutex::new(shared_with(RemoteSnapshot {
            phase: RemotePhase::Connected,
            mouse_locked: true,
            ..Default::default()
        })));
        let mut surface = surface_with(shared.clone());
        surface.held_keys.insert("ShiftLeft".into());
        surface.held_pointer_buttons = 1;
        surface.pointer_inside = true;
        let (mut switching, _selector) = SwitchingRemoteSurface::new(surface);

        switching.focus_changed(false);

        let state = switching.state.lock().unwrap();
        let SurfaceTarget::Session(surface) = &state.target else {
            panic!("expected session target");
        };
        assert!(surface.held_keys.is_empty());
        assert_eq!(surface.held_pointer_buttons, 0);
        assert!(!surface.pointer_inside);
        assert!(!shared.lock().unwrap().snapshot.mouse_locked);
    }

    #[test]
    fn grid_requests_each_sessions_tile_resolution() {
        let mut receivers = Vec::new();
        let sessions = (1..=2)
            .map(|id| {
                let (tx, rx) = mpsc::channel();
                receivers.push(rx);
                GridSession {
                    id,
                    label: format!("Session {id}"),
                    shared: Arc::new(Mutex::new(shared_with(RemoteSnapshot {
                        displays: vec![DisplayInfo {
                            index: 0,
                            name: "Display".into(),
                            x: 0,
                            y: 0,
                            width: 1920,
                            height: 1080,
                            primary: true,
                        }],
                        ..Default::default()
                    }))),
                    view_limit: ViewLimitSink { tx: Some(tx) },
                }
            })
            .collect::<Vec<_>>();
        let mut grid = RemoteGridSurface {
            revisions: vec![0; sessions.len()],
            view_limits: vec![None; sessions.len()],
            sessions,
            add_label: "Add device".into(),
            geometry: WidgetGeometry::default(),
            action: None,
        };

        grid.layout_changed(WidgetGeometry {
            content_size: [2_000., 1_200.],
            device_scale: 1.,
            ..Default::default()
        });
        for receiver in receivers {
            let ViewLimitCommand::Request(limit) = receiver.recv().unwrap() else {
                panic!("grid unexpectedly stopped a view-limit worker");
            };
            assert_eq!(limit, 559);
        }
    }

    #[test]
    fn offline_host_waits_even_before_a_resume_token_exists() {
        let mut snapshot = RemoteSnapshot::default();
        apply_failure(&mut snapshot, Problem::HostOffline, true);
        assert_eq!(snapshot.phase, RemotePhase::Waiting);
        assert_eq!(snapshot.problem, Some(Problem::HostOffline));
        assert!(snapshot.retryable);
    }

    #[test]
    fn recoverable_disconnect_retries_but_pairing_failure_does_not() {
        let mut snapshot = RemoteSnapshot {
            mouse_locked: true,
            ..Default::default()
        };
        apply_failure(&mut snapshot, Problem::HostUnresponsive, true);
        assert_eq!(snapshot.phase, RemotePhase::Reconnecting);
        assert!(snapshot.retryable);
        assert!(!snapshot.mouse_locked);

        apply_failure(&mut snapshot, Problem::PairingFailed, true);
        assert_eq!(snapshot.phase, RemotePhase::Failed);
        assert_eq!(snapshot.problem, Some(Problem::PairingFailed));
        assert!(!snapshot.retryable);
    }

    #[test]
    fn closed_event_invalidates_the_transport_before_late_connect_results() {
        let session = SessionState {
            sid: AtomicU32::new(42),
            last_seq: AtomicU32::new(0),
            generation: AtomicU64::new(7),
            audio_packets: AtomicU64::new(0),
            connected_once: AtomicBool::new(true),
            visible: AtomicBool::new(true),
            window_hidden: Arc::default(),
            foreground: AtomicBool::new(true),
            grid: AtomicBool::new(false),
            view_limit: AtomicU32::new(0),
        };

        invalidate_closed_session(&session);

        assert_eq!(session.sid.load(Ordering::Acquire), 0);
        assert_eq!(session.generation.load(Ordering::Acquire), 8);
        assert!(session.connected_once.load(Ordering::Acquire));
    }

    #[test]
    fn explicit_remote_close_never_retries() {
        let mut snapshot = RemoteSnapshot::default();
        apply_failure(&mut snapshot, Problem::HostEnded, false);
        assert_eq!(snapshot.phase, RemotePhase::Failed);
        assert!(!snapshot.retryable);
    }

    #[test]
    fn presenter_displays_due_image_without_waiting_for_future_image() {
        let shared = Arc::new(Mutex::new(shared_with(RemoteSnapshot::default())));
        let session = surface_with(shared.clone()).session.clone();
        let (tx, rx) = mpsc::channel();
        shared.lock().unwrap().wake = Arc::new(move || {
            let _ = tx.send(());
        });
        let presenter = Arc::new(Presenter::default());
        let now = Instant::now();
        for (width, due) in [(1, now), (2, now + Duration::from_secs(60))] {
            presenter.push(Presentation {
                image: WidgetRasterImage::from_rgba8(width, 1, vec![0; width as usize * 4])
                    .unwrap(),
                width,
                height: 1,
                due,
                generation: 0,
                sync: Default::default(),
            });
        }
        let worker = {
            let presenter = presenter.clone();
            let shared = shared.clone();
            thread::spawn(move || presentation_loop(presenter, shared, session))
        };
        let woke = rx.recv_timeout(Duration::from_secs(2));
        presenter.stop();
        worker.join().unwrap();
        woke.unwrap();
        assert_eq!(shared.lock().unwrap().snapshot.width, 1);
    }

    #[test]
    fn presenter_skips_stale_images_when_multiple_frames_are_due() {
        let presenter = Presenter::default();
        let presentation = |width| Presentation {
            image: WidgetRasterImage::from_rgba8(width, 1, vec![0; width as usize * 4]).unwrap(),
            width,
            height: 1,
            due: Instant::now(),
            generation: u64::from(width),
            sync: crate::avsync::AvSyncStats::default(),
        };

        presenter.push(presentation(1));
        presenter.push(presentation(2));

        let mut state = presenter.state.lock().unwrap();
        let pending = state.pending.take_due(Instant::now()).unwrap();
        assert_eq!(pending.width, 2);
        assert_eq!(pending.generation, 2);
    }

    #[test]
    fn clipboard_text_is_normalized_and_split_on_unicode_boundaries() {
        let source = format!("{}\r\n尾", "🙂".repeat(512));
        let (events, total) = text_events(&source);
        assert_eq!(total, 514);
        assert_eq!(events.len(), 2);
        let InputEvent::Text { text: first } = &events[0] else {
            panic!("expected text event");
        };
        let InputEvent::Text { text: second } = &events[1] else {
            panic!("expected text event");
        };
        assert_eq!(first.chars().count(), 512);
        assert_eq!(second, "\r尾");
    }

    #[test]
    fn shortcut_combo_presses_in_order_and_releases_in_reverse() {
        assert_eq!(
            combo_events(&["ControlLeft", "ShiftLeft", "Escape"]),
            vec![
                InputEvent::Key {
                    code: "ControlLeft".into(),
                    down: true,
                    caps_lock: None,
                },
                InputEvent::Key {
                    code: "ShiftLeft".into(),
                    down: true,
                    caps_lock: None,
                },
                InputEvent::Key {
                    code: "Escape".into(),
                    down: true,
                    caps_lock: None,
                },
                InputEvent::Key {
                    code: "Escape".into(),
                    down: false,
                    caps_lock: None,
                },
                InputEvent::Key {
                    code: "ShiftLeft".into(),
                    down: false,
                    caps_lock: None,
                },
                InputEvent::Key {
                    code: "ControlLeft".into(),
                    down: false,
                    caps_lock: None,
                },
            ]
        );
    }

    #[test]
    fn macos_caps_lock_edges_each_become_a_complete_remote_tap() {
        let mut held = BTreeSet::new();
        let expected = vec![
            InputEvent::Key {
                code: "CapsLock".into(),
                down: true,
                caps_lock: None,
            },
            InputEvent::Key {
                code: "CapsLock".into(),
                down: false,
                caps_lock: None,
            },
        ];

        assert_eq!(
            remote_key_events(
                "CapsLock",
                plico_renderer::KeyPhase::Down,
                false,
                true,
                &mut held,
            ),
            expected
        );
        assert_eq!(
            remote_key_events(
                "CapsLock",
                plico_renderer::KeyPhase::Up,
                false,
                true,
                &mut held,
            ),
            expected
        );
        assert!(held.is_empty());
    }

    #[test]
    fn appkit_keys_map_to_remote_keyboard_codes() {
        for (key, code) in [
            ("a", "KeyA"),
            ("M", "KeyM"),
            ("!", "Digit1"),
            ("0", "Digit0"),
            (" ", "Space"),
            ("Enter", "Enter"),
            ("?", "Slash"),
        ] {
            assert_eq!(appkit_code(key).as_deref(), Some(code));
        }
        assert_eq!(appkit_code("BrowserBack"), None);
        assert_eq!(appkit_code("中"), None);
    }

    #[test]
    fn macos_command_release_flushes_swallowed_non_modifier_keyups() {
        let mut held = BTreeSet::new();
        assert_eq!(
            remote_key_events(
                "MetaLeft",
                plico_renderer::KeyPhase::Down,
                false,
                true,
                &mut held,
            ),
            vec![InputEvent::Key {
                code: "MetaLeft".into(),
                down: true,
                caps_lock: None,
            }]
        );
        assert_eq!(
            remote_key_events(
                "KeyK",
                plico_renderer::KeyPhase::Down,
                false,
                true,
                &mut held,
            ),
            vec![InputEvent::Key {
                code: "KeyK".into(),
                down: true,
                caps_lock: None,
            }]
        );
        assert_eq!(
            remote_key_events(
                "MetaLeft",
                plico_renderer::KeyPhase::Up,
                false,
                true,
                &mut held,
            ),
            vec![
                InputEvent::Key {
                    code: "KeyK".into(),
                    down: false,
                    caps_lock: None,
                },
                InputEvent::Key {
                    code: "MetaLeft".into(),
                    down: false,
                    caps_lock: None,
                },
            ]
        );
        assert!(held.is_empty());
    }

    #[test]
    fn precise_wheel_deltas_accumulate_instead_of_disappearing() {
        let mut remainder = (0., 0.);
        assert_eq!(
            accumulated_wheel_event(0.3, 0.3, true, &mut remainder),
            None
        );
        assert_eq!(
            accumulated_wheel_event(0.3, 0.3, true, &mut remainder),
            None
        );
        assert_eq!(
            accumulated_wheel_event(0.3, 0.3, true, &mut remainder),
            Some(InputEvent::Wheel { dx: 1, dy: -1 })
        );
        assert!((remainder.0 - 0.08).abs() < 1.0e-9);
        assert!((remainder.1 + 0.08).abs() < 1.0e-9);
    }

    #[test]
    fn discrete_wheel_deltas_keep_the_native_line_scale() {
        let mut remainder = (0., 0.);
        assert_eq!(
            accumulated_wheel_event(-40., 40., false, &mut remainder),
            Some(InputEvent::Wheel { dx: -40, dy: -40 })
        );
        assert_eq!(remainder, (0., 0.));
    }

    #[test]
    fn logical_browser_events_from_mouse_side_buttons_keep_mouse_semantics() {
        assert_eq!(
            logical_mouse_button("", "BrowserBack"),
            Some(MouseButton::Back)
        );
        assert_eq!(
            logical_mouse_button("", "BrowserForward"),
            Some(MouseButton::Forward)
        );
        assert_eq!(logical_mouse_button("BrowserBack", "BrowserBack"), None);
        assert_eq!(logical_mouse_button("", "Unidentified"), None);
    }

    #[test]
    fn remote_surface_consumes_logical_mouse_side_button_edges() {
        use plico_renderer::{KeyEvent, KeyPhase, Modifiers};

        let shared = Arc::new(Mutex::new(shared_with(RemoteSnapshot {
            phase: RemotePhase::Connected,
            cursor: RemoteCursorSnapshot {
                visible: false,
                ..Default::default()
            },
            ..Default::default()
        })));
        let mut surface = surface_with(shared);
        let down = UiEvent::Key(KeyEvent::logical(
            KeyPhase::Down,
            "BrowserBack",
            Modifiers::empty(),
        ));
        let up = UiEvent::Key(KeyEvent::logical(
            KeyPhase::Up,
            "BrowserBack",
            Modifiers::empty(),
        ));

        assert!(surface.handle_event(&down).is_handled());
        assert_ne!(surface.held_pointer_buttons, 0);
        assert!(surface.handle_event(&up).is_handled());
        assert_eq!(surface.held_pointer_buttons, 0);
    }

    #[test]
    fn quality_changes_accept_supported_codecs_and_reject_unavailable_ones() {
        let current = QualitySettings {
            codec: Codec::AV1,
            ..QualitySettings::default()
        };
        let mut requested = QualitySettings {
            fps: 60,
            bitrate_kbps: 12_000,
            max_short: 720,
            adaptive: false,
            codec: Codec::H264,
            ..QualitySettings::default()
        };
        let local = [Codec::H264, Codec::H265, Codec::AV1];
        let remote = [Codec::H264, Codec::AV1];
        let settings = retain_supported_codec(requested, current, &local, &remote);
        assert_eq!(settings.codec, Codec::H264);
        assert_eq!(settings.fps, 60);
        assert_eq!(settings.bitrate_kbps, 12_000);
        assert_eq!(settings.max_short, 720);
        assert!(!settings.adaptive);

        requested.codec = Codec::H265;
        let settings = retain_supported_codec(requested, current, &local, &remote);
        assert_eq!(settings.codec, Codec::AV1);

        requested.codec = Codec::AV1;
        let current_h264 = QualitySettings {
            codec: Codec::H264,
            ..current
        };
        let settings = retain_supported_codec(requested, current_h264, &local, &[]);
        assert_eq!(settings.codec, Codec::H264);
        assert!(codec_supported_by_both(Codec::H264, &local, &[]));
        assert!(!codec_supported_by_both(Codec::AV1, &local, &[]));
    }

    #[test]
    fn first_image_retries_only_after_encoder_start_and_stops_on_display_or_limit() {
        let mut image = FirstImage::default();
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        assert!(!image.retry_due(start));
        image.encoder_started(start);
        image.encoder_started(at(1));
        assert!(!image.retry_due(at(1)));
        assert!(image.retry_due(at(2)));
        assert!(!image.retry_due(at(5)));
        assert!(image.retry_due(at(6)));
        assert!(image.retry_due(at(14)));
        assert!(!image.retry_due(at(60)));
        image = FirstImage::Ready;
        image.encoder_started(at(61));
        assert!(!image.retry_due(at(65)));
    }

    #[test]
    fn empty_keyframe_triggers_recovery_but_buffered_delta_does_not() {
        assert!(check_keyframe_output::<()>(Ok(None), true).is_err());
        assert_eq!(check_keyframe_output::<()>(Ok(None), false).unwrap(), None);
        assert_eq!(check_keyframe_output(Ok(Some(42)), true).unwrap(), Some(42));
        assert!(check_keyframe_output::<()>(Err(anyhow::anyhow!("bad data")), false).is_err());
    }

    #[test]
    fn decoder_failure_blacklists_the_codec_and_selects_a_working_fallback() {
        let requested = QualitySettings {
            codec: Codec::AV1,
            ..QualitySettings::default()
        };
        let shared = Arc::new(Mutex::new(shared_with(RemoteSnapshot {
            phase: RemotePhase::Connected,
            host_codecs: vec![Codec::AV1, Codec::H265, Codec::H264],
            quality: requested,
            ..Default::default()
        })));
        let session = Arc::new(SessionState {
            sid: AtomicU32::new(0),
            last_seq: AtomicU32::new(0),
            generation: AtomicU64::new(7),
            audio_packets: AtomicU64::new(0),
            connected_once: AtomicBool::new(true),
            visible: AtomicBool::new(true),
            window_hidden: Arc::default(),
            foreground: AtomicBool::new(true),
            grid: AtomicBool::new(false),
            view_limit: AtomicU32::new(0),
        });
        let settings = Arc::new(Mutex::new(requested));
        let failed = Arc::new(Mutex::new(Vec::new()));
        let sessions = Arc::new(Mutex::new(vec![Arc::downgrade(&shared)]));
        let recovery = DecoderRecovery {
            shared: shared.clone(),
            service: Weak::new(),
            session,
            settings: settings.clone(),
            failed_codecs: failed.clone(),
            sessions,
        };

        assert!(handle_decoder_failure(
            Codec::AV1,
            "broken stream".into(),
            7,
            &recovery,
        ));

        let fallback = settings.lock().unwrap().codec;
        assert_ne!(fallback, Codec::AV1);
        assert!(failed.lock().unwrap().contains(&Codec::AV1));
        let snapshot = shared.lock().unwrap().snapshot.clone();
        assert_eq!(snapshot.quality.codec, fallback);
        assert!(snapshot.unusable_codecs.contains(&Codec::AV1));
        assert!(matches!(
            snapshot.notice,
            Some(RemoteNoticeState::CodecFallback {
                from: Codec::AV1,
                to,
                ..
            }) if to == fallback
        ));
    }

    #[test]
    fn hidden_sessions_cap_fps_without_changing_the_requested_quality() {
        let requested = QualitySettings {
            fps: 60,
            bitrate_kbps: 16_000,
            max_short: 1440,
            adaptive: false,
            codec: Codec::H264,
            ..QualitySettings::default()
        };
        assert_eq!(effective_settings(requested, true, 0, false), requested);

        let hidden = effective_settings(requested, false, 0, false);
        let paused = effective_settings(requested, true, 0, true);
        assert!(paused.video_paused);
        assert_eq!(paused.fps, hidden.fps);
        assert_eq!(paused.bitrate_kbps, hidden.bitrate_kbps);
        // A saved or reused quality value must never carry a stale pause bit.
        let stale = QualitySettings {
            video_paused: true,
            ..requested
        };
        assert_eq!(effective_settings(stale, true, 0, false), requested);
        assert_eq!(hidden.fps, BACKGROUND_FPS);
        assert_eq!(hidden.bitrate_kbps, 1_333);
        assert_eq!(hidden.max_short, requested.max_short);
        assert_eq!(hidden.codec, requested.codec);
        assert_eq!(requested.fps, 60);

        let already_slow = QualitySettings {
            fps: 3,
            ..requested
        };
        assert_eq!(
            effective_settings(already_slow, false, 0, false),
            already_slow
        );

        let low_bitrate = QualitySettings {
            bitrate_kbps: 500,
            ..requested
        };
        assert_eq!(
            effective_settings(low_bitrate, false, 0, false).bitrate_kbps,
            100
        );
    }

    #[test]
    fn fitted_viewport_limits_resolution_without_overriding_a_stricter_user_choice() {
        assert_eq!(view_max_short([1920, 1080], [1600., 1000.], 1.), 900);
        assert_eq!(
            view_max_short([2560, 1600], [864., 540.], 2.),
            1080,
            "logical viewport size is converted to device pixels"
        );
        assert_eq!(view_max_short([1920, 1080], [1920., 1080.], 1.), 0);
        assert_eq!(
            view_max_short([2880, 1800], [160., 100.], 1.),
            MIN_VIEW_SHORT,
            "tiny grid cells retain an encoder-safe minimum"
        );

        let unlimited = QualitySettings {
            max_short: 0,
            ..QualitySettings::default()
        };
        assert_eq!(
            effective_settings(unlimited, true, 900, false).max_short,
            900
        );
        let user_720p = QualitySettings {
            max_short: 720,
            ..QualitySettings::default()
        };
        assert_eq!(
            effective_settings(user_720p, true, 900, false).max_short,
            720
        );
        assert_eq!(
            effective_settings(user_720p, true, 600, false).max_short,
            600
        );
    }

    #[test]
    fn resize_debounce_applies_only_the_latest_view_limit() {
        let session = Arc::new(SessionState {
            sid: AtomicU32::new(0),
            last_seq: AtomicU32::new(0),
            generation: AtomicU64::new(0),
            audio_packets: AtomicU64::new(0),
            connected_once: AtomicBool::new(false),
            visible: AtomicBool::new(true),
            window_hidden: Arc::default(),
            foreground: AtomicBool::new(true),
            grid: AtomicBool::new(false),
            view_limit: AtomicU32::new(0),
        });
        let mut backend = ViewLimitBackend::new(
            Weak::new(),
            session.clone(),
            Arc::new(Mutex::new(QualitySettings::default())),
        )
        .unwrap();
        let sink = backend.sink();
        sink.request(720);
        sink.request(900);
        assert_eq!(session.view_limit.load(Ordering::Acquire), 0);

        let deadline = Instant::now() + Duration::from_secs(1);
        while session.view_limit.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(session.view_limit.load(Ordering::Acquire), 900);
        backend.stop();
    }

    #[test]
    fn true_color_requires_explicit_selection_and_both_peers() {
        let high = Codec::AV1High;
        let both = [high, Codec::AV1, Codec::H264];
        let main_only = [Codec::AV1, Codec::H264];
        assert_eq!(compatible_codec(high, &both, &both), high);
        assert_eq!(compatible_codec(high, &both, &main_only), Codec::AV1);
        assert_eq!(compatible_codec(high, &main_only, &both), Codec::AV1);
        assert_eq!(compatible_codec(Codec::H265, &both, &both), Codec::AV1);
        assert!(!available_local_codecs(&[high]).contains(&high));
    }

    #[test]
    fn host_capabilities_preserve_the_requested_codec_when_it_is_usable() {
        let local = [Codec::AV1, Codec::H264];
        assert_eq!(
            compatible_codec(Codec::H264, &local, &[Codec::H264]),
            Codec::H264
        );
        assert_eq!(
            compatible_codec(Codec::Unknown(99), &local, &[Codec::H264]),
            Codec::H264
        );
        assert_eq!(
            compatible_codec(Codec::AV1, &local, &[Codec::AV1, Codec::H264]),
            Codec::AV1
        );
    }

    #[test]
    fn recovered_notices_only_clear_the_matching_problem() {
        let mut snapshot = RemoteSnapshot::default();
        apply_notice(
            &mut snapshot,
            NoticeView::CaptureFailed {
                detail: "capture".into(),
            },
        );
        apply_notice(
            &mut snapshot,
            NoticeView::AudioFailed {
                detail: "audio".into(),
            },
        );
        assert!(matches!(
            snapshot.notice,
            Some(RemoteNoticeState::CaptureFailed(_))
        ));
        assert_eq!(snapshot.remote_audio_error.as_deref(), Some("audio"));

        apply_notice(&mut snapshot, NoticeView::AudioRecovered);
        assert!(matches!(
            snapshot.notice,
            Some(RemoteNoticeState::CaptureFailed(_))
        ));
        assert!(snapshot.remote_audio_error.is_none());
        apply_notice(&mut snapshot, NoticeView::CaptureRecovered);
        assert!(snapshot.notice.is_none());
    }

    #[test]
    fn android_permission_notice_uses_remote_operation_wording() {
        let mut snapshot = RemoteSnapshot {
            platform: Some(Platform::Android),
            ..Default::default()
        };
        apply_notice(
            &mut snapshot,
            NoticeView::MissingPermissions {
                screen: false,
                input: true,
            },
        );
        assert_eq!(snapshot.notice, Some(RemoteNoticeState::AndroidNoInput));
        apply_notice(
            &mut snapshot,
            NoticeView::MissingPermissions {
                screen: false,
                input: false,
            },
        );
        assert!(snapshot.notice.is_none());
    }

    #[test]
    fn wayland_permission_notice_is_cleared_when_the_remote_portal_recovers() {
        let mut snapshot = RemoteSnapshot {
            platform: Some(Platform::Linux),
            ..Default::default()
        };
        apply_notice(
            &mut snapshot,
            NoticeView::MissingPermissions {
                screen: true,
                input: true,
            },
        );
        assert_eq!(snapshot.notice, Some(RemoteNoticeState::WaylandPermission));

        apply_notice(
            &mut snapshot,
            NoticeView::MissingPermissions {
                screen: false,
                input: false,
            },
        );
        assert!(snapshot.notice.is_none());
    }

    #[test]
    fn remote_environment_notices_have_complete_english_copy() {
        let wayland = RemoteNoticeState::Wayland.text(Lang::En);
        assert!(wayland.contains("Wayland"));
        assert!(wayland.contains("PipeWire"));
        assert!(wayland.contains("desktop portal"));

        let permissions = RemoteNoticeState::MissingPermissions {
            screen: true,
            input: true,
        }
        .text(Lang::En);
        assert!(permissions.contains("Screen & System Audio Recording"));
        assert!(permissions.contains("Accessibility"));

        let portal = RemoteNoticeState::WaylandPermission.text(Lang::En);
        assert!(portal.contains("Unlock the remote Wayland desktop"));
        assert!(portal.contains("system dialog"));

        let capture = RemoteNoticeState::CaptureFailed("permission denied".into()).text(Lang::En);
        assert!(capture.contains("permission denied"));

        let fallback = RemoteNoticeState::CodecFallback {
            from: Codec::AV1,
            to: Codec::H264,
            detail: "decoder stopped".into(),
        }
        .text(Lang::En);
        assert!(fallback.contains("AV1"));
        assert!(fallback.contains("H264"));
        assert!(fallback.contains("decoder stopped"));

        let failed = RemoteNoticeState::VideoDecodeFailed {
            codec: Codec::H264,
            detail: "corrupt stream".into(),
        }
        .text(Lang::En);
        assert!(failed.contains("H264"));
        assert!(failed.contains("corrupt stream"));

        let localized_detail = RemoteNoticeState::VideoDecodeFailed {
            codec: Codec::H264,
            detail: "无法打开解码器：missing library".into(),
        }
        .text(Lang::En);
        assert!(localized_detail.contains("Can't open decoder: missing library"));
        assert!(!localized_detail.contains("无法打开"));
    }

    #[test]
    fn cursor_packets_preserve_cached_shape_and_hidden_state() {
        let shape = CursorShape {
            width: 2,
            height: 1,
            hot_x: 1,
            hot_y: 0,
            rgba: vec![9; 8],
        };
        let mut shared = Shared {
            frame: None,
            first_image: FirstImage::default(),
            cursor_image: None,
            revision: 0,
            snapshot: RemoteSnapshot::default(),
            wake: Arc::new(|| {}),
            cursor_slots: vec![None; usize::from(CURSOR_SLOTS)],
            view_mode: ViewMode::Fit,
            enhance: EnhanceLevel::Off,
            local_cursor: true,
        };
        let first = media::cursor_packet(&media::CursorState {
            visibility: airhand_proto::session::CursorVisibility::Shown,
            shape: Some(media::CursorSlot {
                slot: 5,
                image: Some(shape),
            }),
        });
        apply_cursor_packet(&mut shared, decode_cursor_packet(&first).unwrap());
        assert!(shared.cursor_image.is_some());
        assert_eq!(shared.snapshot.cursor.slot, Some(5));
        assert_eq!(
            (shared.snapshot.cursor.width, shared.snapshot.cursor.height),
            (2, 1)
        );

        let cached = media::cursor_packet(&media::CursorState {
            visibility: airhand_proto::session::CursorVisibility::Shown,
            shape: Some(media::CursorSlot {
                slot: 5,
                image: None,
            }),
        });
        apply_cursor_packet(&mut shared, decode_cursor_packet(&cached).unwrap());
        assert_eq!(shared.snapshot.cursor.slot, Some(5));
        assert_eq!(shared.snapshot.cursor.hot_x, 1);

        let hidden = media::cursor_packet(&media::CursorState {
            visibility: airhand_proto::session::CursorVisibility::Hidden,
            shape: None,
        });
        apply_cursor_packet(&mut shared, decode_cursor_packet(&hidden).unwrap());
        assert!(!shared.snapshot.cursor.visible);
    }

    #[test]
    fn cursor_draw_rect_scales_from_remote_display_and_preserves_hotspot() {
        let cursor = RemoteCursorSnapshot {
            visible: true,
            width: 32,
            height: 48,
            hot_x: 4,
            hot_y: 5,
            ..Default::default()
        };

        assert_eq!(
            cursor_draw_rect((100., 200.), 1920, 960., &cursor),
            Some([98., 197.5, 16., 24.])
        );
    }

    #[test]
    fn cursor_draw_rect_caps_large_cursor_at_native_backend_limit() {
        let cursor = RemoteCursorSnapshot {
            visible: true,
            width: 256,
            height: 128,
            hot_x: 128,
            hot_y: 64,
            ..Default::default()
        };

        assert_eq!(
            cursor_draw_rect((200., 100.), 100, 200., &cursor),
            Some([136., 68., 128., 64.])
        );
    }

    #[test]
    fn cursor_presentation_matches_tauri_local_cursor_policy() {
        let mut cursor = RemoteCursorSnapshot::default();

        assert_eq!(
            cursor_presentation(true, &cursor, true, false, true, false),
            (false, false),
            "without a remote shape the normal system cursor remains visible"
        );
        assert_eq!(
            cursor_presentation(true, &cursor, true, true, true, false),
            (true, true),
            "a protocol shape replaces the normal system cursor"
        );

        cursor.in_frame = true;
        assert_eq!(
            cursor_presentation(true, &cursor, false, true, true, false),
            (true, false),
            "the preference can suppress a duplicate local cursor"
        );

        cursor.visible = false;
        assert_eq!(
            cursor_presentation(true, &cursor, true, true, true, true),
            (true, false),
            "relative mode never draws a local cursor"
        );
        assert_eq!(
            cursor_presentation(false, &cursor, true, true, true, true),
            (false, false),
            "disconnected surfaces always restore the system cursor"
        );
    }

    #[test]
    fn relative_mode_supports_manual_lock_and_escape_suppression() {
        assert!(!relative_mode(true, false, false));
        assert!(relative_mode(true, true, false));
        assert!(relative_mode(false, false, false));
        assert!(!relative_mode(false, false, true));
        assert!(relative_mode(false, true, true));
    }

    #[test]
    fn remote_cursor_flicker_stays_relative_until_all_mouse_buttons_are_released() {
        let mut effective = false;

        effective = stable_remote_cursor_hidden(effective, true, 2);
        assert!(effective, "a hidden cursor enters relative mode");
        for _ in 0..5 {
            effective = stable_remote_cursor_hidden(effective, false, 2);
            assert!(effective, "a shown update is deferred during a camera drag");
            effective = stable_remote_cursor_hidden(effective, true, 2);
            assert!(effective);
        }

        effective = stable_remote_cursor_hidden(effective, false, 0);
        assert!(
            !effective,
            "the final button release settles the latest shown state"
        );

        effective = stable_remote_cursor_hidden(effective, true, 0);
        assert!(
            effective,
            "a genuinely hidden cursor still takes effect without a button"
        );
        assert!(stable_remote_cursor_hidden(effective, true, 0));
    }

    #[test]
    fn remote_surface_publishes_pointer_buttons_for_immersive_chrome() {
        let shared = Arc::new(Mutex::new(shared_with(RemoteSnapshot {
            phase: RemotePhase::Connected,
            ..Default::default()
        })));
        let mut surface = surface_with(shared.clone());
        let pointer = |phase, buttons| {
            UiEvent::Pointer(plico_renderer::PointerEvent {
                phase,
                position: plico_renderer::Point { x: 40., y: 20. },
                button: matches!(phase, PointerPhase::Down | PointerPhase::Up)
                    .then_some(PointerButton::Primary),
                buttons,
                modifiers: plico_renderer::Modifiers::empty(),
                properties: Default::default(),
            })
        };

        assert!(
            surface
                .handle_event(&pointer(PointerPhase::Down, 1))
                .is_handled()
        );
        assert_eq!(shared.lock().unwrap().snapshot.pointer_buttons, 1);
        assert!(
            surface
                .handle_event(&pointer(PointerPhase::Up, 0))
                .is_handled()
        );
        assert_eq!(shared.lock().unwrap().snapshot.pointer_buttons, 0);
    }

    #[test]
    fn final_mouse_release_is_sent_in_relative_mode_before_cursor_state_settles() {
        let shared = Arc::new(Mutex::new(shared_with(RemoteSnapshot {
            phase: RemotePhase::Connected,
            cursor: RemoteCursorSnapshot {
                visible: false,
                ..Default::default()
            },
            ..Default::default()
        })));
        shared.lock().unwrap().frame =
            Some(WidgetRasterImage::from_rgba8(100, 100, vec![0; 100 * 100 * 4]).unwrap());
        let mut surface = surface_with(shared.clone());
        surface.geometry.content_size = [100., 100.];
        let pointer = |phase, buttons, x| {
            UiEvent::Pointer(plico_renderer::PointerEvent {
                phase,
                position: plico_renderer::Point { x, y: 50. },
                button: matches!(phase, PointerPhase::Down | PointerPhase::Up)
                    .then_some(PointerButton::Secondary),
                buttons,
                modifiers: plico_renderer::Modifiers::empty(),
                properties: Default::default(),
            })
        };

        surface.handle_event(&pointer(PointerPhase::Down, 2, 50.));
        assert!(surface.cursor_hidden);
        shared.lock().unwrap().snapshot.cursor.visible = true;
        surface.handle_event(&pointer(PointerPhase::Move, 2, 60.));
        assert!(
            surface.cursor_hidden,
            "a shown update is deferred during the drag"
        );

        surface.handle_event(&pointer(PointerPhase::Up, 0, 70.));
        assert!(
            surface.cursor_position.is_none(),
            "the release frame did not inject an absolute pointer move"
        );
        assert!(
            !surface.cursor_hidden,
            "the shown state settles after release"
        );
        assert!(!surface.remote_cursor_hidden);

        surface.handle_event(&pointer(PointerPhase::Move, 0, 80.));
        assert_eq!(surface.cursor_position, Some((80., 50.)));
    }

    #[test]
    fn mouse_lock_shortcut_toggles_and_swallows_its_key_edges() {
        let shared = Arc::new(Mutex::new(shared_with(RemoteSnapshot {
            phase: RemotePhase::Connected,
            ..Default::default()
        })));
        let mut surface = surface_with(shared.clone());
        let modifiers = plico_renderer::Modifiers::CONTROL
            | plico_renderer::Modifiers::ALT
            | plico_renderer::Modifiers::SHIFT;
        let key = |phase| plico_renderer::KeyEvent {
            phase,
            key: "M".into(),
            key_without_modifiers: "m".into(),
            code: "KeyM".into(),
            text: None,
            text_with_all_modifiers: None,
            location: plico_renderer::KeyLocation::Standard,
            modifiers,
            repeat: false,
            synthetic: false,
        };

        assert!(
            surface
                .handle_event(&UiEvent::Key(key(plico_renderer::KeyPhase::Down)))
                .is_handled()
        );
        assert!(shared.lock().unwrap().snapshot.mouse_locked);
        assert!(
            surface
                .handle_event(&UiEvent::Key(key(plico_renderer::KeyPhase::Up)))
                .is_handled()
        );
        assert!(
            surface
                .handle_event(&UiEvent::Key(key(plico_renderer::KeyPhase::Down)))
                .is_handled()
        );
        assert!(!shared.lock().unwrap().snapshot.mouse_locked);
        assert!(surface.relative_suppressed.load(Ordering::Acquire));
    }

    #[test]
    fn holding_escape_releases_manual_and_automatic_relative_mode() {
        let shared = Arc::new(Mutex::new(shared_with(RemoteSnapshot {
            phase: RemotePhase::Connected,
            cursor: RemoteCursorSnapshot {
                visible: false,
                ..Default::default()
            },
            mouse_locked: true,
            ..Default::default()
        })));
        let surface = surface_with(shared.clone());

        surface.start_escape_hold();
        thread::sleep(Duration::from_millis(1_100));

        assert!(!shared.lock().unwrap().snapshot.mouse_locked);
        assert!(surface.relative_suppressed.load(Ordering::Acquire));
        assert!(!surface.cursor_visibility.consume_warp((0., 0.)));
    }

    #[test]
    fn fractional_relative_pointer_motion_accumulates() {
        let mut fraction = (0., 0.);
        assert_eq!(
            relative_delta((0., 0.), (0.4, 0.), 1.5, &mut fraction),
            None
        );
        assert_eq!(
            relative_delta((0.4, 0.), (0.8, -0.8), 1.5, &mut fraction),
            Some(InputEvent::MouseDelta { dx: 1, dy: -1 })
        );
        assert!((fraction.0 - 0.2).abs() < f64::EPSILON);
        assert!((fraction.1 + 0.2).abs() < f64::EPSILON);
    }

    #[test]
    fn fit_and_original_view_keep_pointer_coordinates_aligned() {
        let shared = Arc::new(Mutex::new(Shared {
            frame: Some(
                WidgetRasterImage::from_rgba8(1_920, 1_080, vec![0; 1_920 * 1_080 * 4]).unwrap(),
            ),
            first_image: FirstImage::default(),
            cursor_image: None,
            revision: 0,
            snapshot: RemoteSnapshot::default(),
            wake: Arc::new(|| {}),
            cursor_slots: vec![None; usize::from(CURSOR_SLOTS)],
            view_mode: ViewMode::Fit,
            enhance: EnhanceLevel::Off,
            local_cursor: true,
        }));
        let mut surface = RemoteSurface {
            shared,
            service: Weak::new(),
            session: Arc::new(SessionState {
                sid: AtomicU32::new(0),
                last_seq: AtomicU32::new(0),
                generation: AtomicU64::new(0),
                audio_packets: AtomicU64::new(0),
                connected_once: AtomicBool::new(false),
                visible: AtomicBool::new(true),
                window_hidden: Arc::default(),
                foreground: AtomicBool::new(true),
                grid: AtomicBool::new(false),
                view_limit: AtomicU32::new(0),
            }),
            revision: 0,
            geometry: WidgetGeometry {
                content_size: [800., 600.],
                ..Default::default()
            },
            cursor_hidden: false,
            last_pointer: None,
            delta_fraction: (0., 0.),
            wheel_fraction: (0., 0.),
            view_mode: ViewMode::Fit,
            pan: (0., 0.),
            enhance_id: ShaderEffectId::new(),
            cursor_visibility: CursorVisibilityControl::default(),
            cursor_position: None,
            pointer_inside: false,
            remote_cursor_hidden: false,
            held_pointer_buttons: 0,
            view_limit: ViewLimitSink::default(),
            last_view_limit: None,
            relative_suppressed: Arc::new(AtomicBool::new(false)),
            escape_hold_generation: Arc::new(AtomicU64::new(0)),
            lock_shortcut_held: false,
            held_keys: BTreeSet::new(),
            #[cfg(all(target_os = "linux", feature = "gpu-video"))]
            gpu_control: Arc::new(GpuVideoControl::new()),
            #[cfg(all(target_os = "linux", feature = "gpu-video"))]
            gpu_context: None,
            #[cfg(all(target_os = "linux", feature = "gpu-video"))]
            gpu: None,
        };

        assert_eq!(surface.image_rect([1_920, 1_080]), [0., 75., 800., 450.]);
        assert_eq!(surface.position(400., 300.), Some((0.5, 0.5)));
        assert_eq!(surface.position(400., 20.), None);

        surface.geometry.content_size = [1_030., 618.];
        assert_eq!(
            surface.image_rect([1_000, 600]),
            [15., 9., 1_000., 600.],
            "less than four percent enlargement stays pixel-for-pixel"
        );
        surface.geometry.content_size = [800., 600.];

        surface.sync_view_mode(ViewMode::Original);
        assert_eq!(
            surface.image_rect([1_920, 1_080]),
            [-560., -240., 1_920., 1_080.]
        );
        assert_eq!(surface.position(400., 300.), Some((0.5, 0.5)));
        surface.pan = (10_000., -10_000.);
        surface.image_rect([1_920, 1_080]);
        assert_eq!(surface.pan, (560., -240.));
    }
}
