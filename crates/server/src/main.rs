use vice_server::{spawn, ServerConfig};

fn usage() -> ! {
    eprintln!(
        "vice-server — authoritative 6M server\n\n\
         USAGE:\n  vice-server [OPTIONS]\n\n\
         OPTIONS:\n\
         \x20 --bind <ADDR>          Bind address (default 0.0.0.0:7777)\n\
         \x20 --tick-hz <N>          Snapshots per second (default 20)\n\
         \x20 --cull-radius <M>      Culling radius in metres (default 150)\n\
         \x20 --max-players <N>      Player cap (default 64)\n\
         \x20 --resources <DIR>      Resource folder (fxmanifest.lua + Lua 5.4 scripts)\n\
         \x20 --protect-state <KEYS> Comma-separated statebag keys clients may not write\n\
         \x20                        (`*` suffix matches prefixes; `_`-prefixed keys are always protected)\n\
         \x20 --quiet                Do not log joins/leaves\n\
         \x20 -h, --help             Show this help\n\n\
         CONSOLE (stdin, when --resources is set):\n\
         \x20 start <name> | stop <name> | restart <name>"
    );
    std::process::exit(2);
}

#[tokio::main]
async fn main() {
    let mut cfg = ServerConfig::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| usage());
        match arg.as_str() {
            "--bind" => cfg.bind = value().parse().unwrap_or_else(|_| usage()),
            "--tick-hz" => cfg.tick_hz = value().parse().unwrap_or_else(|_| usage()),
            "--cull-radius" => cfg.cull_radius_m = value().parse().unwrap_or_else(|_| usage()),
            "--max-players" => cfg.max_players = value().parse().unwrap_or_else(|_| usage()),
            "--resources" => cfg.resources_dir = Some(value().into()),
            "--protect-state" => {
                cfg.protected_state_keys =
                    value().split(',').map(|k| k.trim().to_string()).filter(|k| !k.is_empty()).collect();
            }
            "--quiet" => cfg.quiet = true,
            "-h" | "--help" => usage(),
            other => {
                eprintln!("unknown option: {other}");
                usage();
            }
        }
    }
    let handle = spawn(cfg).await.unwrap_or_else(|e| {
        eprintln!("vice-server: could not bind: {e}");
        std::process::exit(1);
    });
    let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    tokio::task::spawn_blocking(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            if line_tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut stdin_open = true;
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            line = line_rx.recv(), if stdin_open => match line {
                None => stdin_open = false,
                Some(line) => {
                    let mut parts = line.split_whitespace();
                    let Some(cmd) = parts.next() else { continue };
                    let name = parts.next();
                    let ok = match (cmd, name) {
                        ("start", Some(n)) => handle.start_resource(n),
                        ("stop", Some(n)) => handle.stop_resource(n),
                        ("restart", Some(n)) => handle.restart_resource(n),
                        ("start" | "stop" | "restart", None) => {
                            println!("vice-server: usage: {cmd} <resource>");
                            continue;
                        }
                        ("help", _) => {
                            println!("vice-server: console commands: start <resource>, stop <resource>, restart <resource>");
                            continue;
                        }
                        (other, _) => {
                            println!("vice-server: unknown console command '{other}'");
                            continue;
                        }
                    };
                    if !ok {
                        println!("vice-server: resource system is off (start with --resources <DIR>)");
                    }
                }
            }
        }
    }
    handle.shutdown().await;
}
