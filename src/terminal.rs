mod session;

use std::{cell::RefCell, rc::Rc, time::Instant};

use airhand_link::controller::ConnectOptions;
use airhand_proto::terminal::TermSize;
use plico_renderer::{
    GpuContext, MeasureContext, PaintContext, UiEvent, WakeCallback, Widget, WidgetChanges,
    WidgetEventResult, WidgetGeometry, WidgetImeState,
};
use plico_tree::prelude::*;

use crate::{Application, TERMINAL_ICON, remote::SwitchingRemoteSurface};

pub(crate) use session::Transport;
use session::{Phase, Session};

pub(crate) type Terminal = Rc<RefCell<Pane>>;

#[derive(Default)]
pub(crate) struct Pane {
    pub shown: bool,
    pub active_surface: bool,
    sessions: Vec<Session>,
    selected: Option<String>,
    viewport: [f32; 2],
    revision: u64,
}

impl Pane {
    pub fn has_session(&self, code: &str) -> bool {
        self.sessions.iter().any(|session| session.code == code)
    }

    pub fn tabs(&self) -> impl Iterator<Item = (&str, &str, bool)> {
        self.sessions.iter().map(|session| {
            let label = if session.hostname.is_empty() {
                &session.code
            } else {
                &session.hostname
            };
            let selected = self.shown && self.selected.as_deref() == Some(&session.code);
            (session.code.as_str(), label.as_str(), selected)
        })
    }

    fn current(&self) -> Option<&Session> {
        let code = self.selected.as_deref()?;
        self.sessions.iter().find(|session| session.code == code)
    }

    fn current_mut(&mut self) -> Option<&mut Session> {
        let code = self.selected.as_deref()?;
        self.sessions
            .iter_mut()
            .find(|session| session.code == code)
    }

    pub fn open(
        &mut self,
        code: String,
        options: ConnectOptions,
        transport: Transport,
        wake: WakeCallback,
    ) {
        self.sessions
            .push(Session::start(code.clone(), transport, options, wake));
        self.select(&code);
    }

    pub fn select(&mut self, code: &str) {
        if let Some(current) = self.current_mut() {
            current.grid.focus_changed(false);
            current.flush_input();
        }
        self.selected = Some(code.to_owned());
        self.viewport = [0.; 2];
        self.shown = true;
    }

    pub fn close(&mut self, code: &str) {
        self.sessions.retain(|session| session.code != code);
        if self.selected.as_deref() == Some(code) {
            self.shown = false;
            self.selected = None;
        }
    }

    pub fn take_authenticated_devices(&mut self) -> Vec<airhand_link::controller::SessionInfo> {
        self.sessions
            .iter_mut()
            .filter_map(|session| session.authenticated.take())
            .collect()
    }

    pub fn poll(&mut self, lang: crate::i18n::Lang) -> bool {
        let mut changed = false;
        for session in &mut self.sessions {
            changed |= session.poll(lang);
            // Only local gestures may access the system clipboard. Discard
            // effects queued by terminal output, including OSC 52 writes.
            while session.grid.take_effect().is_some() {}
        }
        if changed {
            self.revision = self.revision.wrapping_add(1);
        }
        changed
    }
}

#[component]
#[rustfmt::skip]
pub(crate) fn view(cx: &mut Ui, app: &mut Application) {
    let lang = app.details.lang;
    let mut pane = app.terminal.borrow_mut();
    let revision = pane.revision;
    let Some(session) = pane.current_mut() else { return };
    let status = match session.phase {
        Phase::Connecting => tr!(lang, "正在连接，首次连接可能需要对方确认", "Connecting. First connections may require approval"),
        Phase::Opening => tr!(lang, "正在打开远程终端", "Opening the remote terminal"),
        Phase::Choosing => tr!(lang, "选择要恢复的终端", "Choose a terminal to resume"),
        Phase::Open => tr!(lang, "已连接", "Connected"),
        Phase::Waiting => tr!(lang, "正在恢复终端会话", "Reconnecting the terminal"),
        Phase::Exited => tr!(lang, "终端已退出", "Terminal exited"),
        Phase::Failed => tr!(lang, "终端连接失败", "Terminal connection failed"),
    };
    column().width_percent(100.).height(0.).grow(1.).show(cx, |cx| {
        row().min_height(46.).padding_x(12.).align(Align::Center).gap(10.).background(Color::Panel)
            .border(1., Color::Border).show(cx, |cx| {
            svg(&TERMINAL_ICON).size(16., 16.).color(Color::Foreground).show(cx);
            let label = tr!(lang, "远程终端", "Remote terminal");
            let title = session.number.map_or_else(|| label.to_owned(), |number| format!("{label} #{number}"));
            text(title).font_size(13.).weight(650).show(cx);
            text(if session.hostname.is_empty() { session.code.as_str() } else { session.hostname.as_str() })
                .font_size(12.).ellipsis(true).show(cx);
            text(status).grow(1.).font_size(11.).color(if session.phase == Phase::Open { Color::Success } else { Color::Muted }).show(cx);
            if matches!(session.phase, Phase::Failed | Phase::Exited | Phase::Waiting)
                && !session.needs_pairing()
                && button(tr!(lang, "重新打开", "Reopen")).height(30.).show(cx).clicked() {
                session.retry();
                cx.request_rebuild();
            }
        });
        if let Some(problem) = &session.problem {
            column().padding(12.).show(cx, |cx| text(crate::connection_problem_text(problem, lang)).font_size(12.).color(Color::Warning).show(cx));
        }
        if let Some(message) = &session.message {
            column().padding(12.).show(cx, |cx| text(message).font_size(12.).color(Color::Muted).show(cx));
        }
        if session.needs_pairing() {
            row().align(Align::Center).padding(12.).gap(8.).show(cx, |cx| {
                let response = text_input(tr!(lang, "配对码", "Pairing code"), &mut session.pairing)
                    .placeholder("000 000").autofocus(true).show(cx);
                if response.changed() {
                    session.pairing = crate::sanitize_code(&session.pairing);
                }
                let ready = session.pairing.len() == 6;
                let clicked = button(tr!(lang, "配对并连接", "Pair and connect")).primary().disabled(!ready).show(cx).clicked();
                if ready && (clicked || response.submitted()) {
                    session.retry();
                    cx.request_rebuild();
                }
            });
        }
        if session.phase == Phase::Choosing {
            let mut selection = None;
            scroll().width_percent(100.).height(0.).grow(1.).padding(16.).gap(8.).show(cx, |cx| {
                for (index, terminal) in session.terminal_choices().iter().enumerate() {
                    cx.keyed(index, |cx| {
                        let label = tr!(lang, format!("恢复终端 #{}", terminal.number), format!("Resume terminal #{}", terminal.number));
                        if button(label).height(44.).show(cx).clicked() {
                            selection = Some(Some(index));
                        }
                    });
                }
                if button(tr!(lang, "新建终端", "New terminal")).height(44.).show(cx).clicked() {
                    selection = Some(None);
                }
            });
            if let Some(index) = selection {
                session.choose_terminal(index);
                cx.request_rebuild();
            }
        } else {
            column().key("video").width_percent(100.).height(0.).grow(1.).clip(true)
                .background(Color::Literal(0x0b0d14)).show(cx, |cx| { if let Some(surface) = &app.surface { hosted(surface).key(&session.code).revision(revision).width_full().height_full().show(cx); } });
        }
    });
}

/// Keeps the existing native surface slot and delegates terminal behavior to
/// Plico's Rio-backed widget. The transport and emulator belong to the tab.
pub(crate) struct Surface {
    video: SwitchingRemoteSurface,
    terminal: Terminal,
    displaying_terminal: bool,
}

impl Surface {
    pub fn new(video: SwitchingRemoteSurface, terminal: Terminal) -> Self {
        Self {
            video,
            terminal,
            displaying_terminal: false,
        }
    }
}

impl Widget for Surface {
    fn set_gpu_context(&mut self, context: Option<GpuContext>) {
        self.video.set_gpu_context(context);
    }

    fn set_wake_callback(&mut self, wake: WakeCallback) {
        self.video.set_wake_callback(wake);
    }

    fn measure(&mut self, cx: &mut MeasureContext<'_>) -> Option<[f32; 2]> {
        let mut pane = self.terminal.borrow_mut();
        if pane.active_surface != self.displaying_terminal {
            self.displaying_terminal = pane.active_surface;
            if self.displaying_terminal {
                self.video.focus_changed(false);
            } else if let Some(session) = pane.current_mut() {
                session.grid.focus_changed(false);
                session.flush_input();
            }
        }
        if self.displaying_terminal
            && let Some(session) = pane.current_mut()
        {
            return session.grid.measure(cx);
        }
        self.video.measure(cx)
    }

    fn layout_changed(&mut self, geometry: WidgetGeometry) {
        let mut pane = self.terminal.borrow_mut();
        if self.displaying_terminal {
            let resized = pane.viewport != geometry.content_size;
            pane.viewport = geometry.content_size;
            if let Some(session) = pane.current_mut() {
                session.grid.layout_changed(geometry);
                if resized {
                    let [width, height] = geometry.content_size;
                    let frame = session
                        .grid
                        .snapshot_frame(width, height, geometry.device_scale);
                    session.set_size(TermSize {
                        cols: (width / frame.cell_width).floor() as u16,
                        rows: (height / frame.line_height).floor() as u16,
                    });
                }
            }
        } else {
            self.video.layout_changed(geometry);
        }
    }

    fn paint(&mut self, cx: &mut PaintContext<'_>) {
        if self.displaying_terminal {
            if let Some(session) = self.terminal.borrow_mut().current_mut() {
                session.grid.paint(cx);
            }
        } else {
            self.video.paint(cx);
        }
    }

    fn accepts_input(&self) -> bool {
        if self.displaying_terminal {
            self.terminal.borrow().current().is_some()
        } else {
            self.video.accepts_input()
        }
    }

    fn accepts_focus(&self) -> bool {
        self.accepts_input()
    }

    fn accepts_text_input(&self) -> bool {
        self.displaying_terminal
    }

    fn handle_event(&mut self, event: &UiEvent) -> WidgetEventResult {
        if !self.displaying_terminal {
            return self.video.handle_event(event);
        }
        let mut pane = self.terminal.borrow_mut();
        let Some(session) = pane.current_mut() else {
            return WidgetEventResult::IGNORED;
        };
        let result = session.grid.handle_event(event);
        session.flush_input();
        result
    }

    fn focus_changed(&mut self, focused: bool) -> WidgetChanges {
        if self.displaying_terminal {
            let mut pane = self.terminal.borrow_mut();
            if let Some(session) = pane.current_mut() {
                let changes = session.grid.focus_changed(focused);
                session.flush_input();
                return changes;
            }
            return WidgetChanges::empty();
        }
        self.video.focus_changed(focused)
    }

    fn visibility_changed(&mut self, visible: bool) -> WidgetChanges {
        if !visible && self.displaying_terminal {
            self.focus_changed(false)
        } else {
            WidgetChanges::empty()
        }
    }

    fn prepare_for_event(&mut self, text: &mut plico_renderer::TextContext) -> WidgetChanges {
        if self.displaying_terminal
            && let Some(session) = self.terminal.borrow_mut().current_mut()
        {
            return session.grid.prepare_for_event(text);
        }
        self.video.prepare_for_event(text)
    }

    fn poll_async_changes(&mut self) -> WidgetChanges {
        if self.displaying_terminal
            && let Some(session) = self.terminal.borrow_mut().current_mut()
        {
            let changes = session.grid.poll_async_changes();
            session.flush_input();
            return changes;
        }
        self.video.poll_async_changes()
    }

    fn ime_state(&self) -> Option<WidgetImeState> {
        if !self.displaying_terminal {
            return None;
        }
        self.terminal.borrow().current()?.grid.ime_state()
    }

    fn animation_deadline(&self) -> Option<Instant> {
        if !self.displaying_terminal {
            return None;
        }
        self.terminal.borrow().current()?.grid.animation_deadline()
    }

    fn set_frame_time(&mut self, time: plico_renderer::FrameTime) {
        if self.displaying_terminal
            && let Some(session) = self.terminal.borrow_mut().current_mut()
        {
            session.grid.set_frame_time(time);
        }
    }
}
