use std::collections::BTreeSet;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

use vice_bot::{run_bots, BotOptions, Scenario};
use vice_net::NetClient;
use vice_proto::{self as proto, Message, RefuseCode};
use vice_server::{spawn, ServerConfig};

fn test_config() -> ServerConfig {
    ServerConfig { bind: "127.0.0.1:0".parse().unwrap(), quiet: true, ..ServerConfig::default() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_players_see_each_other_interpolated() {
    let handle = spawn(test_config()).await.unwrap();
    let addr = handle.addr;
    let opts = BotOptions { duration: Duration::from_millis(2600), settle: Duration::from_millis(900), scenario: Scenario::default() };
    let outcomes = tokio::task::spawn_blocking(move || run_bots(addr, 2, opts)).await.unwrap();
    handle.shutdown().await;

    assert_eq!(outcomes.len(), 2);
    let ids: BTreeSet<u16> = outcomes.iter().filter_map(|o| o.player_id).collect();
    assert_eq!(ids.len(), 2, "both bots must be connected with distinct ids: {outcomes:?}");
    for o in &outcomes {
        assert!(o.connected(), "{} not connected: {}", o.name, o.final_status);
        assert!(!o.remote_ids_seen.is_empty(), "{} never saw the other player", o.name);
        assert!(o.snapshots > 10, "{} got too few snapshots: {}", o.name, o.snapshots);
        assert!(o.moves_sent > 10, "{} sent too few moves: {}", o.name, o.moves_sent);
        assert!(o.ping_ms.is_some(), "{} never got a PONG", o.name);
        assert!(o.avg_err_m < 0.5, "{} avg interpolation error {:.3} m", o.name, o.avg_err_m);
        assert!(o.p95_err_m < 1.0, "{} p95 interpolation error {:.3} m", o.name, o.p95_err_m);
        if let Some(off) = o.clock_offset_ms {
            assert!(off.abs() < 1000, "{} clock offset looks wrong: {off}", o.name);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshots_are_culled_by_radius() {
    let mut cfg = test_config();
    cfg.cull_radius_m = 50.0;
    let handle = spawn(cfg).await.unwrap();
    let addr = handle.addr;
    let scenario = Scenario { spacing_m: 40.0, radius_m: 6.0, speed_mps: 1.5 };
    let opts = BotOptions { duration: Duration::from_millis(2800), settle: Duration::from_millis(1000), scenario };
    let outcomes = tokio::task::spawn_blocking(move || run_bots(addr, 3, opts)).await.unwrap();
    handle.shutdown().await;

    let ids: BTreeSet<u16> = outcomes.iter().filter_map(|o| o.player_id).collect();
    assert_eq!(ids.len(), 3, "three distinct players expected: {outcomes:?}");
    for o in &outcomes {
        let me = o.player_id.expect("connected");
        let expected: BTreeSet<u16> = ids
            .iter()
            .copied()
            .filter(|&other| other != me && scenario.origin(other).dist(scenario.origin(me)) <= 50.0)
            .collect();
        assert_eq!(o.remote_ids_seen, expected, "{} (#{me}) saw the wrong set of players", o.name);
        assert!(o.avg_err_m < 0.5, "{} avg interpolation error {:.3} m", o.name, o.avg_err_m);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_protocol_version_and_bad_name_are_refused() {
    let handle = spawn(test_config()).await.unwrap();
    let addr = handle.addr;
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(800))).unwrap();
    let mut buf = [0u8; 256];

    let n = proto::encode_hello(&mut buf, 999, "future", 1).unwrap();
    sock.send_to(&buf[..n], addr).unwrap();
    let (n, _) = sock.recv_from(&mut buf).unwrap();
    match proto::decode(&buf[..n]).unwrap() {
        Message::Refuse { code, .. } => assert_eq!(code, RefuseCode::VersionMismatch),
        other => panic!("expected REFUSE, got {other:?}"),
    }

    let n = proto::encode_hello(&mut buf, proto::PROTOCOL_VERSION, "   ", 2).unwrap();
    sock.send_to(&buf[..n], addr).unwrap();
    let (n, _) = sock.recv_from(&mut buf).unwrap();
    match proto::decode(&buf[..n]).unwrap() {
        Message::Refuse { code, .. } => assert_eq!(code, RefuseCode::BadName),
        other => panic!("expected REFUSE, got {other:?}"),
    }
    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_full_refuses_extra_player() {
    let mut cfg = test_config();
    cfg.max_players = 1;
    let handle = spawn(cfg).await.unwrap();
    let addr = handle.addr;

    let mut first = NetClient::connect(addr, "first").unwrap();
    let start = Instant::now();
    while !first.is_connected() && start.elapsed() < Duration::from_secs(2) {
        first.tick();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(first.is_connected(), "first player should connect");
    first.set_local_pose(proto::Pose::default());
    first.tick();

    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(800))).unwrap();
    let mut buf = [0u8; 256];
    let n = proto::encode_hello(&mut buf, proto::PROTOCOL_VERSION, "second", 5).unwrap();
    sock.send_to(&buf[..n], addr).unwrap();
    let (n, _) = sock.recv_from(&mut buf).unwrap();
    match proto::decode(&buf[..n]).unwrap() {
        Message::Refuse { code, .. } => assert_eq!(code, RefuseCode::ServerFull),
        other => panic!("expected REFUSE, got {other:?}"),
    }
    first.disconnect();
    handle.shutdown().await;
}
