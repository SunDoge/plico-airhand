use airhand_lib::{
    native_frontend::{HostPermissionStatus, HostRuntime, StartupStatus},
    status::{AppStatus, HostStatus, ServiceStatus},
};
use airhand_link::net::LinkConfig;
use airhand_link::{Problem, ServerState};
use plico_renderer::WakeCallback;
use std::{
    sync::{Arc, Mutex},
    thread,
};

use crate::i18n::Lang;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct HostSnapshot {
    pub online: bool,
    pub server: HostServerState,
    pub code: Option<u32>,
    pub pairing: Option<String>,
    pub pairing_locked: bool,
    pub paired: usize,
    pub controllers: Vec<ControllerSnapshot>,
    pub permissions: HostPermissionStatus,
    pub startup: StartupStatus,
    pub service: Option<ServiceStatus>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum HostServerState {
    #[default]
    Connecting,
    Connected,
    Disconnected(Problem),
}

impl HostSnapshot {
    pub fn status_text(&self, lang: Lang) -> String {
        if let Some(service) = self.service
            && !service.connected
        {
            return if service.elsewhere {
                tr!(
                    lang,
                    "远程访问正在另一个 Windows 用户会话中运行",
                    "Remote access is running in another Windows user session"
                )
                .into()
            } else if service.running {
                tr!(lang, "正在启动系统服务", "Starting the system service").into()
            } else {
                tr!(lang, "系统服务已停止", "The system service is stopped").into()
            };
        }
        match &self.server {
            HostServerState::Connecting => {
                tr!(lang, "正在连接中转服务器", "Connecting to the relay server").into()
            }
            HostServerState::Connected => tr!(
                lang,
                "本机可被安全访问",
                "This computer is ready for secure access"
            )
            .into(),
            HostServerState::Disconnected(reason) => tr!(
                lang,
                format!("服务器断开：{reason}"),
                format!("Server disconnected: {reason}")
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControllerSnapshot {
    pub name: String,
    pub address: String,
    pub safety: Option<String>,
}

pub struct HostBackend {
    // Drop the service first so its status sender closes and the watcher exits.
    runtime: HostRuntime,
    shared: Arc<Mutex<Shared>>,
    revision: u64,
    worker: Option<thread::JoinHandle<()>>,
}

struct Shared {
    snapshot: HostSnapshot,
    revision: u64,
    wake: WakeCallback,
}

impl HostBackend {
    pub fn new(link: Arc<LinkConfig>) -> Self {
        let runtime = HostRuntime::start(link, || std::process::exit(0));
        let hub = runtime.status();
        let mut receiver = hub.subscribe();
        airhand_lib::native_frontend::request_host_permissions();
        let snapshot = convert(&receiver.borrow());
        let shared = Arc::new(Mutex::new(Shared {
            snapshot,
            revision: 0,
            wake: Arc::new(|| {}),
        }));
        let watcher_shared = shared.clone();
        let worker = thread::Builder::new()
            .name("airhand-host-status".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("host status runtime should start");
                runtime.block_on(async move {
                    let mut permission_tick =
                        tokio::time::interval(std::time::Duration::from_secs(2));
                    permission_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    loop {
                        tokio::select! {
                            changed = receiver.changed() => {
                                if changed.is_err() {
                                    break;
                                }
                                receiver.borrow_and_update();
                            }
                            _ = permission_tick.tick() => {}
                        }
                        let next = convert(&receiver.borrow());
                        let wake = {
                            let mut shared = watcher_shared.lock().unwrap();
                            if next == shared.snapshot {
                                continue;
                            }
                            shared.snapshot = next;
                            shared.revision = shared.revision.wrapping_add(1);
                            shared.wake.clone()
                        };
                        wake();
                    }
                });
            })
            .expect("host status watcher should start");
        Self {
            runtime,
            shared,
            revision: 0,
            worker: Some(worker),
        }
    }

    pub fn snapshot(&self) -> HostSnapshot {
        self.shared.lock().unwrap().snapshot.clone()
    }

    pub fn poll(&mut self) -> bool {
        let revision = self.shared.lock().unwrap().revision;
        if revision == self.revision {
            return false;
        }
        self.revision = revision;
        true
    }

    pub fn set_wake_callback(&self, wake: WakeCallback) {
        self.shared.lock().unwrap().wake = wake;
    }

    pub fn new_pairing_code(&self) {
        self.runtime.new_pairing_code();
    }

    pub fn forget_paired(&self) {
        self.runtime.forget_paired();
    }

    pub fn kick_all(&self) {
        self.runtime.kick_all();
    }

    pub fn new_control_code(&self) {
        self.runtime.new_control_code();
    }

    pub fn controller_identity(&self) -> airhand_link::secure::Identity {
        self.runtime.controller_identity()
    }

    pub fn service_mode(&self) -> bool {
        self.runtime.service_mode()
    }

    pub fn set_startup(&self, on: bool) -> Result<StartupStatus, String> {
        self.runtime.set_startup(on)
    }

    pub fn save_devices(
        &self,
        devices: Vec<airhand_lib::native_frontend::Device>,
    ) -> anyhow::Result<Vec<airhand_lib::native_frontend::Device>> {
        self.runtime.save_devices(devices)
    }
}

impl Drop for HostBackend {
    fn drop(&mut self) {
        // Replacing the service drops it now, before waiting for the receiver.
        // HostService has no inert constructor, so the watcher is detached on
        // process shutdown if the sender remains alive briefly.
        let _ = self.worker.take();
    }
}

fn convert(status: &AppStatus) -> HostSnapshot {
    let host: &HostStatus = &status.host;
    let (online, server) = match &host.server {
        ServerState::Connecting => (false, HostServerState::Connecting),
        ServerState::Connected => (true, HostServerState::Connected),
        ServerState::Disconnected { reason } => {
            (false, HostServerState::Disconnected(reason.clone()))
        }
    };
    HostSnapshot {
        online,
        server,
        code: host.code,
        pairing: host.pairing.clone(),
        pairing_locked: host.pairing_locked,
        paired: host.paired,
        controllers: host
            .controllers
            .iter()
            .map(|controller| ControllerSnapshot {
                name: controller.peer.name.clone(),
                address: controller.peer.ip.to_string(),
                safety: controller.safety.clone(),
            })
            .collect(),
        permissions: airhand_lib::native_frontend::host_permissions(),
        startup: status.service.map_or_else(
            airhand_lib::native_frontend::startup_status,
            |service| {
                if service.autostart {
                    StartupStatus::On
                } else {
                    StartupStatus::Off
                }
            },
        ),
        service: status.service,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_status_is_localized_without_losing_the_problem() {
        let mut snapshot = HostSnapshot::default();
        assert_eq!(
            snapshot.status_text(Lang::En),
            "Connecting to the relay server"
        );

        snapshot.server = HostServerState::Connected;
        assert_eq!(snapshot.status_text(Lang::Zh), "本机可被安全访问");

        snapshot.server = HostServerState::Disconnected(Problem::ServerLost {
            detail: "timeout".into(),
        });
        let english = snapshot.status_text(Lang::En);
        assert!(english.starts_with("Server disconnected: "));
        assert!(english.contains("timeout"));
    }

    #[test]
    fn windows_service_state_takes_precedence_until_the_agent_is_connected() {
        let mut snapshot = HostSnapshot {
            service: Some(ServiceStatus {
                connected: false,
                running: true,
                elsewhere: false,
                autostart: true,
            }),
            ..Default::default()
        };
        assert_eq!(
            snapshot.status_text(Lang::En),
            "Starting the system service"
        );

        snapshot.service.as_mut().unwrap().elsewhere = true;
        assert!(
            snapshot
                .status_text(Lang::Zh)
                .contains("另一个 Windows 用户会话")
        );

        snapshot.service.as_mut().unwrap().running = false;
        snapshot.service.as_mut().unwrap().elsewhere = false;
        assert_eq!(
            snapshot.status_text(Lang::En),
            "The system service is stopped"
        );

        snapshot.service.as_mut().unwrap().connected = true;
        snapshot.server = HostServerState::Connected;
        assert_eq!(
            snapshot.status_text(Lang::En),
            "This computer is ready for secure access"
        );
    }
}
