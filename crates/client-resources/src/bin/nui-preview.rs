//! Develop browser resources using the real client script runtime without a game process.
use std::path::PathBuf;
use std::time::{Duration, Instant};
use vice_client_resources::{nui::NuiHost, ClientOutbound, ClientRuntime};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let directory = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("examples/resources"));
    let runtime = ClientRuntime::new(directory);
    runtime.load_all();
    let mut host = NuiHost::bind()?;
    host.pump(&runtime);
    let urls = host.urls();
    if urls.is_empty() {
        eprintln!("No running resource declares ui_page");
        return Ok(());
    }
    for url in urls {
        println!("Browser UI: {url}");
    }
    let started = Instant::now();
    loop {
        runtime.tick(started.elapsed().as_millis() as u64);
        host.pump(&runtime);
        for event in runtime.drain_outbox() {
            match event {
                ClientOutbound::Log(message) => println!("{message}"),
                ClientOutbound::TriggerServerEvent { name, .. } => {
                    println!("Offline preview: server event {name}")
                }
                ClientOutbound::StateChange { key, .. } => {
                    println!("Offline preview: state change {key}")
                }
            }
        }
        std::thread::sleep(Duration::from_millis(16));
    }
}
