//! Std-only client core for 6M.
//!
//! Owns the UDP socket, the HELLO/WELCOME handshake, PING/PONG clock sync,
//! the per-player snapshot history and the interpolation of remote players.
//! It has no game dependencies, so the same code runs inside the GTA VI
//! plugin, in headless bots and in tests.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::Instant;

use vice_proto as proto;
pub use proto::{
    ClockSync, Pose, RefuseCode, Vec3, DEFAULT_DELAY_MS, EXTRAPOLATE_MAX_MS, PROTOCOL_VERSION,
    TELEPORT_DIST_M, TICK_MS,
};

const HELLO_RETRY_MS: u32 = 500;
const PING_INTERVAL_MS: u32 = 1000;
const SNAPSHOT_TIMEOUT_MS: u32 = 2500;
const LINK_TIMEOUT_MS: u32 = 5000;
/// Two seconds of history per remote player is plenty for a 120 ms render delay.
const HISTORY_KEEP_MS: u32 = 2000;
/// Script events are retransmitted until the peer acks them, then given up.
const EVENT_RETRY_MS: u32 = 250;
const EVENT_TIMEOUT_MS: u32 = 5000;
const SEEN_EVENTS_KEEP: usize = 128;
/// Local state writes are retransmitted until the server acks them.
const STATE_RETRY_MS: u32 = 200;
const STATE_TIMEOUT_MS: u32 = 5000;
/// How often the client asks the server for a full statebag resync.
const STATE_REQUEST_INTERVAL_MS: u32 = 10_000;
/// A resync that never gets its END frame is abandoned after this long.
const STATE_SYNC_TIMEOUT_MS: u32 = 5000;

/// A script event delivered from the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetEvent {
    pub name: String,
    pub payload: Vec<u8>,
}

struct PendingEvent {
    id: u32,
    name: String,
    payload: Vec<u8>,
    first_sent_ms: Option<u32>,
    last_sent_ms: u32,
}

struct PendingState {
    key: String,
    value: Vec<u8>,
    delete: bool,
    first_sent_ms: Option<u32>,
    last_sent_ms: u32,
}

/// Statebag snapshot being streamed by the server in response to `StateRequest`.
struct StateSync {
    id: u32,
    started_ms: u32,
    global: BTreeMap<String, Vec<u8>>,
    player: BTreeMap<u16, BTreeMap<String, Vec<u8>>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientStatus {
    Connecting,
    Connected { player_id: u16 },
    Refused { code: RefuseCode, reason: String },
    Disconnected,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RemotePlayer {
    pub id: u16,
    pub pose: Pose,
}

#[derive(Clone, Debug, Default)]
pub struct NetStats {
    pub snapshots_received: u64,
    pub snapshot_entries: u64,
    pub moves_sent: u64,
    pub pings_sent: u64,
    pub pongs_received: u64,
    pub bytes_tx: u64,
    pub bytes_rx: u64,
    pub hello_attempts: u32,
    pub events_sent: u64,
    pub events_received: u64,
    pub event_retransmits: u64,
}

#[derive(Default)]
struct Track {
    /// Samples sorted by server time (ms), newest at the back.
    samples: VecDeque<(u32, Pose)>,
}

impl Track {
    fn push(&mut self, time_ms: u32, pose: Pose) {
        if let Some(back) = self.samples.back_mut() {
            let dt = time_ms.wrapping_sub(back.0) as i32;
            if dt < 0 {
                return; // late or duplicated snapshot
            }
            if dt == 0 {
                back.1 = pose;
                return;
            }
            if back.1.pos.dist(pose.pos) > TELEPORT_DIST_M {
                self.samples.clear();
            }
        }
        self.samples.push_back((time_ms, pose));
        while self.samples.len() > 2 {
            let oldest = self.samples[0].0;
            if time_ms.wrapping_sub(oldest) > HISTORY_KEEP_MS {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    fn newest_time(&self) -> Option<u32> {
        self.samples.back().map(|s| s.0)
    }

    fn sample_at(&self, render_ms: u32) -> Option<Pose> {
        let (first_t, first_p) = *self.samples.front()?;
        let (last_t, last_p) = *self.samples.back()?;
        if (render_ms.wrapping_sub(last_t) as i32) >= 0 {
            let ahead = render_ms.wrapping_sub(last_t);
            if ahead <= EXTRAPOLATE_MAX_MS {
                return Some(proto::extrapolate_pose(&last_p, ahead));
            }
            return Some(last_p);
        }
        if (render_ms.wrapping_sub(first_t) as i32) <= 0 {
            return Some(first_p);
        }
        let mut prev = (first_t, first_p);
        for &(t, p) in self.samples.iter().skip(1) {
            if (render_ms.wrapping_sub(t) as i32) <= 0 {
                let span = t.wrapping_sub(prev.0) as f32;
                let alpha = if span > 0.0 {
                    (render_ms.wrapping_sub(prev.0) as f32 / span).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                return Some(proto::lerp_pose(&prev.1, &p, alpha));
            }
            prev = (t, p);
        }
        Some(last_p)
    }
}

enum State {
    Connecting { nonce: u32, last_hello_ms: Option<u32> },
    Connected { player_id: u16 },
    Refused { code: RefuseCode, reason: String },
    Disconnected,
}

pub struct NetClient {
    socket: UdpSocket,
    server: SocketAddr,
    name: String,
    clock: ClockSync,
    state: State,
    tracks: BTreeMap<u16, Track>,
    local_pose: Option<Pose>,
    move_seq: u32,
    last_move_ms: Option<u32>,
    ping_seq: u32,
    last_ping_ms: Option<u32>,
    last_rx: Instant,
    started: Instant,
    delay_ms: u16,
    connected_at_ms: u32,
    next_event_id: u32,
    pending_events: Vec<PendingEvent>,
    pending_state: Vec<PendingState>,
    incoming_events: Vec<NetEvent>,
    seen_server_events: VecDeque<u32>,
    global_state: BTreeMap<String, Vec<u8>>,
    player_state: BTreeMap<u16, BTreeMap<String, Vec<u8>>>,
    state_rejections: Vec<String>,
    sync: Option<StateSync>,
    last_state_request_ms: Option<u32>,
    pub stats: NetStats,
}

impl NetClient {
    pub fn connect(server: SocketAddr, name: &str) -> io::Result<Self> {
        let bind: SocketAddr = if server.is_ipv4() { "0.0.0.0:0".parse().unwrap() } else { "[::]:0".parse().unwrap() };
        let socket = UdpSocket::bind(bind)?;
        socket.set_nonblocking(true)?;
        let nonce = (Instant::now().elapsed().as_nanos() as u32) ^ (std::process::id().wrapping_mul(0x9E37_79B9));
        let name: String = name.chars().filter(|c| !c.is_control()).take(proto::MAX_NAME_LEN).collect();
        Ok(Self {
            socket,
            server,
            name,
            clock: ClockSync::new(),
            state: State::Connecting { nonce, last_hello_ms: None },
            tracks: BTreeMap::new(),
            local_pose: None,
            move_seq: 0,
            last_move_ms: None,
            ping_seq: 0,
            last_ping_ms: None,
            last_rx: Instant::now(),
            started: Instant::now(),
            delay_ms: DEFAULT_DELAY_MS,
            connected_at_ms: 0,
            next_event_id: 1,
            pending_events: Vec::new(),
            pending_state: Vec::new(),
            incoming_events: Vec::new(),
            seen_server_events: VecDeque::new(),
            global_state: BTreeMap::new(),
            player_state: BTreeMap::new(),
            state_rejections: Vec::new(),
            sync: None,
            last_state_request_ms: None,
            stats: NetStats::default(),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    pub fn server_addr(&self) -> SocketAddr {
        self.server
    }

    /// Milliseconds since this client was created (wraps after ~49 days).
    pub fn now_ms(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    pub fn status(&self) -> ClientStatus {
        match &self.state {
            State::Connecting { .. } => ClientStatus::Connecting,
            State::Connected { player_id, .. } => ClientStatus::Connected { player_id: *player_id },
            State::Refused { code, reason } => ClientStatus::Refused { code: *code, reason: reason.clone() },
            State::Disconnected => ClientStatus::Disconnected,
        }
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.state, State::Connected { .. })
    }

    pub fn player_id(&self) -> Option<u16> {
        match self.state {
            State::Connected { player_id, .. } => Some(player_id),
            _ => None,
        }
    }

    pub fn ping_ms(&self) -> Option<u32> {
        self.clock.rtt_ms()
    }

    pub fn clock_offset_ms(&self) -> Option<i64> {
        self.clock.offset_ms()
    }

    pub fn estimated_server_ms(&self) -> Option<u32> {
        self.clock.estimate_server_time(self.now_ms())
    }

    /// The server time the interpolated world is rendered at: estimated now minus the delay.
    pub fn render_time_ms(&self) -> Option<u32> {
        self.estimated_server_ms().map(|t| t.wrapping_sub(self.delay_ms as u32))
    }

    pub fn set_local_pose(&mut self, pose: Pose) {
        self.local_pose = Some(pose);
    }

    /// Queues a reliable script event for the server. It is sent on the next
    /// `tick()` and retransmitted until the server acknowledges it.
    pub fn send_event(&mut self, name: &str, payload: &[u8]) -> Result<(), String> {
        if !self.is_connected() {
            return Err("not connected".into());
        }
        if name.is_empty() || name.len() > proto::MAX_EVENT_NAME {
            return Err(format!("event name must be 1..{} bytes", proto::MAX_EVENT_NAME));
        }
        if payload.len() > proto::MAX_EVENT_PAYLOAD {
            return Err(format!("event payload is larger than {} bytes", proto::MAX_EVENT_PAYLOAD));
        }
        let id = self.next_event_id;
        self.next_event_id = self.next_event_id.wrapping_add(1).max(1);
        self.pending_events.push(PendingEvent {
            id,
            name: name.to_string(),
            payload: payload.to_vec(),
            first_sent_ms: None,
            last_sent_ms: 0,
        });
        Ok(())
    }

    /// Queues a change to this player's own statebag (the server replicates it
    /// to everyone). `None` deletes the key. It is sent on the next `tick()` and
    /// retransmitted until the server acks it with `StateAck`.
    pub fn send_state(&mut self, key: &str, value: Option<&[u8]>) -> Result<(), String> {
        if !self.is_connected() {
            return Err("not connected".into());
        }
        if key.is_empty() || key.len() > proto::MAX_STATE_KEY {
            return Err(format!("state key must be 1..{} bytes", proto::MAX_STATE_KEY));
        }
        if let Some(v) = value {
            if v.len() > proto::MAX_STATE_VALUE {
                return Err(format!("state value is larger than {} bytes", proto::MAX_STATE_VALUE));
            }
        }
        self.pending_state.retain(|s| s.key != key);
        self.pending_state.push(PendingState {
            key: key.to_string(),
            value: value.map(|v| v.to_vec()).unwrap_or_default(),
            delete: value.is_none(),
            first_sent_ms: None,
            last_sent_ms: 0,
        });
        Ok(())
    }

    /// Script events received from the server since the last call (each event once).
    pub fn take_events(&mut self) -> Vec<NetEvent> {
        core::mem::take(&mut self.incoming_events)
    }

    /// Statebag keys the server refused since the last call (protected keys).
    pub fn take_state_rejections(&mut self) -> Vec<String> {
        core::mem::take(&mut self.state_rejections)
    }

    /// Global statebag entries replicated by the server, keyed by name.
    pub fn global_state_map(&self) -> &BTreeMap<String, Vec<u8>> {
        &self.global_state
    }

    pub fn global_state(&self, key: &str) -> Option<&[u8]> {
        self.global_state.get(key).map(Vec::as_slice)
    }

    /// Player statebag entries per player id.
    pub fn player_state_map(&self) -> &BTreeMap<u16, BTreeMap<String, Vec<u8>>> {
        &self.player_state
    }

    pub fn player_state(&self, player_id: u16, key: &str) -> Option<&[u8]> {
        self.player_state.get(&player_id).and_then(|m| m.get(key)).map(Vec::as_slice)
    }

    fn reset_session_state(&mut self) {
        self.tracks.clear();
        self.pending_events.clear();
        self.pending_state.clear();
        self.seen_server_events.clear();
        self.global_state.clear();
        self.player_state.clear();
        self.state_rejections.clear();
        self.sync = None;
        self.last_state_request_ms = None;
    }

    fn flush_events(&mut self, now: u32) {
        let Self { socket, pending_events, stats, server, .. } = self;
        let server = *server;
        let mut buf = [0u8; proto::MAX_DATAGRAM];
        let mut timed_out = false;
        for ev in pending_events.iter_mut() {
            if let Some(t0) = ev.first_sent_ms {
                if now.wrapping_sub(t0) >= EVENT_TIMEOUT_MS {
                    timed_out = true;
                    continue;
                }
                if now.wrapping_sub(ev.last_sent_ms) < EVENT_RETRY_MS {
                    continue;
                }
            }
            if let Ok(n) = proto::encode_event(&mut buf, ev.id, &ev.name, &ev.payload) {
                if socket.send_to(&buf[..n], server).is_ok() {
                    stats.bytes_tx += n as u64;
                    if ev.first_sent_ms.is_none() {
                        ev.first_sent_ms = Some(now);
                        stats.events_sent += 1;
                    } else {
                        stats.event_retransmits += 1;
                    }
                }
            }
            ev.last_sent_ms = now;
        }
        if timed_out {
            pending_events.retain(|ev| ev.first_sent_ms.map_or(false, |t0| now.wrapping_sub(t0) < EVENT_TIMEOUT_MS));
        }
    }

    fn flush_state(&mut self, now: u32) {
        if self.pending_state.is_empty() {
            return;
        }
        let player_id = match &self.state {
            State::Connected { player_id } => *player_id,
            _ => return,
        };
        let Self { socket, pending_state, stats, server, .. } = self;
        let server = *server;
        let mut buf = [0u8; proto::MAX_DATAGRAM];
        for st in pending_state.iter_mut() {
            if let Some(t0) = st.first_sent_ms {
                if now.wrapping_sub(t0) >= STATE_TIMEOUT_MS {
                    continue;
                }
                if now.wrapping_sub(st.last_sent_ms) < STATE_RETRY_MS {
                    continue;
                }
            }
            if let Ok(n) = proto::encode_state(&mut buf, proto::bags::PLAYER, player_id, st.delete, &st.key, &st.value) {
                if socket.send_to(&buf[..n], server).is_ok() {
                    stats.bytes_tx += n as u64;
                }
            }
            if st.first_sent_ms.is_none() {
                st.first_sent_ms = Some(now);
            }
            st.last_sent_ms = now;
        }
        pending_state.retain(|st| st.first_sent_ms.map_or(true, |t0| now.wrapping_sub(t0) < STATE_TIMEOUT_MS));
    }

    fn maybe_request_state(&mut self, now: u32) {
        if !self.is_connected() {
            return;
        }
        if self.last_state_request_ms.map_or(true, |t| now.wrapping_sub(t) >= STATE_REQUEST_INTERVAL_MS) {
            self.last_state_request_ms = Some(now);
            let mut buf = [0u8; 16];
            if let Ok(n) = proto::encode_state_request(&mut buf) {
                self.send(&buf[..n]);
            }
        }
    }

    fn ack_event(&mut self, id: u32) {
        let mut buf = [0u8; 16];
        if let Ok(n) = proto::encode_event_ack(&mut buf, id) {
            if self.socket.send_to(&buf[..n], self.server).is_ok() {
                self.stats.bytes_tx += n as u64;
            }
        }
    }

    /// Runs the client for one step. Call it every frame (cheap, non-blocking).
    pub fn tick(&mut self) {
        let now = self.now_ms();
        self.drive(now);
        self.receive(now);
        if let Some(sync) = &self.sync {
            if now.wrapping_sub(sync.started_ms) >= STATE_SYNC_TIMEOUT_MS {
                self.sync = None;
            }
        }
        if self.is_connected()
            && now.wrapping_sub(self.connected_at_ms) > LINK_TIMEOUT_MS
            && self.last_rx.elapsed().as_millis() as u64 > LINK_TIMEOUT_MS as u64
        {
            self.state = State::Disconnected;
            self.reset_session_state();
        }
    }

    fn drive(&mut self, now: u32) {
        enum Act {
            None,
            Hello(u32),
            Move(Pose),
            Ping,
        }
        let act = match &mut self.state {
            State::Connecting { nonce, last_hello_ms } => {
                if last_hello_ms.map_or(true, |t| now.wrapping_sub(t) >= HELLO_RETRY_MS) {
                    *last_hello_ms = Some(now);
                    Act::Hello(*nonce)
                } else {
                    Act::None
                }
            }
            State::Connected { .. } => {
                let mut act = Act::None;
                if let Some(pose) = self.local_pose {
                    if self.last_move_ms.map_or(true, |t| now.wrapping_sub(t) >= TICK_MS) {
                        self.last_move_ms = Some(now);
                        act = Act::Move(pose);
                    }
                }
                if matches!(act, Act::None)
                    && self.last_ping_ms.map_or(true, |t| now.wrapping_sub(t) >= PING_INTERVAL_MS)
                {
                    self.last_ping_ms = Some(now);
                    act = Act::Ping;
                }
                act
            }
            State::Refused { .. } | State::Disconnected => Act::None,
        };
        let mut buf = [0u8; 64];
        let n = match act {
            Act::None => {
                if self.is_connected() {
                    self.flush_events(now);
                    self.flush_state(now);
                    self.maybe_request_state(now);
                }
                return;
            }
            Act::Hello(nonce) => match proto::encode_hello(&mut buf, PROTOCOL_VERSION, &self.name, nonce) {
                Ok(n) => {
                    self.stats.hello_attempts += 1;
                    n
                }
                Err(_) => return,
            },
            Act::Move(pose) => {
                self.move_seq = self.move_seq.wrapping_add(1);
                let sample_ms = self.clock.estimate_server_time(now).unwrap_or(now);
                match proto::encode_move(&mut buf, self.move_seq, sample_ms, &pose) {
                    Ok(n) => {
                        self.stats.moves_sent += 1;
                        n
                    }
                    Err(_) => return,
                }
            }
            Act::Ping => {
                self.ping_seq = self.ping_seq.wrapping_add(1);
                match proto::encode_ping(&mut buf, self.ping_seq, now) {
                    Ok(n) => {
                        self.stats.pings_sent += 1;
                        n
                    }
                    Err(_) => return,
                }
            }
        };
        self.send(&buf[..n]);
        if self.is_connected() {
            self.flush_events(now);
            self.flush_state(now);
            self.maybe_request_state(now);
        }
    }

    fn receive(&mut self, now: u32) {
        let mut pkt = [0u8; 2048];
        loop {
            let n = match self.socket.recv_from(&mut pkt) {
                Ok((n, from)) if from == self.server => n,
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            };
            self.stats.bytes_rx += n as u64;
            self.last_rx = Instant::now();
            let Ok(msg) = proto::decode(&pkt[..n]) else {
                continue;
            };
            self.on_message(msg, now);
        }
    }

    fn on_message(&mut self, msg: proto::Message<'_>, now: u32) {
        match msg {
            proto::Message::Welcome(w) => {
                if let State::Connecting { nonce, .. } = self.state {
                    if nonce == w.nonce {
                        self.state = State::Connected { player_id: w.player_id };
                        self.delay_ms = w.delay_ms;
                        self.connected_at_ms = now;
                    }
                }
            }
            proto::Message::Refuse { code, reason } => {
                if matches!(self.state, State::Connecting { .. }) {
                    self.state = State::Refused { code, reason: reason.to_string() };
                }
            }
            proto::Message::Pong { client_ms, server_ms, .. } => {
                if matches!(self.state, State::Connected { .. }) {
                    self.clock.sample(client_ms, now, server_ms);
                    self.stats.pongs_received += 1;
                }
            }
            proto::Message::Snapshot { server_ms, count, entries, .. } => {
                if !matches!(self.state, State::Connected { .. }) {
                    return;
                }
                self.stats.snapshots_received += 1;
                for entry in proto::SnapshotIter::new(entries, count) {
                    if Some(entry.player_id) == self.player_id() {
                        continue;
                    }
                    self.tracks.entry(entry.player_id).or_default().push(server_ms, entry.pose);
                    self.stats.snapshot_entries += 1;
                }
            }
            proto::Message::Bye { .. } => {
                if matches!(self.state, State::Connected { .. }) {
                    self.state = State::Disconnected;
                    self.reset_session_state();
                }
            }
            proto::Message::Event { id, name, payload } => {
                if !matches!(self.state, State::Connected { .. }) {
                    return;
                }
                let already = self.seen_server_events.contains(&id);
                if !already {
                    self.seen_server_events.push_back(id);
                    while self.seen_server_events.len() > SEEN_EVENTS_KEEP {
                        self.seen_server_events.pop_front();
                    }
                    self.stats.events_received += 1;
                    self.incoming_events.push(NetEvent { name: name.to_string(), payload: payload.to_vec() });
                }
                // Ack every delivery, including duplicates whose ack got lost.
                self.ack_event(id);
            }
            proto::Message::EventAck { id } => {
                self.pending_events.retain(|ev| ev.id != id);
            }
            proto::Message::StateAck { rejected, key, .. } => {
                if !matches!(self.state, State::Connected { .. }) {
                    return;
                }
                // Clears retransmits for the key; a newer write may already be queued under it.
                self.pending_state.retain(|st| st.key != key);
                if rejected {
                    self.state_rejections.push(key.to_string());
                }
            }
            proto::Message::StateSync { done, id } => {
                if !matches!(self.state, State::Connected { .. }) {
                    return;
                }
                if !done {
                    self.sync = Some(StateSync {
                        id,
                        started_ms: now,
                        global: BTreeMap::new(),
                        player: BTreeMap::new(),
                    });
                } else if let Some(sync) = self.sync.take() {
                    if sync.id == id {
                        self.global_state = sync.global;
                        self.player_state = sync.player;
                    } else {
                        self.sync = Some(sync);
                    }
                }
            }
            proto::Message::State { bag, target, delete, key, value } => {
                if matches!(self.state, State::Connected { .. } | State::Connecting { .. }) {
                    if let Some(sync) = self.sync.as_mut() {
                        match bag {
                            proto::bags::GLOBAL => apply_state_entry(&mut sync.global, key, delete, value),
                            proto::bags::PLAYER => {
                                let mut drop_player = false;
                                {
                                    let entry = sync.player.entry(target).or_default();
                                    if delete {
                                        entry.remove(key);
                                        drop_player = entry.is_empty();
                                    } else {
                                        entry.insert(key.to_string(), value.to_vec());
                                    }
                                }
                                if drop_player {
                                    sync.player.remove(&target);
                                }
                            }
                            _ => {}
                        }
                        return;
                    }
                    if bag == proto::bags::GLOBAL {
                        apply_state_entry(&mut self.global_state, key, delete, value);
                    } else if bag == proto::bags::PLAYER {
                        let mut drop_player = false;
                        {
                            let entry = self.player_state.entry(target).or_default();
                            if delete {
                                entry.remove(key);
                                drop_player = entry.is_empty();
                            } else {
                                entry.insert(key.to_string(), value.to_vec());
                            }
                        }
                        if drop_player {
                            self.player_state.remove(&target);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn send(&mut self, packet: &[u8]) {
        if self.socket.send_to(packet, self.server).is_ok() {
            self.stats.bytes_tx += packet.len() as u64;
        }
    }

    /// Poses of the other players, interpolated at `render_time_ms()`.
    /// Players that stopped being sent (out of range or gone) drop out after a timeout.
    pub fn remote_players(&mut self) -> Vec<RemotePlayer> {
        let Some(render_ms) = self.render_time_ms() else {
            return Vec::new();
        };
        if !self.is_connected() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(self.tracks.len());
        let mut stale = Vec::new();
        for (&id, track) in self.tracks.iter_mut() {
            let Some(newest) = track.newest_time() else {
                stale.push(id);
                continue;
            };
            let age = render_ms.wrapping_sub(newest) as i32;
            if age > SNAPSHOT_TIMEOUT_MS as i32 {
                stale.push(id);
                continue;
            }
            if let Some(pose) = track.sample_at(render_ms) {
                out.push(RemotePlayer { id, pose });
            }
        }
        for id in stale {
            self.tracks.remove(&id);
        }
        out
    }

    pub fn disconnect(&mut self) {
        if matches!(self.state, State::Connected { .. }) {
            let mut buf = [0u8; 16];
            if let Ok(n) = proto::encode_bye(&mut buf, 0) {
                self.send(&buf[..n]);
            }
        }
        self.state = State::Disconnected;
        self.reset_session_state();
    }
}

fn apply_state_entry(map: &mut BTreeMap<String, Vec<u8>>, key: &str, delete: bool, value: &[u8]) {
    if delete {
        map.remove(key);
    } else {
        map.insert(key.to_string(), value.to_vec());
    }
}

impl Drop for NetClient {
    fn drop(&mut self) {
        if self.socket.local_addr().is_ok() {
            self.disconnect();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Minimal handshake against a loopback socket posing as the server.
    fn setup() -> (UdpSocket, NetClient, SocketAddr) {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let mut net = NetClient::connect(sock.local_addr().unwrap(), "alice").unwrap();
        let mut buf = [0u8; 2048];
        let mut client_addr: Option<SocketAddr> = None;
        for _ in 0..10 {
            net.tick();
            if let Ok((n, from)) = sock.recv_from(&mut buf) {
                if let Ok(proto::Message::Hello { nonce, .. }) = proto::decode(&buf[..n]) {
                    let w = proto::Welcome {
                        player_id: 1,
                        nonce,
                        tick_hz: proto::DEFAULT_TICK_HZ,
                        snapshots_hz: proto::DEFAULT_TICK_HZ,
                        delay_ms: proto::DEFAULT_DELAY_MS,
                        cull_radius_m: proto::DEFAULT_CULL_RADIUS_M as u16,
                        server_ms: 0,
                    };
                    let n = proto::encode_welcome(&mut buf, &w).unwrap();
                    sock.send_to(&buf[..n], from).unwrap();
                    client_addr = Some(from);
                    break;
                }
            }
        }
        for _ in 0..200 {
            net.tick();
            if net.is_connected() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(net.is_connected(), "client completed the handshake");
        (sock, net, client_addr.unwrap())
    }

    /// Ticks the client until the server socket sees a matching packet or times out.
    fn tick_until(sock: &UdpSocket, net: &mut NetClient, mut pred: impl FnMut(&proto::Message<'_>) -> bool) -> bool {
        let mut buf = [0u8; 2048];
        for _ in 0..20 {
            net.tick();
            match sock.recv_from(&mut buf) {
                Ok((n, _)) => {
                    if let Ok(msg) = proto::decode(&buf[..n]) {
                        if pred(&msg) {
                            return true;
                        }
                    }
                }
                Err(_) => return false,
            }
        }
        false
    }

    fn send_state_pkt(sock: &UdpSocket, to: SocketAddr, bag: u8, owner: u16, key: &str, value: &[u8], delete: bool) {
        let mut buf = [0u8; 512];
        let n = proto::encode_state(&mut buf, bag, owner, delete, key, value).unwrap();
        sock.send_to(&buf[..n], to).unwrap();
    }

    fn send_state_sync_pkt(sock: &UdpSocket, to: SocketAddr, done: bool, id: u32) {
        let mut buf = [0u8; 32];
        let n = proto::encode_state_sync(&mut buf, done, id).unwrap();
        sock.send_to(&buf[..n], to).unwrap();
    }

    fn send_state_ack_pkt(sock: &UdpSocket, to: SocketAddr, rejected: bool, key: &str) {
        let mut buf = [0u8; 128];
        let n = proto::encode_state_ack(&mut buf, proto::bags::PLAYER, 1, rejected, key).unwrap();
        sock.send_to(&buf[..n], to).unwrap();
    }

    /// Lets queued loopback packets arrive, then processes everything pending.
    fn settle(net: &mut NetClient) {
        std::thread::sleep(Duration::from_millis(5));
        net.tick();
    }

    fn pump_until(net: &mut NetClient, mut pred: impl FnMut(&NetClient) -> bool) -> bool {
        for _ in 0..100 {
            net.tick();
            if pred(net) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        false
    }

    fn drain_socket(sock: &UdpSocket) {
        sock.set_nonblocking(true).unwrap();
        let mut buf = [0u8; 2048];
        while sock.recv_from(&mut buf).is_ok() {}
        sock.set_nonblocking(false).unwrap();
        sock.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
    }

    #[test]
    fn state_request_is_sent_after_connect() {
        let (sock, mut net, _) = setup();
        settle(&mut net);
        assert!(tick_until(&sock, &mut net, |m| matches!(m, proto::Message::StateRequest)), "client asks for a state snapshot after joining");
    }

    #[test]
    fn state_sync_buffers_until_matching_end_then_replaces_maps() {
        let (sock, mut net, client) = setup();
        send_state_pkt(&sock, client, proto::bags::GLOBAL, 0, "a", b"1", false);
        send_state_pkt(&sock, client, proto::bags::GLOBAL, 0, "b", b"2", false);
        send_state_pkt(&sock, client, proto::bags::PLAYER, 1, "x", b"9", false);
        send_state_pkt(&sock, client, proto::bags::PLAYER, 2, "y", b"7", false);
        settle(&mut net);
        assert_eq!(net.global_state("a"), Some(&b"1"[..]));
        assert_eq!(net.player_state(1, "x"), Some(&b"9"[..]));
        assert_eq!(net.player_state(2, "y"), Some(&b"7"[..]));

        // Sync frames are buffered: live maps stay untouched until the END frame.
        send_state_sync_pkt(&sock, client, false, 3);
        send_state_pkt(&sock, client, proto::bags::GLOBAL, 0, "b", b"3", false);
        send_state_pkt(&sock, client, proto::bags::PLAYER, 1, "x", b"", true);
        send_state_pkt(&sock, client, proto::bags::PLAYER, 3, "z", b"5", false);
        settle(&mut net);
        assert_eq!(net.global_state("a"), Some(&b"1"[..]), "still buffering");
        assert_eq!(net.player_state(1, "x"), Some(&b"9"[..]), "still buffering");

        // An END with another id is ignored; the matching END replaces both maps wholesale.
        send_state_sync_pkt(&sock, client, true, 4);
        settle(&mut net);
        assert_eq!(net.global_state("a"), Some(&b"1"[..]), "mismatched END must not apply");
        send_state_sync_pkt(&sock, client, true, 3);
        assert!(pump_until(&mut net, |n| n.global_state("b") == Some(&b"3"[..])), "matching END applies the buffered snapshot");
        assert_eq!(net.global_state_map().len(), 1);
        assert_eq!(net.global_state("a"), None, "stale key dropped by resync");
        assert_eq!(net.player_state_map().len(), 1);
        assert_eq!(net.player_state(1, "x"), None);
        assert_eq!(net.player_state(2, "y"), None);
        assert_eq!(net.player_state(3, "z"), Some(&b"5"[..]));
    }

    #[test]
    fn state_ack_stops_retransmits_and_surfaces_rejections() {
        let (sock, mut net, client) = setup();

        // Un-acked writes are retransmitted.
        net.send_state("role", Some(b"admin")).unwrap();
        assert!(tick_until(&sock, &mut net, |m| matches!(m, proto::Message::State { bag: proto::bags::PLAYER, key: "role", delete: false, .. })));
        std::thread::sleep(Duration::from_millis(250));
        assert!(tick_until(&sock, &mut net, |m| matches!(m, proto::Message::State { key: "role", .. })), "write is retransmitted without an ack");

        // An accepted ack clears the pending write, stops retransmits and reports no rejection.
        send_state_ack_pkt(&sock, client, false, "role");
        assert!(pump_until(&mut net, |n| n.pending_state.is_empty()), "ack clears the pending write");
        drain_socket(&sock);
        assert!(net.take_state_rejections().is_empty());
        std::thread::sleep(Duration::from_millis(250));
        assert!(!tick_until(&sock, &mut net, |m| matches!(m, proto::Message::State { .. })), "acked write must not be retransmitted");

        // A rejected ack stops retransmits too and surfaces the key (e.g. protected state).
        net.send_state("money", Some(b"999")).unwrap();
        assert!(tick_until(&sock, &mut net, |m| matches!(m, proto::Message::State { key: "money", .. })));
        send_state_ack_pkt(&sock, client, true, "money");
        assert!(pump_until(&mut net, |n| n.pending_state.is_empty()), "rejected ack clears the pending write");
        assert_eq!(net.take_state_rejections(), vec!["money".to_string()]);
        drain_socket(&sock);
        std::thread::sleep(Duration::from_millis(250));
        assert!(!tick_until(&sock, &mut net, |m| matches!(m, proto::Message::State { .. })), "rejected write must not be retransmitted");
    }
}
