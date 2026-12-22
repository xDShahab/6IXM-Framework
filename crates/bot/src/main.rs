use std::net::{SocketAddr, ToSocketAddrs};
use std::time::Duration;

use vice_bot::{run_bots, BotOptions, Scenario};

fn usage() -> ! {
    eprintln!(
        "vicebot — headless 6M test clients\n\n\
         USAGE:\n  vicebot --server <HOST:PORT> [OPTIONS]\n\n\
         OPTIONS:\n\
         \x20 --clients <N>       Number of bots (default 2)\n\
         \x20 --duration <SEC>    Run time in seconds (default 4)\n\
         \x20 --settle <SEC>      Measurement start after connect (default 0.9)\n\
         \x20 --spacing <M>       Distance between bot origins (default 40)\n\
         \x20 --radius <M>        Circle radius each bot walks (default 6)\n\
         \x20 --speed <MPS>       Walking speed (default 1.5)\n\
         \x20 -h, --help          Show this help\n\n\
         Exit code 0 when every connected bot saw the expected players and the\n\
         average interpolation error stayed under 0.5 m (p95 under 1.0 m)."
    );
    std::process::exit(2);
}

fn main() {
    let mut server: Option<String> = None;
    let mut clients: usize = 2;
    let mut duration_s: f64 = 4.0;
    let mut settle_s: f64 = 0.9;
    let mut scenario = Scenario::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| usage());
        match arg.as_str() {
            "--server" => server = Some(value()),
            "--clients" => clients = value().parse().unwrap_or_else(|_| usage()),
            "--duration" => duration_s = value().parse().unwrap_or_else(|_| usage()),
            "--settle" => settle_s = value().parse().unwrap_or_else(|_| usage()),
            "--spacing" => scenario.spacing_m = value().parse().unwrap_or_else(|_| usage()),
            "--radius" => scenario.radius_m = value().parse().unwrap_or_else(|_| usage()),
            "--speed" => scenario.speed_mps = value().parse().unwrap_or_else(|_| usage()),
            "-h" | "--help" => usage(),
            other => {
                eprintln!("unknown option: {other}");
                usage();
            }
        }
    }
    let server_str = server.unwrap_or_else(|| usage());
    let addr: SocketAddr = server_str
        .to_socket_addrs()
        .ok()
        .and_then(|mut it| it.next())
        .unwrap_or_else(|| {
            eprintln!("vicebot: cannot resolve {server_str}");
            std::process::exit(2);
        });
    if clients == 0 {
        usage();
    }
    println!("vicebot: {clients} client(s) -> {addr} for {duration_s:.1}s (spacing {:.0} m, radius {:.0} m, speed {:.1} m/s)", scenario.spacing_m, scenario.radius_m, scenario.speed_mps);
    let opts = BotOptions {
        duration: Duration::from_secs_f64(duration_s.max(0.5)),
        settle: Duration::from_secs_f64(settle_s.max(0.0)),
        scenario,
    };
    let outcomes = run_bots(addr, clients, opts);

    println!();
    println!("{:<7} {:<6} {:<8} {:>6} {:>6} {:>9} {:>9} {:>8} {:>8} {:>8}  seen", "bot", "id", "connect", "ping", "offset", "snapshots", "moves", "avg_err", "p95_err", "max_err");
    for o in &outcomes {
        let seen: Vec<String> = o.remote_ids_seen.iter().map(|i| format!("#{i}")).collect();
        println!(
            "{:<7} {:<6} {:<8} {:>6} {:>6} {:>9} {:>9} {:>7.3}m {:>7.3}m {:>7.3}m  {}",
            o.name,
            o.player_id.map(|i| format!("#{i}")).unwrap_or_else(|| "-".into()),
            o.connect_ms.map(|ms| format!("{ms}ms")).unwrap_or_else(|| "-".into()),
            o.ping_ms.map(|ms| format!("{ms}ms")).unwrap_or_else(|| "-".into()),
            o.clock_offset_ms.map(|ms| format!("{ms}ms")).unwrap_or_else(|| "-".into()),
            o.snapshots,
            o.moves_sent,
            o.avg_err_m,
            o.p95_err_m,
            o.max_err_m,
            if seen.is_empty() { "-".to_string() } else { seen.join(",") }
        );
    }

    let mut ok = true;
    for o in &outcomes {
        if !o.connected() {
            eprintln!("\nFAIL: {} never connected ({})", o.name, o.final_status);
            ok = false;
            continue;
        }
        if clients >= 2 && o.remote_ids_seen.is_empty() {
            eprintln!("\nFAIL: {} never saw any remote player", o.name);
            ok = false;
        }
        if !o.errors.is_empty() && (o.avg_err_m > 0.5 || o.p95_err_m > 1.0) {
            eprintln!("\nFAIL: {} interpolation error too high (avg {:.3} m, p95 {:.3} m)", o.name, o.avg_err_m, o.p95_err_m);
            ok = false;
        }
    }
    println!();
    if ok {
        println!("PASS: all {} bot(s) connected and rendered the others' interpolated poses", outcomes.len());
    } else {
        println!("FAIL: see messages above");
        std::process::exit(1);
    }
}
