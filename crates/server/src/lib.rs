//! 6M UDP server.
//!
//! Phase 0 responsibilities: sessions (HELLO/WELCOME/REFUSE/BYE), shared clock
//! (PING/PONG), ingesting 20 Hz pose updates and sending each player a 20 Hz
//! snapshot of the other players within its culling radius.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use vice_proto as proto;
pub mod assets;
use proto::{Message, Pose, SnapshotEntry};
use vice_resources::{Command as ResourceCommand, EventTarget, Outbound, ResourceHost, ResourceSender, StateTarget};

const EVENT_RETRY_MS: u64 = 200;
const EVENT_TIMEOUT_MS: u64 = 5000;
const SEEN_CLIENT_EVENTS_KEEP: usize = 64;
const MAX_PENDING_EVENTS: usize = 4096;

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub bind: SocketAddr,
    pub tick_hz: u8,
    pub cull_radius_m: f32,
    pub max_players: usize,
    pub client_timeout_ms: u64,
    pub quiet: bool,
    /// Folder of resources started with the server (phase 2 scripts).
    pub resources_dir: Option<PathBuf>,
    /// Explicit startup resource list; None loads all discovered resources.
    pub startup_resources: Option<Vec<String>>,
    pub client_downloads: bool,
    /// Client statebag keys they may not write; `foo*` matches prefixes.
    /// Keys starting with `_` are always protected.
    pub protected_state_keys: Vec<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0:7777".parse().unwrap(),
            tick_hz: proto::DEFAULT_TICK_HZ,
            cull_radius_m: proto::DEFAULT_CULL_RADIUS_M,
            max_players: 64,
            client_timeout_ms: 5000,
            quiet: false,
            resources_dir: None,
            startup_resources: None,
            client_downloads: false,
            protected_state_keys: Vec::new(),
        }
    }
}

pub struct ServerHandle {
    pub addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    join: JoinHandle<()>,
    resources: Option<ResourceSender>,
    _assets: Option<assets::ClientAssetHost>,
}

impl ServerHandle {
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = self.join.await;
    }

    pub fn resources(&self) -> Option<ResourceSender> {
        self.resources.clone()
    }

    pub fn start_resource(&self, name: &str) -> bool {
        self.resources.as_ref().is_some_and(|r| r.start_resource(name))
    }

    pub fn stop_resource(&self, name: &str) -> bool {
        self.resources.as_ref().is_some_and(|r| r.stop_resource(name))
    }

    pub fn restart_resource(&self, name: &str) -> bool {
        self.resources.as_ref().is_some_and(|r| r.restart_resource(name))
    }
}

/// Binds and starts serving in a background task. The handle exposes the real
/// bound address (useful with port 0 in tests).
pub async fn spawn(mut config: ServerConfig) -> io::Result<ServerHandle> {
    if config.max_players == 0 || config.max_players > u16::MAX as usize - 1 || config.tick_hz == 0 || !config.cull_radius_m.is_finite() || config.cull_radius_m <= 0.0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid server capacity, tick rate or culling radius"));
    }
    let socket = UdpSocket::bind(config.bind).await?;
    config.bind = socket.local_addr()?;
    let addr = config.bind;
    let client_assets = if config.client_downloads {
        let dir = config.resources_dir.as_ref().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "client downloads require a resources directory"))?;
        let archive = assets::build_client_pack(dir, config.startup_resources.as_deref()).map_err(io::Error::other)?;
        Some(assets::ClientAssetHost::bind(addr, archive)?)
    } else { None };
    let resources = config.resources_dir.as_ref().map(|dir| ResourceHost::spawn_selected(dir, config.startup_resources.clone()));
    let sender = resources.as_ref().map(ResourceHost::sender);
    let (tx, rx) = oneshot::channel();
    let join = tokio::spawn(async move {
        if let Err(e) = serve(socket, config, rx, resources).await {
            eprintln!("vice-server: fatal: {e}");
        }
    });
    Ok(ServerHandle { addr, shutdown: Some(tx), join, resources: sender, _assets: client_assets })
}

fn state_key_protected(patterns: &[String], key: &str) -> bool {
    if key.starts_with('_') {
        return true;
    }
    patterns.iter().any(|p| match p.strip_suffix('*') {
        Some(prefix) => key.starts_with(prefix),
        None => key == p,
    })
}

struct Player {
    id: u16,
    addr: SocketAddr,
    name: String,
    nonce: u32,
    pose: Option<Pose>,
    last_seen: Instant,
    last_move_ms: u32,
    moves: u64,
    seen_client_events: VecDeque<u32>,
}

struct PendingEvent {
    addr: SocketAddr,
    name: String,
    payload: Vec<u8>,
    first_sent: Instant,
    last_sent: Instant,
}

struct Server {
    cfg: ServerConfig,
    started: Instant,
    players: HashMap<SocketAddr, Player>,
    next_id: u16,
    snapshot_seq: u32,
    entries: Vec<SnapshotEntry>,
    resources: Option<ResourceHost>,
    next_event_id: u32,
    pending_events: HashMap<(u16, u32), PendingEvent>,
    next_sync_id: u32,
    active_sync: HashMap<SocketAddr, u32>,
}

async fn serve(
    socket: UdpSocket,
    cfg: ServerConfig,
    mut shutdown: oneshot::Receiver<()>,
    resources: Option<ResourceHost>,
) -> io::Result<()> {
    let tick_ms = (1000 / cfg.tick_hz.max(1) as u64).max(5);
    let mut server = Server::new(cfg, resources);
    if !server.cfg.quiet {
        println!(
            "vice-server: listening on {} | {} Hz ticks | cull {} m | max {} players{}",
            server.cfg.bind,
            server.cfg.tick_hz,
            server.cfg.cull_radius_m,
            server.cfg.max_players,
            if server.resources.is_some() { " | resources on" } else { "" }
        );
    }
    let mut buf = [0u8; 2048];
    let mut out = [0u8; proto::MAX_DATAGRAM];
    let mut ticker = tokio::time::interval(Duration::from_millis(tick_ms));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await; // the first tick completes immediately
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            res = socket.recv_from(&mut buf) => {
                match res {
                    Ok((n, from)) => {
                        server.on_datagram(&socket, &buf[..n], from, &mut out).await;
                        server.pump_resources(&socket, &mut out).await;
                    }
                    Err(e) => {
                        // ICMP port-unreachable from a departed client can surface here; keep serving.
                        if !server.cfg.quiet { eprintln!("vice-server: recv error: {e}"); }
                    }
                }
            }
            _ = ticker.tick() => server.on_tick(&socket, &mut out).await,
        }
    }
    if let Some(host) = server.resources.take() {
        host.shutdown();
    }
    if !server.cfg.quiet {
        println!("vice-server: shutting down ({} players online)", server.players.len());
    }
    Ok(())
}

impl Server {
    fn new(cfg: ServerConfig, resources: Option<ResourceHost>) -> Self {
        Self {
            cfg,
            started: Instant::now(),
            players: HashMap::new(),
            next_id: 1,
            snapshot_seq: 0,
            entries: Vec::with_capacity(proto::MAX_SNAPSHOT_ENTRIES),
            resources,
            next_event_id: 1,
            pending_events: HashMap::new(),
            next_sync_id: 1,
            active_sync: HashMap::new(),
        }
    }

    fn now_ms(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    fn alloc_id(&mut self) -> u16 {
        loop {
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1).max(1);
            if id != 0 && !self.players.values().any(|p| p.id == id) {
                return id;
            }
        }
    }

    async fn on_datagram(&mut self, socket: &UdpSocket, data: &[u8], from: SocketAddr, out: &mut [u8]) {
        // Fixed-size status request: reply is the same size, with a matching nonce.
        if data.len() == 32 && &data[..8] == b"6MSTAT01" {
            let mut response = [0u8; 32];
            response[..16].copy_from_slice(&data[..16]);
            response[16..20].copy_from_slice(&(self.players.len() as u32).to_le_bytes());
            response[20..24].copy_from_slice(&(self.cfg.max_players as u32).to_le_bytes());
            let _ = socket.send_to(&response, from).await;
            return;
        }
        let msg = match proto::decode(data) {
            Ok(m) => m,
            Err(_) => return,
        };
        match msg {
            Message::Hello { version, name, nonce } => self.on_hello(socket, from, version, name, nonce, out).await,
            Message::Ping { seq, client_ms } => {
                let server_ms = self.now_ms();
                let Some(p) = self.players.get_mut(&from) else { return };
                p.last_seen = Instant::now();
                if let Ok(n) = proto::encode_pong(out, seq, client_ms, server_ms) {
                    let _ = socket.send_to(&out[..n], from).await;
                }
            }
            Message::Move { seq: _, sample_ms, pose } => {
                let Some(p) = self.players.get_mut(&from) else { return };
                if p.pose.is_some() && (sample_ms.wrapping_sub(p.last_move_ms) as i32) < 0 {
                    // A reordered sample older than what we already hold.
                    return;
                }
                p.pose = Some(pose);
                p.last_move_ms = sample_ms;
                p.last_seen = Instant::now();
                p.moves += 1;
            }
            Message::Bye { .. } => {
                if let Some(p) = self.players.remove(&from) {
                    self.log_leave(&p, "left");
                    self.on_player_left(p.id, "disconnected");
                }
            }
            Message::Event { id, name, payload } => {
                let Some(p) = self.players.get_mut(&from) else { return };
                p.last_seen = Instant::now();
                let player = p.id;
                let mut fresh = false;
                if !p.seen_client_events.contains(&id) {
                    p.seen_client_events.push_back(id);
                    while p.seen_client_events.len() > SEEN_CLIENT_EVENTS_KEEP {
                        p.seen_client_events.pop_front();
                    }
                    fresh = true;
                }
                if fresh {
                    if let Some(host) = &self.resources {
                        let _ = host.send(ResourceCommand::ClientEvent { player, name: name.to_string(), payload: payload.to_vec() });
                    }
                }
                // Ack retransmits too, otherwise a lost ack keeps the client resending forever.
                if let Ok(n) = proto::encode_event_ack(out, id) {
                    let _ = socket.send_to(&out[..n], from).await;
                }
            }
            Message::EventAck { id } => {
                if let Some(p) = self.players.get(&from) {
                    self.pending_events.remove(&(p.id, id));
                }
            }
            Message::State { bag, target: _, delete, key, value } => {
                // Clients may only change their own player bag; GlobalState is server-only.
                if bag != proto::bags::PLAYER {
                    return;
                }
                let Some(player) = self.players.get_mut(&from).map(|p| {
                    p.last_seen = Instant::now();
                    p.id
                }) else {
                    return;
                };
                let rejected = state_key_protected(&self.cfg.protected_state_keys, key);
                if rejected {
                    if !self.cfg.quiet {
                        println!("vice-server: rejected protected state '{key}' from player #{player}");
                    }
                } else if let Some(host) = &self.resources {
                    let _ = host.send(ResourceCommand::ClientState {
                        player,
                        key: key.to_string(),
                        value: value.to_vec(),
                        delete,
                    });
                }
                if let Ok(n) = proto::encode_state_ack(out, proto::bags::PLAYER, player, rejected, key) {
                    let _ = socket.send_to(&out[..n], from).await;
                }
            }
            Message::StateRequest => {
                let Some(player) = self.players.get_mut(&from).map(|p| {
                    p.last_seen = Instant::now();
                    p.id
                }) else {
                    return;
                };
                if let Some(host) = &self.resources {
                    let _ = host.send(ResourceCommand::ResyncState { player });
                }
            }
            _ => {}
        }
    }

    async fn on_hello(&mut self, socket: &UdpSocket, from: SocketAddr, version: u16, name: &str, nonce: u32, out: &mut [u8]) {
        if version != proto::PROTOCOL_VERSION {
            let reason = format!("protocol version {version} != {}", proto::PROTOCOL_VERSION);
            self.refuse(socket, from, proto::RefuseCode::VersionMismatch, &reason, out).await;
            return;
        }
        let name = name.trim();
        if name.is_empty() || name.chars().any(|c| c.is_control()) {
            self.refuse(socket, from, proto::RefuseCode::BadName, "name is empty or has control characters", out).await;
            return;
        }
        // A retried HELLO from a session we already know: just repeat the WELCOME.
        if let Some(existing) = self.players.get(&from) {
            if existing.nonce == nonce {
                let w = self.welcome(existing);
                self.send_welcome(socket, from, &w, out).await;
            }
            return;
        }
        if self.players.len() >= self.cfg.max_players {
            self.refuse(socket, from, proto::RefuseCode::ServerFull, "server is full", out).await;
            return;
        }
        let id = self.alloc_id();
        let now = Instant::now();
        let player = Player {
            id,
            addr: from,
            name: name.to_string(),
            nonce,
            pose: None,
            last_seen: now,
            last_move_ms: 0,
            moves: 0,
            seen_client_events: VecDeque::new(),
        };
        let w = self.welcome(&player);
        self.players.insert(from, player);
        if !self.cfg.quiet {
            println!("vice-server: #{} '{}' joined from {} ({} online)", id, name, from, self.players.len());
        }
        self.send_welcome(socket, from, &w, out).await;
        if let Some(host) = &self.resources {
            let _ = host.send(ResourceCommand::PlayerJoined { id, name: name.to_string() });
        }
    }

    fn welcome(&self, p: &Player) -> proto::Welcome {
        proto::Welcome {
            player_id: p.id,
            nonce: p.nonce,
            tick_hz: self.cfg.tick_hz,
            snapshots_hz: self.cfg.tick_hz,
            delay_ms: proto::DEFAULT_DELAY_MS,
            cull_radius_m: self.cfg.cull_radius_m.round().clamp(0.0, u16::MAX as f32) as u16,
            server_ms: self.now_ms(),
        }
    }

    async fn send_welcome(&self, socket: &UdpSocket, to: SocketAddr, w: &proto::Welcome, out: &mut [u8]) {
        if let Ok(n) = proto::encode_welcome(out, w) {
            let _ = socket.send_to(&out[..n], to).await;
        }
    }

    async fn refuse(&self, socket: &UdpSocket, to: SocketAddr, code: proto::RefuseCode, reason: &str, out: &mut [u8]) {
        if let Ok(n) = proto::encode_refuse(out, code, reason) {
            let _ = socket.send_to(&out[..n], to).await;
        }
        if !self.cfg.quiet {
            println!("vice-server: refused {to}: {reason}");
        }
    }

    fn log_leave(&self, p: &Player, what: &str) {
        if !self.cfg.quiet {
            println!(
                "vice-server: #{} '{}' {} after {} moves ({} online)",
                p.id,
                p.name,
                what,
                p.moves,
                self.players.len()
            );
        }
    }

    async fn on_tick(&mut self, socket: &UdpSocket, out: &mut [u8]) {
        let timeout = Duration::from_millis(self.cfg.client_timeout_ms);
        let now = Instant::now();
        let dropped: Vec<SocketAddr> = self.players.iter().filter(|(_, p)| now.duration_since(p.last_seen) > timeout).map(|(a, _)| *a).collect();
        for addr in dropped {
            if let Some(p) = self.players.remove(&addr) {
                self.log_leave(&p, "timed out");
                self.on_player_left(p.id, "timed out");
            }
        }
        self.retransmit_events(socket).await;
        let server_ms = self.now_ms();
        let radius_sq = self.cfg.cull_radius_m * self.cfg.cull_radius_m;
        // Collect poses first so we do not hold a borrow of self.players while sending.
        let mut poses: Vec<(u16, Pose)> = self.players.values().filter_map(|p| p.pose.map(|pose| (p.id, pose))).collect();
        if poses.is_empty() {
            self.snapshot_seq = self.snapshot_seq.wrapping_add(1);
            self.pump_resources(socket, out).await;
            return;
        }
        poses.sort_by_key(|(id, _)| *id);
        let recipients: Vec<(SocketAddr, u16, Pose)> = self.players.values().filter_map(|p| p.pose.map(|pose| (p.addr, p.id, pose))).collect();
        for (addr, id, my_pose) in recipients {
            self.entries.clear();
            for &(other_id, pose) in &poses {
                if other_id == id {
                    continue;
                }
                if my_pose.pos.dist_sq(pose.pos) <= radius_sq {
                    self.entries.push(SnapshotEntry { player_id: other_id, pose });
                }
            }
            if let Ok(n) = proto::encode_snapshot(out, server_ms, self.snapshot_seq, &self.entries) {
                let _ = socket.send_to(&out[..n], addr).await;
            }
        }
        self.snapshot_seq = self.snapshot_seq.wrapping_add(1);
        self.pump_resources(socket, out).await;
    }

    fn on_player_left(&mut self, id: u16, reason: &str) {
        self.pending_events.retain(|(pid, _), _| *pid != id);
        self.active_sync.retain(|addr, _| self.players.get(addr).is_some_and(|p| p.id != id));
        if let Some(host) = &self.resources {
            let _ = host.send(ResourceCommand::PlayerLeft { id, reason: reason.to_string() });
        }
    }

    async fn retransmit_events(&mut self, socket: &UdpSocket) {
        if self.pending_events.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut buf = [0u8; proto::MAX_DATAGRAM];
        let mut expired: Vec<(u16, u32)> = Vec::new();
        for (&(pid, id), ev) in self.pending_events.iter_mut() {
            if now.duration_since(ev.first_sent).as_millis() as u64 >= EVENT_TIMEOUT_MS {
                expired.push((pid, id));
                continue;
            }
            if now.duration_since(ev.last_sent).as_millis() as u64 >= EVENT_RETRY_MS {
                if let Ok(n) = proto::encode_event(&mut buf, id, &ev.name, &ev.payload) {
                    let _ = socket.send_to(&buf[..n], ev.addr).await;
                }
                ev.last_sent = now;
            }
        }
        for key in expired {
            self.pending_events.remove(&key);
        }
    }

    /// Sends script output to clients and forwards the server clock to scripts.
    async fn pump_resources(&mut self, socket: &UdpSocket, out: &mut [u8]) {
        let Some(host) = self.resources.as_ref() else { return };
        let now_ms = self.now_ms() as u64;
        let _ = host.send(ResourceCommand::Tick { now_ms });
        let items = host.drain();
        for item in items {
            self.handle_outbound(socket, item, out).await;
        }
    }

    async fn handle_outbound(&mut self, socket: &UdpSocket, item: Outbound, out: &mut [u8]) {
        match item {
            Outbound::Log(line) => {
                if !self.cfg.quiet {
                    println!("vice-resources: {line}");
                }
            }
            Outbound::ClientEvent { target, name, payload } => {
                let recipients: Vec<(u16, SocketAddr)> = match target {
                    EventTarget::All => self.players.values().map(|p| (p.id, p.addr)).collect(),
                    EventTarget::Player(id) => self.players.values().filter(|p| p.id == id).map(|p| (p.id, p.addr)).collect(),
                };
                if recipients.is_empty() {
                    return;
                }
                if self.pending_events.len() + recipients.len() > MAX_PENDING_EVENTS {
                    if !self.cfg.quiet {
                        eprintln!("vice-server: too many unacknowledged events; dropping '{name}'");
                    }
                    return;
                }
                let id = self.next_event_id;
                self.next_event_id = self.next_event_id.wrapping_add(1).max(1);
                let n = match proto::encode_event(out, id, &name, &payload) {
                    Ok(n) => n,
                    Err(e) => {
                        if !self.cfg.quiet {
                            eprintln!("vice-server: cannot send event '{name}': {e:?}");
                        }
                        return;
                    }
                };
                let now = Instant::now();
                for (pid, addr) in recipients {
                    let _ = socket.send_to(&out[..n], addr).await;
                    self.pending_events.insert(
                        (pid, id),
                        PendingEvent { addr, name: name.clone(), payload: payload.clone(), first_sent: now, last_sent: now },
                    );
                }
            }
            Outbound::State { bag, owner, key, value, delete, to } => {
                let recipients: Vec<SocketAddr> = match to {
                    StateTarget::All => self.players.values().map(|p| p.addr).collect(),
                    StateTarget::Player(id) => self.players.values().filter(|p| p.id == id).map(|p| p.addr).collect(),
                };
                if recipients.is_empty() {
                    return;
                }
                let n = match proto::encode_state(out, bag, owner, delete, &key, &value) {
                    Ok(n) => n,
                    Err(e) => {
                        if !self.cfg.quiet {
                            eprintln!("vice-server: cannot send state '{key}': {e:?}");
                        }
                        return;
                    }
                };
                for addr in recipients {
                    let _ = socket.send_to(&out[..n], addr).await;
                }
            }
            Outbound::StateSyncBegin { to } => {
                let recipients: Vec<SocketAddr> = match to {
                    StateTarget::All => self.players.values().map(|p| p.addr).collect(),
                    StateTarget::Player(id) => self.players.values().filter(|p| p.id == id).map(|p| p.addr).collect(),
                };
                let id = self.next_sync_id;
                self.next_sync_id = self.next_sync_id.wrapping_add(1).max(1);
                let Ok(n) = proto::encode_state_sync(out, false, id) else { return };
                for addr in recipients {
                    let _ = socket.send_to(&out[..n], addr).await;
                    self.active_sync.insert(addr, id);
                }
            }
            Outbound::StateSyncEnd { to } => {
                let recipients: Vec<SocketAddr> = match to {
                    StateTarget::All => self.players.values().map(|p| p.addr).collect(),
                    StateTarget::Player(id) => self.players.values().filter(|p| p.id == id).map(|p| p.addr).collect(),
                };
                for addr in recipients {
                    let Some(id) = self.active_sync.remove(&addr) else { continue };
                    if let Ok(n) = proto::encode_state_sync(out, true, id) {
                        let _ = socket.send_to(&out[..n], addr).await;
                    }
                }
            }
            Outbound::DropPlayer { id, reason } => {
                let target = self.players.values().find(|p| p.id == id).map(|p| p.addr);
                let Some(addr) = target else { return };
                let mut buf = [0u8; 16];
                if let Ok(n) = proto::encode_bye(&mut buf, 1) {
                    let _ = socket.send_to(&buf[..n], addr).await;
                }
                if let Some(p) = self.players.remove(&addr) {
                    self.log_leave(&p, "dropped");
                }
                self.on_player_left(id, &reason);
            }
        }
    }
}
