use std::{
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use crate::i18n::Lang;
use airhand_link::{
    Problem,
    controller::{
        AvailableTerminal, Command, ConnectOptions, ControllerService, Frontend, SessionEvent,
        SessionInfo, SessionUi, TerminalResume, UiClosed,
    },
};
use airhand_proto::terminal::TermSize;
use plico_renderer::WakeCallback;
use plico_terminal::TerminalWidget;

const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
const LIST_TIMEOUT: Duration = Duration::from_secs(3);
const TERM_ID: u32 = 1;

#[derive(Clone)]
pub(crate) struct Transport {
    pub service: Arc<ControllerService>,
    pub runtime: tokio::runtime::Handle,
}

struct Connection {
    service: Arc<ControllerService>,
    info: SessionInfo,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.service.disconnect(self.info.sid);
    }
}

enum Message {
    Connected(Connection),
    Failed(Problem),
    Event(SessionEvent),
}

struct Sink {
    tx: mpsc::Sender<Message>,
    wake: WakeCallback,
}

impl Sink {
    fn send(&self, message: Message) -> Result<(), UiClosed> {
        self.tx.send(message).map_err(|_| UiClosed)?;
        (self.wake)();
        Ok(())
    }
}

impl SessionUi for Sink {
    fn packet(&self, _packet: Vec<u8>) -> Result<(), UiClosed> {
        // Terminal-only sessions carry no desktop media.
        Ok(())
    }

    fn event(&self, event: SessionEvent) -> Result<(), UiClosed> {
        match event {
            SessionEvent::TerminalAvailable { .. }
            | SessionEvent::TerminalOpened { .. }
            | SessionEvent::TerminalOutput { .. }
            | SessionEvent::TerminalExited { .. }
            | SessionEvent::TerminalFailed { .. }
            | SessionEvent::Closed { .. } => self.send(Message::Event(event)),
            _ => Ok(()),
        }
    }
}

#[derive(PartialEq, Eq)]
pub(super) enum Phase {
    Connecting,
    Opening,
    Choosing,
    Open,
    Waiting,
    Exited,
    Failed,
}

pub(super) struct Session {
    pub code: String,
    pub hostname: String,
    pub number: Option<u32>,
    pub phase: Phase,
    pub problem: Option<Problem>,
    pub message: Option<String>,
    pub pairing: String,
    pub grid: TerminalWidget,
    pub authenticated: Option<SessionInfo>,
    transport: Transport,
    wake: WakeCallback,
    options: ConnectOptions,
    connection: Option<Connection>,
    inbox: Option<mpsc::Receiver<Message>>,
    resume: Option<TerminalResume>,
    available: Option<Vec<AvailableTerminal>>,
    list_deadline: Option<Instant>,
    replay_until: u64,
    waiting_until: Option<Instant>,
    open_deadline: Option<Instant>,
    retries: u32,
    size: TermSize,
    sent_size: TermSize,
}

impl Session {
    pub fn start(
        code: String,
        transport: Transport,
        options: ConnectOptions,
        wake: WakeCallback,
    ) -> Self {
        let mut session = Self::new(code, transport, options, wake);
        session.connect();
        session
    }

    fn new(
        code: String,
        transport: Transport,
        options: ConnectOptions,
        wake: WakeCallback,
    ) -> Self {
        let size = TermSize::default();
        Self {
            code,
            hostname: String::new(),
            number: None,
            phase: Phase::Connecting,
            problem: None,
            message: None,
            pairing: String::new(),
            grid: new_grid(&wake),
            authenticated: None,
            transport,
            wake,
            options,
            connection: None,
            inbox: None,
            resume: None,
            available: None,
            list_deadline: None,
            replay_until: 0,
            waiting_until: None,
            open_deadline: None,
            retries: 0,
            size,
            sent_size: size,
        }
    }

    fn connect(&mut self) {
        self.connection = None;
        self.available = None;
        self.list_deadline = None;
        self.waiting_until = None;
        self.open_deadline = None;
        self.problem = None;
        self.message = None;
        self.phase = Phase::Connecting;
        let (tx, rx) = mpsc::channel();
        self.inbox = Some(rx);
        let sink = Arc::new(Sink {
            tx,
            wake: self.wake.clone(),
        });
        let service = self.transport.service.clone();
        let code = self.code.clone();
        let mut options = self.options.clone();
        let established = self.resume.is_some();
        self.transport.runtime.spawn(async move {
            let mut result = service
                .connect(&code, options.clone(), sink.clone(), Frontend::Browser)
                .await;
            if matches!(result, Err(Problem::Kicked)) && options.resume.is_some() && !established {
                options.resume = None;
                result = service
                    .connect(&code, options, sink.clone(), Frontend::Browser)
                    .await;
            }
            let message = match result {
                Ok(info) => Message::Connected(Connection { service, info }),
                Err(error) => Message::Failed(error),
            };
            // If the user closed the tab while connecting, the connection in
            // the undelivered message disconnects when it is dropped.
            let _ = sink.send(message);
        });
    }

    pub fn needs_pairing(&self) -> bool {
        matches!(
            self.problem,
            Some(Problem::PairingRequired | Problem::PairingFailed)
        )
    }

    pub fn retry(&mut self) {
        if matches!(self.phase, Phase::Exited | Phase::Failed) && self.resume.is_none() {
            self.resume = None;
            self.grid = new_grid(&self.wake);
        }
        if !self.pairing.is_empty() {
            self.options.pairing = Some(std::mem::take(&mut self.pairing));
            self.options.resume = None;
        }
        self.retries = 0;
        self.connect();
    }

    fn wake_after(&self, delay: Duration) {
        let wake = self.wake.clone();
        self.transport.runtime.spawn(async move {
            tokio::time::sleep(delay).await;
            wake();
        });
    }

    fn command(&self, command: impl FnOnce(u32) -> Command) -> Result<(), Problem> {
        let connection = self.connection.as_ref().ok_or(Problem::NotConnected)?;
        self.transport.service.command(command(connection.info.sid))
    }

    fn failed(&mut self, problem: Problem, retry: bool) {
        self.connection = None;
        self.list_deadline = None;
        self.inbox = None;
        self.open_deadline = None;
        let wait = match problem {
            Problem::HostOffline if retry => Some(Duration::from_secs(10)),
            _ if retry && self.retries < 8 => Some(Duration::from_secs(1 << self.retries.min(3))),
            _ => None,
        };
        self.problem = Some(problem);
        if let Some(delay) = wait {
            self.retries += 1;
            self.phase = Phase::Waiting;
            self.waiting_until = Some(Instant::now() + delay);
            self.wake_after(delay);
        } else {
            self.phase = Phase::Failed;
        }
    }

    fn open_terminal(&mut self) {
        self.list_deadline = None;
        if self.resume.is_none() && self.terminal_choices().len() > 1 {
            self.phase = Phase::Choosing;
            return;
        }
        if let Some(mut available) = self.available.take()
            && self.resume.is_none()
            && available.len() == 1
        {
            self.resume = available.pop().map(|terminal| TerminalResume {
                token: terminal.token,
                offset: 0,
            });
        }
        self.phase = Phase::Opening;
        self.sent_size = self.size;
        match self.command(|sid| Command::TerminalOpen {
            sid,
            term: TERM_ID,
            size: self.size,
            resume: self.resume.clone(),
        }) {
            Err(error) => self.failed(error, true),
            Ok(()) => {
                self.open_deadline = Some(Instant::now() + OPEN_TIMEOUT);
                self.wake_after(OPEN_TIMEOUT);
            }
        }
    }

    pub fn terminal_choices(&self) -> &[AvailableTerminal] {
        self.available.as_deref().unwrap_or_default()
    }

    pub fn choose_terminal(&mut self, index: Option<usize>) {
        if self.phase != Phase::Choosing {
            return;
        }
        self.resume = match index {
            Some(index) => {
                let Some(terminal) = self.terminal_choices().get(index) else {
                    return;
                };
                Some(TerminalResume {
                    token: terminal.token.clone(),
                    offset: 0,
                })
            }
            None => None,
        };
        self.available = None;
        self.open_terminal();
    }

    fn on_message(&mut self, message: Message, lang: Lang) -> bool {
        match message {
            Message::Connected(connection) => {
                self.options.resume = Some(connection.info.resume);
                self.options.host_key = Some(connection.info.host_key.clone());
                self.options.pairing = None;
                self.hostname = connection.info.host_name.clone();
                self.connection = Some(connection);
                self.phase = Phase::Opening;
                if self.resume.is_some() || self.available.is_some() {
                    self.open_terminal();
                } else {
                    self.list_deadline = Some(Instant::now() + LIST_TIMEOUT);
                    self.wake_after(LIST_TIMEOUT);
                }
            }
            Message::Event(SessionEvent::TerminalAvailable { terminals }) => {
                if self.phase == Phase::Connecting || self.list_deadline.is_some() {
                    self.available = Some(terminals);
                    if self.list_deadline.is_some() {
                        self.open_terminal();
                    }
                }
            }
            Message::Failed(problem) => {
                let retry = matches!(problem, Problem::HostOffline)
                    || crate::remote::problem_waits_for_server(&problem) && self.resume.is_some();
                self.failed(problem, retry);
            }
            Message::Event(SessionEvent::TerminalOpened {
                term: TERM_ID,
                token,
                offset,
                resumed,
                replay,
                number,
            }) => {
                if let Some(previous) = &self.resume {
                    if resumed && offset > previous.offset {
                        self.grid.feed(tr!(lang,
                            "\r\n\x1b[2m……断开期间有一段输出没有留住……\x1b[0m\r\n",
                            "\r\n\x1b[2m… some output while disconnected was too much to keep …\x1b[0m\r\n"
                        ).as_bytes());
                    } else if !resumed {
                        // Like the official console, keep the previous output
                        // visible when the host has to start a new shell.
                        self.grid.feed(tr!(lang,
                            "\r\n\x1b[2m（原来的终端已经不在了，这是一个新的终端）\x1b[0m\r\n",
                            "\r\n\x1b[2m(The previous terminal is gone, this is a new one)\x1b[0m\r\n"
                        ).as_bytes());
                    }
                }
                self.resume = Some(TerminalResume { token, offset });
                self.number = number;
                self.replay_until = replay;
                self.authenticated = self.connection.as_ref().map(|link| SessionInfo {
                    // Airhand formats the code for display. Saved devices use the six digits.
                    code: self.code.clone(),
                    ..link.info.clone()
                });
                self.phase = Phase::Open;
                self.open_deadline = None;
                self.retries = 0;
            }
            Message::Event(SessionEvent::TerminalOutput {
                term: TERM_ID,
                data,
                bytes,
            }) if self.phase == Phase::Open => {
                self.grid.feed(data.as_bytes());
                if let Some(resume) = &mut self.resume {
                    resume.offset += u64::from(bytes);
                }
                return false;
            }
            Message::Event(SessionEvent::TerminalExited {
                term: TERM_ID,
                code,
            }) => {
                self.phase = Phase::Exited;
                self.resume = None;
                self.open_deadline = None;
                self.message = code.map(|code| code.to_string());
            }
            Message::Event(SessionEvent::TerminalFailed {
                term: TERM_ID,
                error,
                detail,
            }) => {
                self.phase = Phase::Failed;
                self.open_deadline = None;
                self.resume = None;
                self.message = Some(detail.unwrap_or_else(|| format!("{error:?}")));
            }
            Message::Event(SessionEvent::Closed { reason, retry }) => {
                self.failed(reason, retry && self.phase != Phase::Exited);
            }
            _ => return false,
        }
        true
    }

    pub fn poll(&mut self, lang: Lang) -> bool {
        let mut changed = false;
        let offset = self.resume.as_ref().map(|resume| resume.offset);
        while let Some(message) = self.inbox.as_ref().and_then(|rx| rx.try_recv().ok()) {
            changed |= self.on_message(message, lang);
        }
        if self
            .list_deadline
            .is_some_and(|time| Instant::now() >= time)
        {
            self.open_terminal();
            changed = true;
        }
        if self.phase == Phase::Open {
            if let Some(resume) = &self.resume
                && Some(resume.offset) != offset
                && let Err(error) = self.command(|sid| Command::TerminalAck {
                    sid,
                    term: TERM_ID,
                    offset: resume.offset,
                })
            {
                self.failed(error, true);
                changed = true;
            }
            if self.phase == Phase::Open && self.sent_size != self.size {
                let size = self.size;
                match self.command(|sid| Command::TerminalResize {
                    sid,
                    term: TERM_ID,
                    size,
                }) {
                    Ok(()) => self.sent_size = size,
                    Err(error) => {
                        self.failed(error, true);
                        changed = true;
                    }
                }
            }
        }
        if self
            .waiting_until
            .is_some_and(|time| Instant::now() >= time)
        {
            self.connect();
            changed = true;
        }
        if self
            .open_deadline
            .is_some_and(|time| Instant::now() >= time)
        {
            self.failed(Problem::TerminalUnavailable, false);
            changed = true;
        }
        let redraw = self.grid.poll_native_events();
        self.flush_input();
        changed || redraw
    }

    pub fn set_size(&mut self, size: TermSize) {
        let size = size.sanitized();
        if self.size != size {
            self.size = size;
            (self.wake)();
        }
    }

    pub fn flush_input(&mut self) {
        let bytes = self.grid.take_input();
        if self.phase != Phase::Open
            || bytes.is_empty()
            || self
                .resume
                .as_ref()
                .is_some_and(|resume| resume.offset < self.replay_until)
        {
            return;
        }
        let pending = String::from_utf8_lossy(&bytes);
        let mut remaining = &pending[..pending.floor_char_boundary(512 * 1024)];
        while !remaining.is_empty() {
            let split = remaining.floor_char_boundary(64 * 1024);
            let (chunk, tail) = remaining.split_at(split);
            if let Err(error) = self.command(|sid| Command::TerminalInput {
                sid,
                term: TERM_ID,
                data: chunk.to_owned(),
            }) {
                self.failed(error, true);
                break;
            }
            remaining = tail;
        }
    }
}

fn new_grid(wake: &WakeCallback) -> TerminalWidget {
    let mut grid = TerminalWidget::headless(80, 24);
    grid.install_native_wake(wake.clone());
    grid
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.command(|sid| Command::TerminalClose { sid, term: TERM_ID });
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
