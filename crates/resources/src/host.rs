//! Runs the `!Send` resource [`Runtime`] on its own thread and talks to the
//! async UDP server through a command channel and a shared outbox.

use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::core::{Outbound, Runtime};

#[derive(Clone, Debug)]
pub enum Command {
    PlayerJoined { id: u16, name: String },
    PlayerLeft { id: u16, reason: String },
    ClientEvent { player: u16, name: String, payload: Vec<u8> },
    ClientState { player: u16, key: String, value: Vec<u8>, delete: bool },
    ResyncState { player: u16 },
    StartResource(String),
    StopResource(String),
    RestartResource(String),
    Tick { now_ms: u64 },
    Shutdown,
}

pub struct ResourceHost {
    tx: Sender<Command>,
    outbox: Arc<Mutex<Vec<Outbound>>>,
    join: Option<JoinHandle<()>>,
}

/// Cloneable handle for sending commands to a running [`ResourceHost`] from
/// outside its thread (the UDP server uses it for console/remote lifecycle).
#[derive(Clone)]
pub struct ResourceSender {
    tx: Sender<Command>,
}

impl ResourceSender {
    pub fn send(&self, cmd: Command) -> bool {
        self.tx.send(cmd).is_ok()
    }

    pub fn start_resource(&self, name: &str) -> bool {
        self.send(Command::StartResource(name.to_string()))
    }

    pub fn stop_resource(&self, name: &str) -> bool {
        self.send(Command::StopResource(name.to_string()))
    }

    pub fn restart_resource(&self, name: &str) -> bool {
        self.send(Command::RestartResource(name.to_string()))
    }
}

impl ResourceHost {
    /// Starts the resource thread and waits until all resources in `resources_dir`
    /// are loaded, so the server can accept players right away.
    pub fn spawn(resources_dir: impl Into<PathBuf>) -> Self {
        Self::spawn_selected(resources_dir, None)
    }

    pub fn spawn_selected(resources_dir: impl Into<PathBuf>, names: Option<Vec<String>>) -> Self {
        let dir = resources_dir.into();
        let (tx, rx) = mpsc::channel::<Command>();
        let outbox = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::clone(&outbox);
        let (ready_tx, ready_rx) = mpsc::channel::<()>();
        let join = std::thread::Builder::new()
            .name("vice-resources".into())
            .spawn(move || {
                let rt = Runtime::new(dir);
                rt.set_quiet(true);
                if let Some(names) = names {
                    for name in names {
                        if let Err(e) = rt.start_resource(&name) {
                            rt.log(format!("[{name}] start failed: {e}"));
                        }
                    }
                } else {
                    rt.load_all();
                }
                {
                    let mut g = shared.lock().unwrap();
                    g.extend(rt.drain_outbox());
                }
                let _ = ready_tx.send(());
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        Command::Shutdown => break,
                        Command::PlayerJoined { id, name } => rt.player_joined(id, &name),
                        Command::PlayerLeft { id, reason } => rt.player_left(id, &reason),
                        Command::ClientEvent { player, name, payload } => rt.client_event(player, &name, payload),
                        Command::ClientState { player, key, value, delete } => rt.client_state(player, &key, &value, delete),
                        Command::ResyncState { player } => rt.resync_state(player),
                        Command::StartResource(name) => {
                            if let Err(e) = rt.start_resource(&name) {
                                rt.log(format!("[{name}] start failed: {e}"));
                            }
                        }
                        Command::StopResource(name) => rt.stop_resource(&name),
                        Command::RestartResource(name) => {
                            if let Err(e) = rt.restart_resource(&name) {
                                rt.log(format!("[{name}] restart failed: {e}"));
                            }
                        }
                        Command::Tick { now_ms } => rt.tick(now_ms),
                    }
                    let drained = rt.drain_outbox();
                    if !drained.is_empty() {
                        shared.lock().unwrap().extend(drained);
                    }
                }
                let rest = rt.drain_outbox();
                if !rest.is_empty() {
                    shared.lock().unwrap().extend(rest);
                }
            })
            .expect("spawn resource thread");
        let _ = ready_rx.recv();
        Self { tx, outbox, join: Some(join) }
    }

    pub fn send(&self, cmd: Command) -> bool {
        self.tx.send(cmd).is_ok()
    }

    pub fn sender(&self) -> ResourceSender {
        ResourceSender { tx: self.tx.clone() }
    }

    /// Takes everything scripts produced since the last call.
    pub fn drain(&self) -> Vec<Outbound> {
        let mut g = self.outbox.lock().unwrap();
        std::mem::take(&mut *g)
    }

    pub fn shutdown(mut self) {
        self.stop_thread();
    }

    fn stop_thread(&mut self) {
        let _ = self.tx.send(Command::Shutdown);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for ResourceHost {
    fn drop(&mut self) {
        if self.join.is_some() {
            self.stop_thread();
        }
    }
}
