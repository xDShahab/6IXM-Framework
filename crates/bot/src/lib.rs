//! Headless bots that walk deterministic circles and measure what they see
//! through the network, against the ground truth computed from the shared clock.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::thread;
use std::time::{Duration, Instant};

use vice_net::{ClientStatus, NetClient, Pose, Vec3};
use vice_proto::flags;

/// Deterministic player layout: player `id` walks a circle of `radius` metres
/// centred at `((id - 1) * spacing, 0, 10)`. Pure function of server time, so
/// every bot knows exactly where every other bot must be at any server time.
#[derive(Clone, Copy, Debug)]
pub struct Scenario {
    pub spacing_m: f32,
    pub radius_m: f32,
    pub speed_mps: f32,
}

impl Default for Scenario {
    fn default() -> Self {
        Self { spacing_m: 40.0, radius_m: 6.0, speed_mps: 1.5 }
    }
}

impl Scenario {
    pub fn origin(&self, id: u16) -> Vec3 {
        Vec3::new((id.max(1) as f32 - 1.0) * self.spacing_m, 0.0, 10.0)
    }

    pub fn pose(&self, id: u16, server_ms: u32) -> Pose {
        let c = self.origin(id);
        let omega = (self.speed_mps / self.radius_m.max(0.5)) as f64;
        let t = server_ms as f64 / 1000.0;
        let ang = omega * t + id as f64 * 1.7;
        let (sin, cos) = ang.sin_cos();
        let r = self.radius_m as f64;
        let x = c.x + (cos * r) as f32;
        let y = c.y + (sin * r) as f32;
        let v = self.speed_mps;
        let vel = Vec3::new((-(sin) * v as f64) as f32, (cos * v as f64) as f32, 0.0);
        let heading = (-vel.x).atan2(vel.y).to_degrees().rem_euclid(360.0);
        Pose { pos: Vec3::new(x, y, c.z), vel, heading, flags: flags::SPRINT }
    }
}

#[derive(Clone, Debug)]
pub struct BotOutcome {
    pub name: String,
    pub player_id: Option<u16>,
    /// How long after starting the bot became connected.
    pub connect_ms: Option<u64>,
    pub final_status: String,
    pub ping_ms: Option<u32>,
    pub clock_offset_ms: Option<i64>,
    pub snapshots: u64,
    pub moves_sent: u64,
    pub remote_ids_seen: BTreeSet<u16>,
    pub samples: u32,
    pub avg_err_m: f32,
    pub p95_err_m: f32,
    pub max_err_m: f32,
    pub errors: Vec<f32>,
}

impl BotOutcome {
    pub fn connected(&self) -> bool {
        self.player_id.is_some()
    }
}

pub struct BotOptions {
    pub duration: Duration,
    /// Time to wait after connecting before measuring (lets clock + buffer settle).
    pub settle: Duration,
    /// If true, stop as soon as `duration` is reached; the measurement window is
    /// `[settle, duration]`.
    pub scenario: Scenario,
}

impl Default for BotOptions {
    fn default() -> Self {
        Self { duration: Duration::from_millis(3000), settle: Duration::from_millis(900), scenario: Scenario::default() }
    }
}

/// Runs one headless client until `duration` elapses. Blocking; run it on its own thread.
pub fn run_bot(server: SocketAddr, index: usize, opts: &BotOptions) -> BotOutcome {
    let name = format!("bot-{index}");
    let mut outcome = BotOutcome {
        name: name.clone(),
        player_id: None,
        connect_ms: None,
        final_status: "not started".into(),
        ping_ms: None,
        clock_offset_ms: None,
        snapshots: 0,
        moves_sent: 0,
        remote_ids_seen: BTreeSet::new(),
        samples: 0,
        avg_err_m: 0.0,
        p95_err_m: 0.0,
        max_err_m: 0.0,
        errors: Vec::new(),
    };
    let mut net = match NetClient::connect(server, &name) {
        Ok(n) => n,
        Err(e) => {
            outcome.final_status = format!("socket error: {e}");
            return outcome;
        }
    };
    let started = Instant::now();
    let measure_from = opts.settle;
    let deadline = started + opts.duration;

    loop {
        let elapsed = started.elapsed();
        let status = net.status();
        match &status {
            ClientStatus::Connected { player_id } => {
                if outcome.player_id.is_none() {
                    outcome.player_id = Some(*player_id);
                    outcome.connect_ms = Some(elapsed.as_millis() as u64);
                }
                // Look the pose up for the server time we currently believe in.
                if let Some(server_ms) = net.estimated_server_ms() {
                    net.set_local_pose(opts.scenario.pose(*player_id, server_ms));
                }
            }
            ClientStatus::Refused { .. } => {
                outcome.final_status = format!("refused: {status:?}");
                break;
            }
            _ => {}
        }
        net.tick();

        if net.is_connected() && elapsed >= measure_from && elapsed <= opts.duration {
            if let (Some(render_ms), Some(my_id)) = (net.render_time_ms(), net.player_id()) {
                let remotes = net.remote_players();
                for r in &remotes {
                    if r.id == my_id {
                        continue; // never count yourself, even if a server bug echoed it
                    }
                    outcome.remote_ids_seen.insert(r.id);
                    let truth = opts.scenario.pose(r.id, render_ms);
                    let err = r.pose.pos.dist(truth.pos);
                    outcome.errors.push(err);
                }
                outcome.samples += 1;
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(4));
    }
    outcome.final_status = format!("{:?}", net.status());
    outcome.ping_ms = net.ping_ms();
    outcome.clock_offset_ms = net.clock_offset_ms();
    outcome.snapshots = net.stats.snapshots_received;
    outcome.moves_sent = net.stats.moves_sent;
    if !outcome.errors.is_empty() {
        let n = outcome.errors.len() as f32;
        outcome.avg_err_m = outcome.errors.iter().sum::<f32>() / n;
        outcome.max_err_m = outcome.errors.iter().cloned().fold(0.0, f32::max);
        outcome.errors.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let idx = ((outcome.errors.len() as f32 * 0.95).ceil() as usize).saturating_sub(1);
        outcome.p95_err_m = outcome.errors[idx.min(outcome.errors.len() - 1)];
    }
    outcome
}

/// Runs `clients` bots in parallel, waiting for all of them.
pub fn run_bots(server: SocketAddr, clients: usize, opts: BotOptions) -> Vec<BotOutcome> {
    let handles: Vec<_> = (0..clients)
        .map(|i| {
            let opts = BotOptions { duration: opts.duration, settle: opts.settle, scenario: opts.scenario };
            thread::spawn(move || run_bot(server, i, &opts))
        })
        .collect();
    handles.into_iter().map(|h| h.join().expect("bot thread panicked")).collect()
}
