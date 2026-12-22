//! 6M wire protocol, shared-clock estimation and pose interpolation math.
//!
//! Pure `core`: no allocations, no I/O. Used by the UDP server, the headless
//! test clients and the in-game plugin alike.
//!
//! Datagram layout (little-endian): `magic[2] = "VN"`, `type: u8`, body.

#![no_std]

#[cfg(test)]
extern crate std;

pub const MAGIC: [u8; 2] = *b"VN";
pub const PROTOCOL_VERSION: u16 = 1;

pub const DEFAULT_TICK_HZ: u8 = 20;
pub const TICK_MS: u32 = 1000 / DEFAULT_TICK_HZ as u32;
pub const DEFAULT_DELAY_MS: u16 = 120;
pub const DEFAULT_CULL_RADIUS_M: f32 = 150.0;

pub const MAX_NAME_LEN: usize = 24;
pub const MAX_REASON_LEN: usize = 96;
pub const MAX_EVENT_NAME: usize = 48;
/// Script event / statebag payloads are single-datagram; bigger values are rejected.
pub const MAX_EVENT_PAYLOAD: usize = 1000;
pub const MAX_STATE_KEY: usize = 48;
pub const MAX_STATE_VALUE: usize = 1000;
/// Upper bound for any datagram we send (fits a typical 1280-byte path MTU).
pub const MAX_DATAGRAM: usize = 1200;

/// Kinds of statebags (the `bag` byte of a STATE message).
pub mod bags {
    pub const GLOBAL: u8 = 0;
    pub const PLAYER: u8 = 1;
}

/// Teleport threshold: a bigger jump between two samples snaps instead of lerping.
pub const TELEPORT_DIST_M: f32 = 30.0;
/// How far past the newest sample the client extrapolates before holding still.
pub const EXTRAPOLATE_MAX_MS: u32 = 250;

/// Bits of `Pose::flags`.
pub mod flags {
    pub const SPRINT: u8 = 1 << 0;
    pub const JUMP: u8 = 1 << 1;
    pub const FALL: u8 = 1 << 2;
    pub const CROUCH: u8 = 1 << 3;
    pub const VEHICLE: u8 = 1 << 4;
    pub const SWIM: u8 = 1 << 5;
    pub const CLIMB: u8 = 1 << 6;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtoError {
    Truncated,
    BadMagic,
    UnknownMessage(u8),
    InvalidUtf8,
    TooLong,
    BadSnapshot,
}

// ---------------------------------------------------------------------------
// Math
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

impl Vec3 {
    pub const fn new(x: f32, y: f32, z: f32) -> Self {
        Self { x, y, z }
    }
    #[inline]
    pub fn sub(self, o: Vec3) -> Vec3 {
        Vec3::new(self.x - o.x, self.y - o.y, self.z - o.z)
    }
    #[inline]
    pub fn add(self, o: Vec3) -> Vec3 {
        Vec3::new(self.x + o.x, self.y + o.y, self.z + o.z)
    }
    #[inline]
    pub fn scale(self, s: f32) -> Vec3 {
        Vec3::new(self.x * s, self.y * s, self.z * s)
    }
    #[inline]
    pub fn len_sq(self) -> f32 {
        self.x * self.x + self.y * self.y + self.z * self.z
    }
    #[inline]
    pub fn len(self) -> f32 {
        fsqrt(self.len_sq())
    }
    #[inline]
    pub fn dist_sq(self, o: Vec3) -> f32 {
        self.sub(o).len_sq()
    }
    #[inline]
    pub fn dist(self, o: Vec3) -> f32 {
        fsqrt(self.dist_sq(o))
    }
    #[inline]
    pub fn lerp(self, o: Vec3, t: f32) -> Vec3 {
        Vec3::new(
            self.x + (o.x - self.x) * t,
            self.y + (o.y - self.y) * t,
            self.z + (o.z - self.z) * t,
        )
    }
}

/// Square root without `std` (core has no float `sqrt`).
#[inline]
pub fn fsqrt(x: f32) -> f32 {
    if !(x > 0.0) {
        return 0.0;
    }
    let mut y = f32::from_bits(0x1fbd_1df5u32.wrapping_add(x.to_bits() >> 1));
    for _ in 0..5 {
        y = 0.5 * (y + x / y);
    }
    y
}

/// Normalises an angle in degrees into `(-180, 180]`.
pub fn wrap_deg(deg: f32) -> f32 {
    let mut d = deg % 360.0;
    if d > 180.0 {
        d -= 360.0;
    } else if d <= -180.0 {
        d += 360.0;
    }
    d
}

/// Shortest-path linear interpolation between two angles in degrees.
pub fn lerp_angle_deg(a: f32, b: f32, t: f32) -> f32 {
    wrap_deg(a + wrap_deg(b - a) * t)
}

/// Game pose of one entity, 33 bytes on the wire.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Pose {
    pub pos: Vec3,
    pub vel: Vec3,
    /// Facing in degrees (GTA convention: 0 = north, clockwise).
    pub heading: f32,
    pub flags: u8,
}

impl Pose {
    pub const LEN: usize = 33;

    pub fn encode(&self, out: &mut [u8]) {
        put_f32(&mut out[0..4], self.pos.x);
        put_f32(&mut out[4..8], self.pos.y);
        put_f32(&mut out[8..12], self.pos.z);
        put_f32(&mut out[12..16], self.vel.x);
        put_f32(&mut out[16..20], self.vel.y);
        put_f32(&mut out[20..24], self.vel.z);
        put_f32(&mut out[24..28], self.heading);
        out[28..33].copy_from_slice(&[0, 0, 0, 0, 0]);
        out[32] = self.flags;
    }

    pub fn decode(buf: &[u8]) -> Result<Pose, ProtoError> {
        if buf.len() < Self::LEN {
            return Err(ProtoError::Truncated);
        }
        Ok(Pose {
            pos: Vec3::new(get_f32(&buf[0..4]), get_f32(&buf[4..8]), get_f32(&buf[8..12])),
            vel: Vec3::new(get_f32(&buf[12..16]), get_f32(&buf[16..20]), get_f32(&buf[20..24])),
            heading: get_f32(&buf[24..28]),
            flags: buf[32],
        })
    }
}

#[inline]
fn put_f32(dst: &mut [u8], v: f32) {
    dst.copy_from_slice(&v.to_le_bytes());
}
#[inline]
fn get_f32(src: &[u8]) -> f32 {
    f32::from_le_bytes([src[0], src[1], src[2], src[3]])
}

/// Interpolates two poses. `t` is normally in `[0, 1]`.
pub fn lerp_pose(a: &Pose, b: &Pose, t: f32) -> Pose {
    Pose {
        pos: a.pos.lerp(b.pos, t),
        vel: a.vel.lerp(b.vel, t),
        heading: lerp_angle_deg(a.heading, b.heading, t),
        flags: if t < 0.5 { a.flags } else { b.flags },
    }
}

/// Dead-reckons a pose forward by `dt_ms` milliseconds from its velocity.
pub fn extrapolate_pose(a: &Pose, dt_ms: u32) -> Pose {
    let s = dt_ms as f32 / 1000.0;
    Pose {
        pos: a.pos.add(a.vel.scale(s)),
        vel: a.vel,
        heading: a.heading,
        flags: a.flags,
    }
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MsgType {
    Hello = 1,
    Welcome = 2,
    Refuse = 3,
    Ping = 4,
    Pong = 5,
    Move = 6,
    Snapshot = 7,
    Bye = 8,
    /// Reliable script event: sender keeps retransmitting until an EVENT_ACK arrives.
    Event = 9,
    EventAck = 10,
    /// Replicated statebag entry (global or per-player).
    State = 11,
    /// Server's answer to a client `State` write (accepted or rejected).
    StateAck = 12,
    /// Marks the start/end of a full state snapshot replay (S→C).
    StateSync = 13,
    /// Client asks the server to replay the whole statebag state (C→S).
    StateRequest = 14,
}

impl MsgType {
    pub fn from_u8(v: u8) -> Result<MsgType, ProtoError> {
        match v {
            1 => Ok(MsgType::Hello),
            2 => Ok(MsgType::Welcome),
            3 => Ok(MsgType::Refuse),
            4 => Ok(MsgType::Ping),
            5 => Ok(MsgType::Pong),
            6 => Ok(MsgType::Move),
            7 => Ok(MsgType::Snapshot),
            8 => Ok(MsgType::Bye),
            9 => Ok(MsgType::Event),
            10 => Ok(MsgType::EventAck),
            11 => Ok(MsgType::State),
            12 => Ok(MsgType::StateAck),
            13 => Ok(MsgType::StateSync),
            14 => Ok(MsgType::StateRequest),
            other => Err(ProtoError::UnknownMessage(other)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RefuseCode {
    ServerFull = 1,
    VersionMismatch = 2,
    BadName = 3,
    Banned = 4,
}

impl RefuseCode {
    pub fn from_u8(v: u8) -> RefuseCode {
        match v {
            1 => RefuseCode::ServerFull,
            2 => RefuseCode::VersionMismatch,
            3 => RefuseCode::BadName,
            4 => RefuseCode::Banned,
            _ => RefuseCode::BadName,
        }
    }
}

pub const SNAPSHOT_HEADER_LEN: usize = 2 + 1 + 4 + 4 + 1;
pub const SNAPSHOT_ENTRY_LEN: usize = 2 + Pose::LEN;
pub const MAX_SNAPSHOT_ENTRIES: usize = (MAX_DATAGRAM - SNAPSHOT_HEADER_LEN) / SNAPSHOT_ENTRY_LEN;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Welcome {
    pub player_id: u16,
    pub nonce: u32,
    pub tick_hz: u8,
    pub snapshots_hz: u8,
    pub delay_ms: u16,
    pub cull_radius_m: u16,
    pub server_ms: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SnapshotEntry {
    pub player_id: u16,
    pub pose: Pose,
}

/// A decoded datagram. Borrowed slices point into the input buffer.
#[derive(Clone, Debug, PartialEq)]
pub enum Message<'a> {
    Hello { version: u16, name: &'a str, nonce: u32 },
    Welcome(Welcome),
    Refuse { code: RefuseCode, reason: &'a str },
    Ping { seq: u32, client_ms: u32 },
    Pong { seq: u32, client_ms: u32, server_ms: u32 },
    Move { seq: u32, sample_ms: u32, pose: Pose },
    Snapshot { server_ms: u32, seq: u32, count: u8, entries: &'a [u8] },
    Bye { code: u8 },
    Event { id: u32, name: &'a str, payload: &'a [u8] },
    EventAck { id: u32 },
    State { bag: u8, target: u16, delete: bool, key: &'a str, value: &'a [u8] },
    StateAck { bag: u8, owner: u16, rejected: bool, key: &'a str },
    StateSync { done: bool, id: u32 },
    StateRequest,
}

/// Bits of the `PHASE` byte in STATE_SYNC.
pub mod state_sync {
    pub const START: u8 = 0;
    pub const END: u8 = 1;
}

struct Reader<'a> {
    b: &'a [u8],
}
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], ProtoError> {
        if self.b.len() < n {
            return Err(ProtoError::Truncated);
        }
        let (head, tail) = self.b.split_at(n);
        self.b = tail;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8, ProtoError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, ProtoError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, ProtoError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn rest(&mut self) -> &'a [u8] {
        let b = self.b;
        self.b = &[];
        b
    }
    fn str(&mut self, max: usize) -> Result<&'a str, ProtoError> {
        let len = self.u8()? as usize;
        if len > max {
            return Err(ProtoError::TooLong);
        }
        let b = self.take(len)?;
        core::str::from_utf8(b).map_err(|_| ProtoError::InvalidUtf8)
    }
}

struct Writer<'a> {
    b: &'a mut [u8],
    i: usize,
}
impl<'a> Writer<'a> {
    fn new(b: &'a mut [u8], ty: MsgType) -> Result<Self, ProtoError> {
        let mut w = Writer { b, i: 0 };
        w.put(&MAGIC)?;
        w.put(&[ty as u8])?;
        Ok(w)
    }
    fn put(&mut self, d: &[u8]) -> Result<(), ProtoError> {
        if self.b.len() - self.i < d.len() {
            return Err(ProtoError::TooLong);
        }
        self.b[self.i..self.i + d.len()].copy_from_slice(d);
        self.i += d.len();
        Ok(())
    }
    fn u8(&mut self, v: u8) -> Result<(), ProtoError> {
        self.put(&[v])
    }
    fn u16(&mut self, v: u16) -> Result<(), ProtoError> {
        self.put(&v.to_le_bytes())
    }
    fn u32(&mut self, v: u32) -> Result<(), ProtoError> {
        self.put(&v.to_le_bytes())
    }
    fn str(&mut self, s: &str, max: usize) -> Result<(), ProtoError> {
        if s.len() > max || s.len() > u8::MAX as usize {
            return Err(ProtoError::TooLong);
        }
        self.u8(s.len() as u8)?;
        self.put(s.as_bytes())
    }
    fn finish(self) -> usize {
        self.i
    }
}

/// Decodes one datagram. Never panics on malformed input.
pub fn decode(buf: &[u8]) -> Result<Message<'_>, ProtoError> {
    if buf.len() < 3 {
        return Err(ProtoError::Truncated);
    }
    if buf[0..2] != MAGIC {
        return Err(ProtoError::BadMagic);
    }
    let ty = MsgType::from_u8(buf[2])?;
    let mut r = Reader { b: &buf[3..] };
    Ok(match ty {
        MsgType::Hello => {
            let version = r.u16()?;
            let nonce = r.u32()?;
            let name = r.str(MAX_NAME_LEN)?;
            Message::Hello { version, name, nonce }
        }
        MsgType::Welcome => Message::Welcome(Welcome {
            player_id: r.u16()?,
            nonce: r.u32()?,
            tick_hz: r.u8()?,
            snapshots_hz: r.u8()?,
            delay_ms: r.u16()?,
            cull_radius_m: r.u16()?,
            server_ms: r.u32()?,
        }),
        MsgType::Refuse => {
            let code = RefuseCode::from_u8(r.u8()?);
            let reason = r.str(MAX_REASON_LEN)?;
            Message::Refuse { code, reason }
        }
        MsgType::Ping => Message::Ping { seq: r.u32()?, client_ms: r.u32()? },
        MsgType::Pong => Message::Pong { seq: r.u32()?, client_ms: r.u32()?, server_ms: r.u32()? },
        MsgType::Move => Message::Move {
            seq: r.u32()?,
            sample_ms: r.u32()?,
            pose: Pose::decode(r.take(Pose::LEN)?)?,
        },
        MsgType::Snapshot => {
            let server_ms = r.u32()?;
            let seq = r.u32()?;
            let count = r.u8()?;
            let entries = r.b;
            if count as usize > MAX_SNAPSHOT_ENTRIES || entries.len() != count as usize * SNAPSHOT_ENTRY_LEN {
                return Err(ProtoError::BadSnapshot);
            }
            Message::Snapshot { server_ms, seq, count, entries }
        }
        MsgType::Bye => Message::Bye { code: r.u8()? },
        MsgType::Event => {
            let id = r.u32()?;
            let name = r.str(MAX_EVENT_NAME)?;
            let payload = r.rest();
            if payload.len() > MAX_EVENT_PAYLOAD {
                return Err(ProtoError::TooLong);
            }
            Message::Event { id, name, payload }
        }
        MsgType::EventAck => Message::EventAck { id: r.u32()? },
        MsgType::State => {
            let bag = r.u8()?;
            let target = r.u16()?;
            let flags = r.u8()?;
            let key = r.str(MAX_STATE_KEY)?;
            let value = r.rest();
            if value.len() > MAX_STATE_VALUE {
                return Err(ProtoError::TooLong);
            }
            Message::State { bag, target, delete: flags & 1 != 0, key, value }
        }
        MsgType::StateAck => {
            let bag = r.u8()?;
            let owner = r.u16()?;
            let flags = r.u8()?;
            let key = r.str(MAX_STATE_KEY)?;
            Message::StateAck { bag, owner, rejected: flags & 1 != 0, key }
        }
        MsgType::StateSync => {
            let phase = r.u8()?;
            let id = r.u32()?;
            Message::StateSync { done: phase == state_sync::END, id }
        }
        MsgType::StateRequest => Message::StateRequest,
    })
}

pub fn encode_hello(buf: &mut [u8], version: u16, name: &str, nonce: u32) -> Result<usize, ProtoError> {
    let mut w = Writer::new(buf, MsgType::Hello)?;
    w.u16(version)?;
    w.u32(nonce)?;
    w.str(name, MAX_NAME_LEN)?;
    Ok(w.finish())
}

pub fn encode_welcome(buf: &mut [u8], wl: &Welcome) -> Result<usize, ProtoError> {
    let mut w = Writer::new(buf, MsgType::Welcome)?;
    w.u16(wl.player_id)?;
    w.u32(wl.nonce)?;
    w.u8(wl.tick_hz)?;
    w.u8(wl.snapshots_hz)?;
    w.u16(wl.delay_ms)?;
    w.u16(wl.cull_radius_m)?;
    w.u32(wl.server_ms)?;
    Ok(w.finish())
}

pub fn encode_refuse(buf: &mut [u8], code: RefuseCode, reason: &str) -> Result<usize, ProtoError> {
    let mut w = Writer::new(buf, MsgType::Refuse)?;
    w.u8(code as u8)?;
    // keep the CLI-safe length even if the reason has multi-byte UTF-8
    let mut end = reason.len().min(MAX_REASON_LEN);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    w.str(&reason[..end], MAX_REASON_LEN)?;
    Ok(w.finish())
}

pub fn encode_ping(buf: &mut [u8], seq: u32, client_ms: u32) -> Result<usize, ProtoError> {
    let mut w = Writer::new(buf, MsgType::Ping)?;
    w.u32(seq)?;
    w.u32(client_ms)?;
    Ok(w.finish())
}

pub fn encode_pong(buf: &mut [u8], seq: u32, client_ms: u32, server_ms: u32) -> Result<usize, ProtoError> {
    let mut w = Writer::new(buf, MsgType::Pong)?;
    w.u32(seq)?;
    w.u32(client_ms)?;
    w.u32(server_ms)?;
    Ok(w.finish())
}

pub fn encode_move(buf: &mut [u8], seq: u32, sample_ms: u32, pose: &Pose) -> Result<usize, ProtoError> {
    let mut w = Writer::new(buf, MsgType::Move)?;
    w.u32(seq)?;
    w.u32(sample_ms)?;
    let mut p = [0u8; Pose::LEN];
    pose.encode(&mut p);
    w.put(&p)?;
    Ok(w.finish())
}

pub fn encode_snapshot(
    buf: &mut [u8],
    server_ms: u32,
    seq: u32,
    entries: &[SnapshotEntry],
) -> Result<usize, ProtoError> {
    if entries.len() > MAX_SNAPSHOT_ENTRIES {
        return Err(ProtoError::TooLong);
    }
    let mut w = Writer::new(buf, MsgType::Snapshot)?;
    w.u32(server_ms)?;
    w.u32(seq)?;
    w.u8(entries.len() as u8)?;
    let mut p = [0u8; Pose::LEN];
    for e in entries {
        w.u16(e.player_id)?;
        e.pose.encode(&mut p);
        w.put(&p)?;
    }
    Ok(w.finish())
}

pub fn encode_bye(buf: &mut [u8], code: u8) -> Result<usize, ProtoError> {
    let mut w = Writer::new(buf, MsgType::Bye)?;
    w.u8(code)?;
    Ok(w.finish())
}

pub fn encode_event(buf: &mut [u8], id: u32, name: &str, payload: &[u8]) -> Result<usize, ProtoError> {
    if payload.len() > MAX_EVENT_PAYLOAD {
        return Err(ProtoError::TooLong);
    }
    let mut w = Writer::new(buf, MsgType::Event)?;
    w.u32(id)?;
    w.str(name, MAX_EVENT_NAME)?;
    w.put(payload)?;
    Ok(w.finish())
}

pub fn encode_event_ack(buf: &mut [u8], id: u32) -> Result<usize, ProtoError> {
    let mut w = Writer::new(buf, MsgType::EventAck)?;
    w.u32(id)?;
    Ok(w.finish())
}

pub fn encode_state(
    buf: &mut [u8],
    bag: u8,
    target: u16,
    delete: bool,
    key: &str,
    value: &[u8],
) -> Result<usize, ProtoError> {
    if value.len() > MAX_STATE_VALUE {
        return Err(ProtoError::TooLong);
    }
    let mut w = Writer::new(buf, MsgType::State)?;
    w.u8(bag)?;
    w.u16(target)?;
    w.u8(if delete { 1 } else { 0 })?;
    w.str(key, MAX_STATE_KEY)?;
    w.put(value)?;
    Ok(w.finish())
}

pub fn encode_state_ack(
    buf: &mut [u8],
    bag: u8,
    owner: u16,
    rejected: bool,
    key: &str,
) -> Result<usize, ProtoError> {
    let mut w = Writer::new(buf, MsgType::StateAck)?;
    w.u8(bag)?;
    w.u16(owner)?;
    w.u8(if rejected { 1 } else { 0 })?;
    w.str(key, MAX_STATE_KEY)?;
    Ok(w.finish())
}

pub fn encode_state_sync(buf: &mut [u8], done: bool, id: u32) -> Result<usize, ProtoError> {
    let mut w = Writer::new(buf, MsgType::StateSync)?;
    w.u8(if done { state_sync::END } else { state_sync::START })?;
    w.u32(id)?;
    Ok(w.finish())
}

pub fn encode_state_request(buf: &mut [u8]) -> Result<usize, ProtoError> {
    let w = Writer::new(buf, MsgType::StateRequest)?;
    Ok(w.finish())
}

/// Iterates the entries of a decoded `Message::Snapshot`.
pub struct SnapshotIter<'a> {
    data: &'a [u8],
    left: usize,
}

impl<'a> SnapshotIter<'a> {
    /// `entries` and `count` come straight from `Message::Snapshot` (already validated by `decode`).
    pub fn new(entries: &'a [u8], count: u8) -> Self {
        let n = (count as usize).min(entries.len() / SNAPSHOT_ENTRY_LEN);
        Self { data: &entries[..n * SNAPSHOT_ENTRY_LEN], left: n }
    }
}

impl<'a> Iterator for SnapshotIter<'a> {
    type Item = SnapshotEntry;
    fn next(&mut self) -> Option<SnapshotEntry> {
        if self.left == 0 {
            return None;
        }
        let id = u16::from_le_bytes([self.data[0], self.data[1]]);
        let pose = Pose::decode(&self.data[2..2 + Pose::LEN]).ok()?;
        self.data = &self.data[SNAPSHOT_ENTRY_LEN..];
        self.left -= 1;
        Some(SnapshotEntry { player_id: id, pose })
    }
}

// ---------------------------------------------------------------------------
// Shared clock estimation
// ---------------------------------------------------------------------------

pub const CLOCK_WINDOW: usize = 8;

/// Estimates `server_time - client_time` (ms) from PING/PONG round trips,
/// keeping the samples with the lowest RTT (least queueing noise).
#[derive(Clone, Debug)]
pub struct ClockSync {
    samples: [(u32, i64); CLOCK_WINDOW],
    len: usize,
    next: usize,
}

impl Default for ClockSync {
    fn default() -> Self {
        Self::new()
    }
}

fn wrap_i64(d: i64) -> i64 {
    (d as u32 as i32) as i64
}

impl ClockSync {
    pub const fn new() -> Self {
        Self { samples: [(0, 0); CLOCK_WINDOW], len: 0, next: 0 }
    }

    /// Feeds one round trip: the client sent at `client_sent_ms`, got the reply at
    /// `client_recv_ms`, and the server stamped `server_ms` when it answered.
    pub fn sample(&mut self, client_sent_ms: u32, client_recv_ms: u32, server_ms: u32) {
        let rtt = client_recv_ms.wrapping_sub(client_sent_ms);
        let offset = server_ms as i64 + (rtt as i64) / 2 - client_recv_ms as i64;
        self.samples[self.next] = (rtt, offset);
        self.next = (self.next + 1) % CLOCK_WINDOW;
        if self.len < CLOCK_WINDOW {
            self.len += 1;
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn rtt_ms(&self) -> Option<u32> {
        if self.len == 0 {
            return None;
        }
        self.samples[..self.len].iter().map(|s| s.0).min()
    }

    pub fn offset_ms(&self) -> Option<i64> {
        if self.len == 0 {
            return None;
        }
        let best = *self.samples[..self.len].iter().min_by_key(|s| s.0).unwrap();
        let (min_rtt, base) = best;
        let mut sum = 0i64;
        let mut n = 0i64;
        for &(rtt, off) in &self.samples[..self.len] {
            if rtt <= min_rtt.saturating_add(2) {
                sum += base + wrap_i64(off - base);
                n += 1;
            }
        }
        Some(sum / n.max(1))
    }

    pub fn estimate_server_time(&self, client_now_ms: u32) -> Option<u32> {
        self.offset_ms().map(|o| (client_now_ms as i64 + o) as u32)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn sample_pose(x: f32) -> Pose {
        Pose { pos: Vec3::new(x, 2.0, 3.0), vel: Vec3::new(1.0, 0.0, 0.0), heading: 90.0, flags: flags::SPRINT }
    }

    #[test]
    fn pose_is_33_bytes_roundtrip() {
        let p = sample_pose(123.5);
        let mut b = [0u8; Pose::LEN];
        p.encode(&mut b);
        assert_eq!(Pose::decode(&b).unwrap(), p);
        assert!(Pose::decode(&b[..Pose::LEN - 1]).is_err());
    }

    #[test]
    fn hello_roundtrip_and_errors() {
        let mut buf = [0u8; 64];
        let n = encode_hello(&mut buf, PROTOCOL_VERSION, "ali", 0xDEAD_BEEF).unwrap();
        match decode(&buf[..n]).unwrap() {
            Message::Hello { version, name, nonce } => {
                assert_eq!(version, 1);
                assert_eq!(name, "ali");
                assert_eq!(nonce, 0xDEAD_BEEF);
            }
            other => panic!("wrong message: {other:?}"),
        }
        buf[0] = b'X';
        assert_eq!(decode(&buf[..n]), Err(ProtoError::BadMagic));
        let tiny = [0u8; 2];
        assert_eq!(decode(&tiny), Err(ProtoError::Truncated));
        let bogus = *b"VN\x7f";
        assert_eq!(decode(&bogus), Err(ProtoError::UnknownMessage(0x7f)));
        let long = "x".repeat(MAX_NAME_LEN + 1);
        assert_eq!(encode_hello(&mut buf, 1, &long, 0), Err(ProtoError::TooLong));
    }

    #[test]
    fn all_messages_roundtrip() {
        let mut buf = [0u8; MAX_DATAGRAM];

        let wl = Welcome { player_id: 7, nonce: 42, tick_hz: 20, snapshots_hz: 20, delay_ms: 120, cull_radius_m: 150, server_ms: 999 };
        let n = encode_welcome(&mut buf, &wl).unwrap();
        assert_eq!(decode(&buf[..n]).unwrap(), Message::Welcome(wl));

        let n = encode_refuse(&mut buf, RefuseCode::ServerFull, "server is full").unwrap();
        assert_eq!(decode(&buf[..n]).unwrap(), Message::Refuse { code: RefuseCode::ServerFull, reason: "server is full" });

        let n = encode_ping(&mut buf, 5, 1000).unwrap();
        assert_eq!(decode(&buf[..n]).unwrap(), Message::Ping { seq: 5, client_ms: 1000 });

        let n = encode_pong(&mut buf, 5, 1000, 5040).unwrap();
        assert_eq!(decode(&buf[..n]).unwrap(), Message::Pong { seq: 5, client_ms: 1000, server_ms: 5040 });

        let pose = sample_pose(10.0);
        let n = encode_move(&mut buf, 9, 5000, &pose).unwrap();
        assert_eq!(decode(&buf[..n]).unwrap(), Message::Move { seq: 9, sample_ms: 5000, pose });

        let entries: Vec<SnapshotEntry> = (1..=4).map(|i| SnapshotEntry { player_id: i, pose: sample_pose(i as f32) }).collect();
        let n = encode_snapshot(&mut buf, 6000, 77, &entries).unwrap();
        match decode(&buf[..n]).unwrap() {
            Message::Snapshot { server_ms, seq, count, entries: raw } => {
                assert_eq!((server_ms, seq, count), (6000, 77, 4));
                let got: Vec<_> = SnapshotIter::new(raw, count).collect();
                assert_eq!(got, entries);
            }
            other => panic!("wrong message: {other:?}"),
        }

        let n = encode_bye(&mut buf, 0).unwrap();
        assert_eq!(decode(&buf[..n]).unwrap(), Message::Bye { code: 0 });

        let n = encode_event(&mut buf, 5, "chat:message", b"hello").unwrap();
        assert_eq!(decode(&buf[..n]).unwrap(), Message::Event { id: 5, name: "chat:message", payload: b"hello" });

        let n = encode_event_ack(&mut buf, 5).unwrap();
        assert_eq!(decode(&buf[..n]).unwrap(), Message::EventAck { id: 5 });

        let n = encode_state(&mut buf, bags::GLOBAL, 0, false, "weather", b"clear").unwrap();
        assert_eq!(
            decode(&buf[..n]).unwrap(),
            Message::State { bag: bags::GLOBAL, target: 0, delete: false, key: "weather", value: b"clear" }
        );
        let n = encode_state(&mut buf, bags::PLAYER, 3, true, "job", b"").unwrap();
        assert_eq!(
            decode(&buf[..n]).unwrap(),
            Message::State { bag: bags::PLAYER, target: 3, delete: true, key: "job", value: b"" }
        );
        let n = encode_state_ack(&mut buf, bags::PLAYER, 3, false, "job").unwrap();
        assert_eq!(decode(&buf[..n]).unwrap(), Message::StateAck { bag: bags::PLAYER, owner: 3, rejected: false, key: "job" });
        let n = encode_state_ack(&mut buf, bags::PLAYER, 3, true, "role").unwrap();
        assert_eq!(decode(&buf[..n]).unwrap(), Message::StateAck { bag: bags::PLAYER, owner: 3, rejected: true, key: "role" });
        let n = encode_state_sync(&mut buf, false, 77).unwrap();
        assert_eq!(decode(&buf[..n]).unwrap(), Message::StateSync { done: false, id: 77 });
        let n = encode_state_sync(&mut buf, true, 77).unwrap();
        assert_eq!(decode(&buf[..n]).unwrap(), Message::StateSync { done: true, id: 77 });
        let n = encode_state_request(&mut buf).unwrap();
        assert_eq!(decode(&buf[..n]).unwrap(), Message::StateRequest);
    }

    #[test]
    fn event_and_state_limits_fit_mtu() {
        let mut buf = [0u8; MAX_DATAGRAM];
        let payload = [7u8; MAX_EVENT_PAYLOAD];
        let long_name = "e".repeat(MAX_EVENT_NAME);
        let long_key = "k".repeat(MAX_STATE_KEY);
        let n = encode_event(&mut buf, u32::MAX, &long_name, &payload).unwrap();
        assert!(n <= MAX_DATAGRAM);
        assert_eq!(decode(&buf[..n]).unwrap(), Message::Event { id: u32::MAX, name: &long_name, payload: &payload });

        let n = encode_state(&mut buf, bags::PLAYER, u16::MAX, false, &long_key, &payload).unwrap();
        assert!(n <= MAX_DATAGRAM);
        assert!(matches!(decode(&buf[..n]).unwrap(), Message::State { delete: false, .. }));

        assert_eq!(encode_event(&mut buf, 1, &"e".repeat(MAX_EVENT_NAME + 1), b""), Err(ProtoError::TooLong));
        assert_eq!(encode_event(&mut buf, 1, "n", &[0u8; MAX_EVENT_PAYLOAD + 1]), Err(ProtoError::TooLong));
        assert_eq!(encode_state(&mut buf, 0, 0, false, "k", &[0u8; MAX_STATE_VALUE + 1]), Err(ProtoError::TooLong));
        // a datagram with a missing name is rejected, and a payload over the limit is never produced
        let n = encode_event(&mut buf, 1, "n", &[0u8; MAX_EVENT_PAYLOAD]).unwrap();
        assert!(decode(&buf[..n]).is_ok());
        assert!(decode(&buf[..3]).is_err());
        // claim a payload longer than MAX_EVENT_PAYLOAD by appending extra bytes
        let mut too_big = [0u8; MAX_DATAGRAM];
        too_big[..n].copy_from_slice(&buf[..n]);
        too_big[n] = 1;
        assert_eq!(decode(&too_big[..n + 1]), Err(ProtoError::TooLong));
    }

    #[test]
    fn snapshot_rejects_truncated_or_bogus_count() {
        let entries = [SnapshotEntry { player_id: 1, pose: sample_pose(0.0) }];
        let mut buf = [0u8; 256];
        let n = encode_snapshot(&mut buf, 1, 1, &entries).unwrap();
        assert!(decode(&buf[..n - 1]).is_err());
        // claim two entries but only one is present
        buf[SNAPSHOT_HEADER_LEN - 1] = 2;
        assert_eq!(decode(&buf[..n]), Err(ProtoError::BadSnapshot));
        // more than the MTU allows
        let too_many = [entries[0]; MAX_SNAPSHOT_ENTRIES + 1];
        assert_eq!(encode_snapshot(&mut buf, 1, 1, &too_many), Err(ProtoError::TooLong));
    }

    #[test]
    fn snapshot_fits_mtu_at_max_entries() {
        let mut buf = [0u8; MAX_DATAGRAM];
        let entries = [SnapshotEntry { player_id: 1, pose: sample_pose(0.0) }; MAX_SNAPSHOT_ENTRIES];
        let n = encode_snapshot(&mut buf, 1, 1, &entries).unwrap();
        assert!(n <= MAX_DATAGRAM);
        let mut small = [0u8; MAX_DATAGRAM - 1];
        let entries = [SnapshotEntry { player_id: 1, pose: sample_pose(0.0) }; MAX_SNAPSHOT_ENTRIES];
        assert!(encode_snapshot(&mut small, 1, 1, &entries).is_ok());
    }

    #[test]
    fn angles_wrap_and_lerp_shortest_path() {
        assert_eq!(wrap_deg(190.0), -170.0);
        assert_eq!(wrap_deg(-190.0), 170.0);
        assert_eq!(wrap_deg(360.0), 0.0);
        assert!((lerp_angle_deg(350.0, 10.0, 0.5) - 0.0).abs() < 1e-4);
        assert!((lerp_angle_deg(10.0, 350.0, 0.5) - 0.0).abs() < 1e-4);
        assert!((lerp_angle_deg(0.0, 90.0, 0.25) - 22.5).abs() < 1e-4);
    }

    #[test]
    fn pose_lerp_and_extrapolate() {
        let a = Pose { pos: Vec3::new(0.0, 0.0, 0.0), vel: Vec3::new(2.0, 0.0, 0.0), heading: 350.0, flags: 0 };
        let b = Pose { pos: Vec3::new(10.0, 0.0, 0.0), vel: Vec3::new(2.0, 0.0, 0.0), heading: 10.0, flags: flags::SPRINT };
        let m = lerp_pose(&a, &b, 0.5);
        assert_eq!(m.pos, Vec3::new(5.0, 0.0, 0.0));
        assert!(m.heading.abs() < 1e-4);
        let e = extrapolate_pose(&a, 250);
        assert!((e.pos.x - 0.5).abs() < 1e-5);
    }

    #[test]
    fn clock_sync_prefers_low_rtt_samples() {
        let mut c = ClockSync::new();
        assert_eq!(c.offset_ms(), None);
        // server is 5000 ms ahead of the client clock.
        // true one-way delay: 10 ms → rtt 20 ms
        c.sample(1000, 1020, 5000 + 1010);
        assert_eq!(c.rtt_ms(), Some(20));
        // server_ms is stamped 10 ms after the client sent: offset = server - client = 5000.
        assert_eq!(c.offset_ms(), Some(5000));
        // noisy sample: rtt 300 ms, queued
        c.sample(1100, 1400, 5000 + 1140);
        assert_eq!(c.rtt_ms(), Some(20));
        let off = c.offset_ms().unwrap();
        assert!((off - (5000 + 1010 - 1010)).abs() <= 1);
        assert_eq!(c.estimate_server_time(2000), Some((2000 + off) as u32));
        // wrap-around of client clock still yields a sane offset
        let mut w = ClockSync::new();
        w.sample(u32::MAX - 5, 10, 123_460); // 16 ms rtt across wrap
        assert_eq!(w.rtt_ms(), Some(16));
        let est = w.estimate_server_time(100).unwrap();
        assert!(est >= 123_460 && est < 123_560);
    }
}
