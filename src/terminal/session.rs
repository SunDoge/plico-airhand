use std::{
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use airhand_link::{
    Problem,
    controller::{
        Command, ConnectOptions, ControllerService, Frontend, SessionEvent, SessionInfo, SessionUi,
        TerminalResume, UiClosed,
    },
};
use airhand_proto::terminal::TermSize;
use plico_renderer::WakeCallback;
use plico_terminal::TerminalWidget;

const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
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
            SessionEvent::TerminalOpened { .. }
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
    Open,
    Waiting,
    Exited,
    Failed,
}

pub(super) struct Session {
    pub code: String,
    pub hostname: String,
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
        let size = TermSize::default();
        let mut session = Self {
            code,
            hostname: String::new(),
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
            waiting_until: None,
            open_deadline: None,
            retries: 0,
            size,
            sent_size: size,
        };
        session.connect();
        session
    }

    fn connect(&mut self) {
        self.connection = None;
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

    fn on_message(&mut self, message: Message) -> bool {
        match message {
            Message::Connected(connection) => {
                self.options.resume = Some(connection.info.resume);
                self.options.host_key = Some(connection.info.host_key.clone());
                self.options.pairing = None;
                self.hostname = connection.info.host_name.clone();
                self.connection = Some(connection);
                self.phase = Phase::Opening;
                self.sent_size = self.size;
                let result = self.command(|sid| Command::TerminalOpen {
                    sid,
                    term: TERM_ID,
                    size: self.size,
                    resume: self.resume.clone(),
                });
                if let Err(error) = result {
                    self.failed(error, true);
                } else {
                    self.open_deadline = Some(Instant::now() + OPEN_TIMEOUT);
                    self.wake_after(OPEN_TIMEOUT);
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
            }) => {
                if let Some(previous) = &self.resume {
                    if resumed && offset > previous.offset {
                        self.grid
                            .feed(b"\r\n[Some output is no longer available]\r\n");
                    } else if !resumed {
                        self.grid.feed(b"\x1bc");
                    }
                }
                self.resume = Some(TerminalResume { token, offset });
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

    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        let offset = self.resume.as_ref().map(|resume| resume.offset);
        while let Some(message) = self.inbox.as_ref().and_then(|rx| rx.try_recv().ok()) {
            changed |= self.on_message(message);
        }
        if self.phase == Phase::Open {
            if let Some(resume) = &self.resume
                && Some(resume.offset) != offset
            {
                let _ = self.command(|sid| Command::TerminalAck {
                    sid,
                    term: TERM_ID,
                    offset: resume.offset,
                });
            }
            if self.sent_size != self.size {
                self.sent_size = self.size;
                let _ = self.command(|sid| Command::TerminalResize {
                    sid,
                    term: TERM_ID,
                    size: self.size,
                });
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
        if self.phase != Phase::Open || bytes.is_empty() {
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
