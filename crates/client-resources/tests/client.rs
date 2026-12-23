//! Tests for the client-side resource runtime, including a full UDP round trip
//! (client Lua -> server Lua -> client Lua).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use vice_client_resources::{codec, ClientOutbound, ClientRuntime};
use vice_net::NetClient;
use vice_resources::codec::Value;
use vice_resources::{ResourceStatus, Runtime};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("vn-client-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.path(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&p, content).unwrap();
    }

    fn resources(&self) -> PathBuf {
        self.path("resources")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn s(v: &str) -> Value {
    Value::Str(v.to_string())
}

fn args_payload(args: &[Value]) -> Vec<u8> {
    codec::encode_args_values(args).unwrap()
}

struct Collected {
    logs: Vec<String>,
    server_events: Vec<(String, Vec<u8>)>,
    state_changes: Vec<(String, Vec<u8>, bool)>,
}

impl Collected {
    fn new() -> Self {
        Self { logs: Vec::new(), server_events: Vec::new(), state_changes: Vec::new() }
    }

    fn drain(&mut self, rt: &ClientRuntime) {
        for item in rt.drain_outbox() {
            match item {
                ClientOutbound::Log(l) => self.logs.push(l.replace('\t', " ")),
                ClientOutbound::TriggerServerEvent { name, payload } => self.server_events.push((name, payload)),
                ClientOutbound::StateChange { key, value, delete } => self.state_changes.push((key, value, delete)),
            }
        }
    }

    fn count_log(&self, needle: &str) -> usize {
        self.logs.iter().filter(|l| l.contains(needle)).count()
    }

    fn has_log(&self, needle: &str) -> bool {
        self.logs.iter().any(|l| l.contains(needle))
    }

    fn log_lines(&self) -> String {
        self.logs.join("\n")
    }
}

#[test]
fn client_scripts_run_shared_scripts_run_server_scripts_are_skipped() {
    let t = TempDir::new("load");
    t.write(
        "resources/show/fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta6'
lua54 'yes'
shared_scripts { 'shared/config.lua' }
client_scripts { 'client/*.lua' }
server_scripts { 'server/main.lua' }
"#,
    );
    t.write("resources/show/shared/config.lua", "SHOW_CONFIG = { title = 'vice' }\n");
    t.write(
        "resources/show/client/main.lua",
        r#"
print('client boot', GetCurrentResourceName(), IsDuplicityVersion(), SHOW_CONFIG.title, GetResourceState('show'))
AddEventHandler('onClientResourceStart', function(name)
    print('client start event', name)
end)
"#,
    );
    t.write("resources/show/server/main.lua", "error('server script must not run on the client')\n");

    let rt = ClientRuntime::new(t.resources());
    let list = rt.load_all();
    let show = list.iter().find(|r| r.name == "show").unwrap();
    assert_eq!(show.status, ResourceStatus::Started);
    assert_eq!(show.manifest.as_ref().unwrap().client_scripts, vec!["client/*.lua"]);

    let mut c = Collected::new();
    c.drain(&rt);
    assert!(c.has_log("[show] started"), "{}", c.log_lines());
    assert!(c.has_log("[show] client boot show false vice started"), "{}", c.log_lines());
    assert!(c.has_log("[show] client start event show"), "{}", c.log_lines());
    assert!(!c.log_lines().contains("server script must not run"), "{}", c.log_lines());
}

#[test]
fn net_events_require_registration_and_decode_args() {
    let t = TempDir::new("events");
    t.write("resources/ev/fxmanifest.lua", "fx_version 'cerulean'\nclient_scripts { 'main.lua' }\n");
    t.write(
        "resources/ev/main.lua",
        r#"
RegisterNetEvent('srv:ev', function(a, b, t)
    print('got', a, b, t and t.x)
end)
AddEventHandler('local:only', function(v)
    print('local fired', v)
end)
RegisterNetEvent('empty:args', function(...)
    print('nargs', select('#', ...))
end)
"#,
    );
    let rt = ClientRuntime::new(t.resources());
    rt.load_all();
    let mut c = Collected::new();
    c.drain(&rt);

    rt.server_event("srv:ev", &args_payload(&[s("x"), Value::Int(2), Value::Map(vec![(s("x"), Value::Int(7))])]));
    c.drain(&rt);
    assert!(c.has_log("[ev] got x 2 7"), "{}", c.log_lines());

    // Registered with AddEventHandler only: server events are not delivered, local triggers are.
    rt.server_event("local:only", &args_payload(&[Value::Int(1)]));
    c.drain(&rt);
    assert!(!c.has_log("local fired"), "{}", c.log_lines());
    rt.server_event("never:registered", &args_payload(&[]));
    c.drain(&rt);
    assert!(c.logs.iter().all(|l| !l.contains("malformed")), "{}", c.log_lines());

    rt.server_event("srv:ev", &[0xff, 0x01]);
    c.drain(&rt);
    assert!(c.has_log("dropped malformed server event 'srv:ev'"), "{}", c.log_lines());

    rt.server_event("empty:args", &args_payload(&[]));
    c.drain(&rt);
    assert!(c.has_log("[ev] nargs 0"), "{}", c.log_lines());

    // Local TriggerEvent reaches every handler on the event name.
    t.write(
        "resources/trig/fxmanifest.lua",
        "fx_version 'cerulean'\nclient_scripts { 'main.lua' }\n",
    );
    t.write(
        "resources/trig/main.lua",
        r#"
AddEventHandler('local:only', function(v) print('other handler', v) end)
RegisterNetEvent('run:local', function() TriggerEvent('local:only', 5) end)
"#,
    );
    rt.load_all();
    c.drain(&rt);
    rt.server_event("run:local", &args_payload(&[]));
    c.drain(&rt);
    assert!(c.has_log("[ev] local fired 5"), "{}", c.log_lines());
    assert!(c.has_log("[trig] other handler 5"), "{}", c.log_lines());
}

#[test]
fn trigger_server_event_encodes_args_and_checks_limits() {
    let t = TempDir::new("tse");
    t.write("resources/c/fxmanifest.lua", "fx_version 'cerulean'\nclient_scripts { 'main.lua' }\n");
    t.write(
        "resources/c/main.lua",
        r#"
RegisterNetEvent('fire', function()
    TriggerServerEvent('chat:send', 'hello', 42, { a = 1 })
end)
RegisterNetEvent('fire:bad', function()
    local ok, err = pcall(function() TriggerServerEvent('x', string.rep('y', 1500)) end)
    print('big blocked', not ok, err ~= nil)
    local ok2, err2 = pcall(function() TriggerServerEvent(string.rep('n', 60)) end)
    print('name blocked', not ok2, err2 ~= nil)
end)
RegisterNetEvent('fire:citizen', function()
    Citizen.TriggerServerEvent('citizen:ev', true)
end)
"#,
    );
    let rt = ClientRuntime::new(t.resources());
    rt.load_all();
    let mut c = Collected::new();
    c.drain(&rt);
    rt.server_event("fire", &args_payload(&[]));
    c.drain(&rt);
    assert_eq!(c.server_events.len(), 1);
    assert_eq!(c.server_events[0].0, "chat:send");
    assert_eq!(
        codec::decode_args_value(&c.server_events[0].1).unwrap(),
        vec![s("hello"), Value::Int(42), Value::Map(vec![(s("a"), Value::Int(1))])]
    );

    rt.server_event("fire:bad", &args_payload(&[]));
    c.drain(&rt);
    assert!(c.has_log("big blocked true true"), "{}", c.log_lines());
    assert!(c.has_log("name blocked true true"), "{}", c.log_lines());
    assert_eq!(c.server_events.len(), 1);

    rt.server_event("fire:citizen", &args_payload(&[]));
    c.drain(&rt);
    assert_eq!(c.server_events.last().unwrap().0, "citizen:ev");
    assert_eq!(codec::decode_args_value(&c.server_events.last().unwrap().1).unwrap(), vec![Value::Bool(true)]);
}

#[test]
fn create_thread_wait_and_thread_errors() {
    let t = TempDir::new("threads");
    t.write("resources/th/fxmanifest.lua", "fx_version 'cerulean'\nclient_scripts { 'main.lua' }\n");
    t.write(
        "resources/th/main.lua",
        r#"
CreateThread(function()
    print('t1 start')
    Wait(100)
    print('t1 after', GetGameTimer())
    Wait(50)
    print('t1 end', GetGameTimer())
end)
Citizen.CreateThread(function()
    for i = 1, 3 do
        Citizen.Wait(30)
        print('loop', i, GetGameTimer())
    end
end)
CreateThread(function()
    Wait(10)
    CreateThread(function()
        print('nested thread')
    end)
    Wait(10)
    error('thread boom')
end)
RegisterNetEvent('halt', function()
    halted = true
end)
CreateThread(function()
    while not halted do
        Wait(0)
    end
end)
"#,
    );
    let rt = ClientRuntime::new(t.resources());
    rt.load_all();
    let mut c = Collected::new();
    c.drain(&rt);

    // The infinite Wait(0) thread must not hang the tick: it hits the per-tick budget.
    rt.tick(0);
    c.drain(&rt);
    assert!(c.has_log("[th] t1 start"), "{}", c.log_lines());
    assert!(c.has_log("thread budget"), "{}", c.log_lines());

    rt.tick(29);
    c.drain(&rt);
    assert!(!c.has_log("loop"), "{}", c.log_lines());

    rt.tick(30);
    c.drain(&rt);
    assert!(c.has_log("[th] loop 1 30"), "{}", c.log_lines());

    rt.tick(60);
    c.drain(&rt);
    assert!(c.has_log("[th] loop 2 60"), "{}", c.log_lines());

    rt.tick(90);
    c.drain(&rt);
    assert!(c.has_log("[th] loop 3 90"), "{}", c.log_lines());
    // Nested thread was created at t=10; error happened at t=20.
    assert!(c.has_log("[th] nested thread"), "{}", c.log_lines());
    assert!(c.has_log("thread error"), "{}", c.log_lines());
    assert!(c.has_log("thread boom"), "{}", c.log_lines());

    rt.tick(100);
    c.drain(&rt);
    assert!(c.has_log("[th] t1 after 100"), "{}", c.log_lines());

    rt.tick(150);
    c.drain(&rt);
    assert!(c.has_log("[th] t1 end 150"), "{}", c.log_lines());

    rt.tick(200);
    c.drain(&rt);
    assert_eq!(rt.now_ms(), 200);
    // The finished threads do not repeat.
    rt.server_event("halt", &args_payload(&[]));
    c.drain(&rt);
    let before = c.logs.len();
    rt.tick(300);
    c.drain(&rt);
    assert_eq!(c.logs.len(), before, "{}", c.log_lines());
}

#[test]
fn timers_fire_and_can_be_cleared() {
    let t = TempDir::new("timers");
    t.write("resources/tm/fxmanifest.lua", "fx_version 'cerulean'\nclient_scripts { 'main.lua' }\n");
    t.write(
        "resources/tm/main.lua",
        r#"
SetTimeout(100, function() print('once', GetGameTimer()) end)
local count = 0
local iv
iv = SetInterval(50, function()
    count = count + 1
    print('tick', count, GetGameTimer())
    if count == 2 then ClearInterval(iv) end
end)
"#,
    );
    let rt = ClientRuntime::new(t.resources());
    rt.load_all();
    let mut c = Collected::new();
    c.drain(&rt);
    rt.tick(0);
    c.drain(&rt);
    assert!(c.logs.iter().all(|l| !l.contains("[tm] once") && !l.contains("[tm] tick")), "{}", c.log_lines());
    rt.tick(50);
    c.drain(&rt);
    assert!(c.has_log("[tm] tick 1 50"), "{}", c.log_lines());
    rt.tick(100);
    c.drain(&rt);
    assert!(c.has_log("[tm] tick 2 100"), "{}", c.log_lines());
    assert!(c.has_log("[tm] once 100"), "{}", c.log_lines());
    rt.tick(200);
    c.drain(&rt);
    let ticks = c.logs.iter().filter(|l| l.contains("[tm] tick")).count();
    assert_eq!(ticks, 2, "{}", c.log_lines());
}

#[test]
fn exports_and_statebags_on_the_client() {
    let t = TempDir::new("state");
    t.write("resources/lib/fxmanifest.lua", "fx_version 'cerulean'\nclient_scripts { 'main.lua' }\n");
    t.write("resources/lib/main.lua", "exports('double', function(x) return x * 2 end)\n");
    t.write("resources/st/fxmanifest.lua", "fx_version 'cerulean'\nclient_scripts { 'main.lua' }\n");
    t.write(
        "resources/st/main.lua",
        r#"
print('export', exports.lib:double(21))
AddStateBagChangeHandler(nil, nil, function(bag, key, value, reserved, replicated)
    print('bag', bag, key, tostring(value), replicated)
end)
AddStateBagChangeHandler('hp', 'player:*', function(bag, key, value)
    print('player hp', bag, value)
end)
RegisterNetEvent('probe', function()
    print('read', GlobalState.mode, LocalPlayer.state.role, LocalPlayer.source, PlayerId(), Player(7).state.gold)
    local ok = pcall(function() GlobalState.mode = 'hack' end)
    print('global write blocked', not ok)
    local ok2 = pcall(function() Player(7).state.gold = 1 end)
    print('other write blocked', not ok2)
    LocalPlayer.state.foo = 'bar'
    print('local write', LocalPlayer.state.foo)
end)
"#,
    );
    let rt = ClientRuntime::new(t.resources());
    rt.load_all();
    let mut c = Collected::new();
    c.drain(&rt);
    assert!(c.has_log("[st] export 42"), "{}", c.log_lines());

    rt.set_local_player(Some(7));
    let mut global = BTreeMap::new();
    global.insert("mode".to_string(), codec::encode_state_value(&s("rp")).unwrap());
    let mut players: BTreeMap<u16, BTreeMap<String, Vec<u8>>> = BTreeMap::new();
    let mut p7 = BTreeMap::new();
    p7.insert("role".to_string(), codec::encode_state_value(&s("cop")).unwrap());
    p7.insert("hp".to_string(), codec::encode_state_value(&Value::Int(100)).unwrap());
    players.insert(7, p7);
    let mut p8 = BTreeMap::new();
    p8.insert("gold".to_string(), codec::encode_state_value(&Value::Int(50)).unwrap());
    p8.insert("bad".to_string(), vec![0xff, 0xff]);
    players.insert(8, p8);
    rt.sync_state(&global, &players);
    c.drain(&rt);
    assert!(c.has_log("[st] bag global mode rp true"), "{}", c.log_lines());
    assert!(c.has_log("[st] bag player:7 role cop true"), "{}", c.log_lines());
    assert!(c.has_log("[st] bag player:8 gold 50 true"), "{}", c.log_lines());
    assert!(c.has_log("[st] player hp player:7 100"), "{}", c.log_lines());
    assert!(c.has_log("bad state value for 'player:8:bad'"), "{}", c.log_lines());

    rt.server_event("probe", &args_payload(&[]));
    c.drain(&rt);
    assert!(c.has_log("[st] read rp cop 7 7 nil"), "{}", c.log_lines());
    assert!(c.has_log("[st] global write blocked true"), "{}", c.log_lines());
    assert!(c.has_log("[st] other write blocked true"), "{}", c.log_lines());
    assert!(c.has_log("[st] local write bar"), "{}", c.log_lines());
    assert!(c.has_log("[st] bag player:7 foo bar true"), "{}", c.log_lines());

    // No changes -> no handler calls.
    let before = c.logs.len();
    rt.sync_state(&global, &players);
    c.drain(&rt);
    assert_eq!(c.logs.len(), before, "{}", c.log_lines());

    // Deletions arrive as nil values.
    let global2 = BTreeMap::new();
    let mut players2: BTreeMap<u16, BTreeMap<String, Vec<u8>>> = BTreeMap::new();
    let mut p7b = BTreeMap::new();
    p7b.insert("role".to_string(), codec::encode_state_value(&s("cop")).unwrap());
    players2.insert(7, p7b);
    rt.sync_state(&global2, &players2);
    c.drain(&rt);
    assert!(c.has_log("[st] bag global mode nil true"), "{}", c.log_lines());
    assert!(c.has_log("[st] player hp player:7 nil"), "{}", c.log_lines());
    assert!(c.has_log("[st] bag player:8 gold nil true"), "{}", c.log_lines());
    assert!(!c.logs.iter().any(|l| l.contains("bag player:7 role nil")), "{}", c.log_lines());
    // Local overlay survived the sync.
    rt.server_event("probe", &args_payload(&[]));
    c.drain(&rt);
    assert!(c.has_log("[st] read nil cop 7 7 nil"), "{}", c.log_lines());
    assert!(c.has_log("[st] local write bar"), "{}", c.log_lines());
}

#[test]
fn failed_client_script_is_isolated_and_restartable() {
    let t = TempDir::new("restart");
    t.write("resources/bad/fxmanifest.lua", "fx_version 'cerulean'\nclient_scripts { 'main.lua' }\n");
    t.write(
        "resources/bad/main.lua",
        "AddEventHandler('probe', function() print('BAD HANDLER RAN') end)\nerror('boom')\n",
    );
    t.write("resources/good/fxmanifest.lua", "fx_version 'cerulean'\nclient_scripts { 'main.lua' }\n");
    t.write(
        "resources/good/main.lua",
        r#"
AddEventHandler('onClientResourceStart', function(n) print('started-event', n) end)
RegisterNetEvent('good:hi', function() print('good hi') end)
"#,
    );
    let rt = ClientRuntime::new(t.resources());
    let list = rt.load_all();
    let status = |n: &str| list.iter().find(|r| r.name == n).map(|r| r.status.clone());
    assert!(matches!(status("bad"), Some(ResourceStatus::Error(ref e)) if e.contains("boom")), "{:?}", status("bad"));
    assert_eq!(status("good"), Some(ResourceStatus::Started));
    let mut c = Collected::new();
    c.drain(&rt);
    assert!(c.has_log("[good] started-event good"), "{}", c.log_lines());

    rt.server_event("probe", &args_payload(&[]));
    rt.server_event("good:hi", &args_payload(&[]));
    c.drain(&rt);
    assert!(c.has_log("[good] good hi"), "{}", c.log_lines());
    assert!(!c.log_lines().contains("BAD HANDLER RAN"));

    rt.stop_resource("good");
    c.drain(&rt);
    rt.server_event("good:hi", &args_payload(&[]));
    c.drain(&rt);
    assert_eq!(c.logs.iter().filter(|l| l.contains("good hi")).count(), 1, "{}", c.log_lines());
    assert_eq!(rt.list().iter().find(|r| r.name == "good").unwrap().status, ResourceStatus::Stopped);

    rt.restart_resource("good").unwrap();
    c.drain(&rt);
    assert!(c.logs.iter().filter(|l| l.contains("started-event good")).count() == 2, "{}", c.log_lines());
    rt.server_event("good:hi", &args_payload(&[]));
    c.drain(&rt);
    assert_eq!(c.logs.iter().filter(|l| l.contains("good hi")).count(), 2, "{}", c.log_lines());
}

/// Drives one client: applies NetClient events/state to the runtime, ticks it,
/// and sends queued TriggerServerEvent packets once connected.
fn pump_client(
    net: &mut NetClient,
    rt: &ClientRuntime,
    collected: &mut Collected,
    pending: &mut Vec<(String, Vec<u8>)>,
    pending_states: &mut Vec<(String, Option<Vec<u8>>)>,
    now_ms: u64,
) {
    net.tick();
    rt.set_local_player(net.player_id());
    rt.sync_state(net.global_state_map(), net.player_state_map());
    for key in net.take_state_rejections() {
        rt.state_rejected(&key);
    }
    for ev in net.take_events() {
        rt.server_event(&ev.name, &ev.payload);
    }
    rt.tick(now_ms);
    collected.drain(rt);
    for (name, payload) in collected.server_events.drain(..) {
        pending.push((name, payload));
    }
    for (key, value, delete) in collected.state_changes.drain(..) {
        pending_states.retain(|(k, _)| k != &key);
        pending_states.push((key, if delete { None } else { Some(value) }));
    }
    if net.is_connected() {
        pending.retain(|(name, payload)| net.send_event(name, payload).is_err());
        pending_states.retain(|(key, value)| net.send_state(key, value.as_deref()).is_err());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_lua_round_trips_through_server_and_other_client() {
    let t = TempDir::new("e2e");
    t.write(
        "resources/chat/fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta6'\nserver_scripts { 'server/main.lua' }\nclient_scripts { 'client/main.lua' }\n",
    );
    t.write(
        "resources/chat/server/main.lua",
        r#"
RegisterNetEvent('chat:send', function(text)
    TriggerClientEvent('chat:message', -1, { from = source, name = GetPlayerName(source), text = text })
end)
AddEventHandler('playerJoining', function(name)
    Player(source).state.role = 'player'
    GlobalState.lastJoiner = name
    TriggerClientEvent('player:hello', source, name)
end)
"#,
    );
    t.write(
        "resources/chat/client/main.lua",
        r#"
RegisterNetEvent('player:hello', function(name)
    print('hello', name, LocalPlayer.state.role, PlayerId(), GlobalState.lastJoiner ~= nil)
end)
RegisterNetEvent('chat:message', function(msg)
    print('chat', msg.name, msg.text)
end)
CreateThread(function()
    Wait(150)
    TriggerServerEvent('chat:send', 'from client lua')
end)
"#,
    );

    // The server runtime only runs server scripts of the same resource folder.
    let server_rt = Runtime::new(t.resources());
    let server_list = server_rt.load_all();
    assert_eq!(server_list.iter().find(|r| r.name == "chat").unwrap().status, ResourceStatus::Started);

    let mut cfg = vice_server::ServerConfig::default();
    cfg.bind = "127.0.0.1:0".parse().unwrap();
    cfg.tick_hz = 20;
    cfg.quiet = true;
    cfg.resources_dir = Some(t.resources());
    let handle = vice_server::spawn(cfg).await.unwrap();

    let mut alice = NetClient::connect(handle.addr, "alice").unwrap();
    let mut bob = NetClient::connect(handle.addr, "bob").unwrap();
    let alice_rt = ClientRuntime::new(t.resources());
    alice_rt.load_all();
    let bob_rt = ClientRuntime::new(t.resources());
    bob_rt.load_all();
    let mut alice_pending = Vec::new();
    let mut bob_pending = Vec::new();
    let mut alice_states: Vec<(String, Option<Vec<u8>>)> = Vec::new();
    let mut bob_states: Vec<(String, Option<Vec<u8>>)> = Vec::new();
    let mut ca = Collected::new();
    let mut cb = Collected::new();
    ca.drain(&alice_rt);
    cb.drain(&bob_rt);

    let started = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let now = started.elapsed().as_millis() as u64;
        pump_client(&mut alice, &alice_rt, &mut ca, &mut alice_pending, &mut alice_states, now);
        pump_client(&mut bob, &bob_rt, &mut cb, &mut bob_pending, &mut bob_states, now);
        let done = ca.has_log("[chat] hello alice player 1 true")
            && cb.has_log("[chat] hello bob player 2 true")
            && ca.has_log("[chat] chat alice from client lua")
            && ca.has_log("[chat] chat bob from client lua")
            && cb.has_log("[chat] chat alice from client lua")
            && cb.has_log("[chat] chat bob from client lua");
        if done {
            break;
        }
        if Instant::now() >= deadline {
            panic!("timed out; alice logs:\n{}\nbob logs:\n{}", ca.log_lines(), cb.log_lines());
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    handle.shutdown().await;
}

#[test]
fn local_state_writes_are_queued_and_reconciled_with_server_echo() {
    let t = TempDir::new("localstate");
    t.write("resources/ls/fxmanifest.lua", "fx_version 'cerulean'\nclient_scripts { 'main.lua' }\n");
    t.write(
        "resources/ls/main.lua",
        r#"
AddStateBagChangeHandler('foo', nil, function(bag, key, value)
    print('change', bag, key, tostring(value))
end)
RegisterNetEvent('write', function(v)
    LocalPlayer.state.foo = v
end)
RegisterNetEvent('erase', function()
    LocalPlayer.state.foo = nil
end)
RegisterNetEvent('probe', function()
    print('read', tostring(LocalPlayer.state.foo))
end)
"#,
    );
    let rt = ClientRuntime::new(t.resources());
    rt.load_all();
    let mut c = Collected::new();
    c.drain(&rt);
    rt.set_local_player(Some(7));
    c.drain(&rt);

    // A local write fires the handler once, reads back through the local overlay, and queues a StateChange.
    rt.server_event("write", &args_payload(&[s("bar")]));
    c.drain(&rt);
    assert_eq!(c.state_changes, vec![("foo".to_string(), codec::encode_state_value(&s("bar")).unwrap(), false)]);
    assert_eq!(c.count_log("[ls] change player:7 foo bar"), 1, "{}", c.log_lines());
    rt.server_event("probe", &args_payload(&[]));
    c.drain(&rt);
    assert!(c.has_log("[ls] read bar"), "{}", c.log_lines());

    // The server echoes the same value: the overlay is dropped, nothing fires twice, the read comes from the cache.
    let empty_global: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut p7 = BTreeMap::new();
    p7.insert("foo".to_string(), codec::encode_state_value(&s("bar")).unwrap());
    let mut players: BTreeMap<u16, BTreeMap<String, Vec<u8>>> = BTreeMap::new();
    players.insert(7, p7);
    rt.sync_state(&empty_global, &players);
    c.drain(&rt);
    assert_eq!(c.count_log("[ls] change player:7 foo bar"), 1, "echo must not fire a duplicate: {}", c.log_lines());
    rt.server_event("probe", &args_payload(&[]));
    c.drain(&rt);
    assert_eq!(c.count_log("[ls] read bar"), 2, "{}", c.log_lines());

    // A server-side override wins and fires a change.
    let mut p7 = BTreeMap::new();
    p7.insert("foo".to_string(), codec::encode_state_value(&s("baz")).unwrap());
    let mut players: BTreeMap<u16, BTreeMap<String, Vec<u8>>> = BTreeMap::new();
    players.insert(7, p7);
    rt.sync_state(&empty_global, &players);
    c.drain(&rt);
    assert_eq!(c.count_log("[ls] change player:7 foo baz"), 1, "{}", c.log_lines());
    rt.server_event("probe", &args_payload(&[]));
    c.drain(&rt);
    assert!(c.has_log("[ls] read baz"), "{}", c.log_lines());

    // Deleting locally shadows the cached value (reads nil) and queues a delete.
    c.state_changes.clear();
    rt.server_event("erase", &args_payload(&[]));
    c.drain(&rt);
    assert_eq!(c.state_changes, vec![("foo".to_string(), Vec::new(), true)]);
    assert_eq!(c.count_log("[ls] change player:7 foo nil"), 1, "{}", c.log_lines());
    rt.server_event("probe", &args_payload(&[]));
    c.drain(&rt);
    assert!(c.has_log("[ls] read nil"), "{}", c.log_lines());

    // The server's delete echo confirms it without a second handler call.
    rt.sync_state(&empty_global, &BTreeMap::new());
    c.drain(&rt);
    assert_eq!(c.count_log("[ls] change player:7 foo nil"), 1, "{}", c.log_lines());
    rt.server_event("probe", &args_payload(&[]));
    c.drain(&rt);
    assert_eq!(c.count_log("[ls] read nil"), 2, "{}", c.log_lines());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_statebag_write_replicates_through_server_to_all_clients() {
    let t = TempDir::new("statee2e");
    t.write(
        "resources/st/fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta6'\nserver_scripts { 'server/main.lua' }\nclient_scripts { 'client/main.lua' }\n",
    );
    t.write(
        "resources/st/server/main.lua",
        r#"
AddStateBagChangeHandler(nil, nil, function(bag, key, value, reserved, replicated)
    if key == 'mood' then
        TriggerClientEvent('srv:saw', -1, bag, tostring(value), replicated)
    end
end)
"#,
    );
    t.write(
        "resources/st/client/main.lua",
        r#"
RegisterNetEvent('go', function(value)
    LocalPlayer.state.mood = value
    print('local', tostring(LocalPlayer.state.mood))
end)
RegisterNetEvent('erase', function()
    LocalPlayer.state.mood = nil
end)
RegisterNetEvent('probe', function(pid)
    print('probe', pid, tostring(Player(pid).state.mood))
end)
AddStateBagChangeHandler('mood', 'player:*', function(bag, key, value, reserved, replicated)
    print('state', bag, key, tostring(value), replicated)
end)
RegisterNetEvent('srv:saw', function(bag, value, replicated)
    print('srv', bag, value, replicated)
end)
"#,
    );

    let mut cfg = vice_server::ServerConfig::default();
    cfg.bind = "127.0.0.1:0".parse().unwrap();
    cfg.tick_hz = 20;
    cfg.quiet = true;
    cfg.resources_dir = Some(t.resources());
    let handle = vice_server::spawn(cfg).await.unwrap();

    let mut alice = NetClient::connect(handle.addr, "alice").unwrap();
    let mut bob = NetClient::connect(handle.addr, "bob").unwrap();
    let alice_rt = ClientRuntime::new(t.resources());
    alice_rt.load_all();
    let bob_rt = ClientRuntime::new(t.resources());
    bob_rt.load_all();
    let mut ca = Collected::new();
    let mut cb = Collected::new();
    ca.drain(&alice_rt);
    cb.drain(&bob_rt);
    let mut a_events = Vec::new();
    let mut b_events = Vec::new();
    let mut a_states: Vec<(String, Option<Vec<u8>>)> = Vec::new();
    let mut b_states: Vec<(String, Option<Vec<u8>>)> = Vec::new();

    let started = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut phase = 0;
    loop {
        let now = started.elapsed().as_millis() as u64;
        pump_client(&mut alice, &alice_rt, &mut ca, &mut a_events, &mut a_states, now);
        pump_client(&mut bob, &bob_rt, &mut cb, &mut b_events, &mut b_states, now);
        match phase {
            0 if alice.is_connected() && bob.is_connected() => {
                let alice_id = alice.player_id().unwrap();
                assert_eq!(alice_id, 1);
                alice_rt.server_event("go", &args_payload(&[s("happy")]));
                phase = 1;
            }
            1 if ca.has_log("[st] local happy")
                && ca.count_log("[st] state player:1 mood happy") == 1
                && cb.count_log("[st] state player:1 mood happy") == 1
                && ca.has_log("[st] srv player:1 happy true")
                && cb.has_log("[st] srv player:1 happy true") =>
            {
                bob_rt.server_event("probe", &args_payload(&[Value::Int(1)]));
                phase = 2;
            }
            2 if cb.has_log("[st] probe 1 happy") => {
                alice_rt.server_event("erase", &args_payload(&[]));
                phase = 3;
            }
            3 if ca.count_log("[st] state player:1 mood nil") == 1
                && cb.count_log("[st] state player:1 mood nil") == 1
                && ca.has_log("[st] srv player:1 nil true")
                && cb.has_log("[st] srv player:1 nil true") =>
            {
                bob_rt.server_event("probe", &args_payload(&[Value::Int(1)]));
                phase = 4;
            }
            4 if cb.has_log("[st] probe 1 nil") => break,
            _ => {}
        }
        if Instant::now() >= deadline {
            panic!("timed out in phase {phase}; alice:\n{}\nbob:\n{}", ca.log_lines(), cb.log_lines());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // The handler ran exactly once per client for the write and once for the delete (no echo duplicates).
    assert_eq!(ca.count_log("[st] state player:1 mood happy"), 1, "{}", ca.log_lines());
    assert_eq!(cb.count_log("[st] state player:1 mood happy"), 1, "{}", cb.log_lines());
    assert_eq!(ca.count_log("[st] state player:1 mood nil"), 1, "{}", ca.log_lines());
    assert_eq!(cb.count_log("[st] state player:1 mood nil"), 1, "{}", cb.log_lines());

    handle.shutdown().await;
}

#[test]
fn server_lifecycle_events_mirror_on_client_runtime() {
    let t = TempDir::new("lifecycle");
    for name in ["a", "b"] {
        t.write(&format!("resources/{name}/fxmanifest.lua"), "fx_version 'cerulean'\nclient_scripts { 'main.lua' }\n");
        t.write(
            &format!("resources/{name}/main.lua"),
            &format!(
                "print('{name} up')\nAddEventHandler('onClientResourceStart', function(n) print('{name} start-event', n) end)\nAddEventHandler('onClientResourceStop', function(n) print('{name} stop-event', n) end)\n"
            ),
        );
    }
    let rt = ClientRuntime::new(t.resources());
    rt.load_all();
    let mut c = Collected::new();
    c.drain(&rt);
    assert_eq!(c.count_log("[a] a up"), 1, "{}", c.log_lines());
    assert_eq!(c.count_log("[b] b up"), 1, "{}", c.log_lines());
    assert!(c.has_log("[a] a start-event a"), "{}", c.log_lines());
    assert!(c.has_log("[b] b start-event b"), "{}", c.log_lines());

    // Server stops 'b': b's scripts and handlers go away, a is untouched.
    rt.server_event("vice:resource:stop", &args_payload(&[s("b")]));
    c.drain(&rt);
    assert!(c.has_log("[b] b stop-event b"), "{}", c.log_lines());
    assert!(c.has_log("[a] a stop-event b"), "{}", c.log_lines());
    assert!(c.has_log("[b] stopped"), "{}", c.log_lines());
    assert!(!c.has_log("[a] stop-event a"), "{}", c.log_lines());
    let list = rt.list();
    assert_eq!(list.iter().find(|r| r.name == "b").unwrap().status, ResourceStatus::Stopped);
    assert_eq!(list.iter().find(|r| r.name == "a").unwrap().status, ResourceStatus::Started);

    // Server starts it again: b boots a second time.
    rt.server_event("vice:resource:start", &args_payload(&[s("b")]));
    c.drain(&rt);
    assert_eq!(c.count_log("[b] b up"), 2, "{}", c.log_lines());
    assert!(c.has_log("[b] b start-event b"), "{}", c.log_lines());
    assert!(c.has_log("[b] started"), "{}", c.log_lines());

    // Restart goes through stop and start.
    rt.server_event("vice:resource:restart", &args_payload(&[s("a")]));
    c.drain(&rt);
    assert!(c.has_log("[a] a stop-event a"), "{}", c.log_lines());
    assert_eq!(c.count_log("[a] a up"), 2, "{}", c.log_lines());
    assert!(c.has_log("[a] a start-event a"), "{}", c.log_lines());

    // Unknown resources and malformed payloads are logged, never fatal.
    rt.server_event("vice:resource:start", &args_payload(&[s("ghost")]));
    c.drain(&rt);
    assert!(c.logs.iter().any(|l| l.contains("vice:resource:start") && l.contains("ghost")), "{}", c.log_lines());
    rt.server_event("vice:resource:stop", &[0xFF, 0x00]);
    c.drain(&rt);
    assert!(c.has_log("dropped malformed server event 'vice:resource:stop'"), "{}", c.log_lines());
}

#[test]
fn state_rejection_rolls_back_local_overlay() {
    let t = TempDir::new("reject");
    t.write("resources/ls/fxmanifest.lua", "fx_version 'cerulean'\nclient_scripts { 'main.lua' }\n");
    t.write(
        "resources/ls/main.lua",
        r#"
AddStateBagChangeHandler('role', 'player:*', function(bag, key, value) print('change', bag, key, tostring(value)) end)
AddStateBagChangeHandler('secret', 'player:*', function(bag, key, value) print('change', bag, key, tostring(value)) end)
RegisterNetEvent('write', function(k, v) LocalPlayer.state[k] = v end)
RegisterNetEvent('probe', function() print('read', tostring(LocalPlayer.state.role), tostring(LocalPlayer.state.secret)) end)
"#,
    );
    let rt = ClientRuntime::new(t.resources());
    rt.load_all();
    let mut c = Collected::new();
    c.drain(&rt);
    rt.set_local_player(Some(7));

    let empty_global: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut p7 = BTreeMap::new();
    p7.insert("role".to_string(), codec::encode_state_value(&s("player")).unwrap());
    let mut players = BTreeMap::new();
    players.insert(7, p7);
    rt.sync_state(&empty_global, &players);
    c.drain(&rt);
    assert_eq!(c.count_log("[ls] change player:7 role player"), 1, "{}", c.log_lines());

    // Optimistic write: the local overlay shows the new value and fires the handler once.
    rt.server_event("write", &args_payload(&[s("role"), s("admin")]));
    c.drain(&rt);
    assert_eq!(c.state_changes.len(), 1);
    assert_eq!(c.count_log("[ls] change player:7 role admin"), 1, "{}", c.log_lines());
    rt.server_event("probe", &args_payload(&[]));
    c.drain(&rt);
    assert!(c.has_log("[ls] read admin nil"), "{}", c.log_lines());

    // The server rejects the protected key: the overlay is dropped and handlers see the replicated value again.
    rt.state_rejected("role");
    c.drain(&rt);
    assert_eq!(c.count_log("[ls] change player:7 role player"), 2, "{}", c.log_lines());
    rt.server_event("probe", &args_payload(&[]));
    c.drain(&rt);
    assert!(c.has_log("[ls] read player nil"), "{}", c.log_lines());

    // A rejected key the server never had rolls back to nil.
    rt.server_event("write", &args_payload(&[s("secret"), s("x")]));
    c.drain(&rt);
    assert_eq!(c.count_log("[ls] change player:7 secret x"), 1, "{}", c.log_lines());
    rt.state_rejected("secret");
    c.drain(&rt);
    assert_eq!(c.count_log("[ls] change player:7 secret nil"), 1, "{}", c.log_lines());
    rt.server_event("probe", &args_payload(&[]));
    c.drain(&rt);
    assert_eq!(c.count_log("[ls] read player nil"), 2, "{}", c.log_lines());

    // Rejecting keys without a pending local write is a no-op.
    rt.state_rejected("role");
    rt.state_rejected("unknown");
    c.drain(&rt);
    assert_eq!(c.count_log("[ls] change player:7 role"), 3, "{}", c.log_lines());
    assert_eq!(c.count_log("[ls] change player:7 secret"), 2, "{}", c.log_lines());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protected_state_keys_are_rejected_by_the_server() {
    let t = TempDir::new("protected");
    t.write(
        "resources/st/fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta6'\nserver_scripts { 'server/main.lua' }\nclient_scripts { 'client/main.lua' }\n",
    );
    t.write(
        "resources/st/server/main.lua",
        r#"
AddStateBagChangeHandler(nil, nil, function(bag, key, value)
    if key == 'role' or key == '_secret' or key == 'money_cash' or key == 'nick' then
        TriggerClientEvent('srv:saw', -1, key, tostring(value))
    end
end)
AddEventHandler('playerJoining', function(name)
    Player(source).state.role = 'player'
end)
"#,
    );
    t.write(
        "resources/st/client/main.lua",
        r#"
RegisterNetEvent('srv:saw', function(key, value) print('srv', key, value) end)
AddStateBagChangeHandler(nil, 'player:*', function(bag, key, value) print('state', bag, key, tostring(value)) end)
RegisterNetEvent('go-protected', function()
    LocalPlayer.state.role = 'admin'
    LocalPlayer.state._secret = 'top'
    LocalPlayer.state.money_cash = 999
    print('optimistic', tostring(LocalPlayer.state.role), tostring(LocalPlayer.state._secret), tostring(LocalPlayer.state.money_cash))
end)
RegisterNetEvent('go-ok', function()
    LocalPlayer.state.nick = 'x'
    print('local-nick', tostring(LocalPlayer.state.nick))
end)
RegisterNetEvent('probe', function()
    print('probe', tostring(LocalPlayer.state.role), tostring(LocalPlayer.state._secret), tostring(LocalPlayer.state.money_cash), tostring(LocalPlayer.state.nick))
end)
"#,
    );

    let mut cfg = vice_server::ServerConfig::default();
    cfg.bind = "127.0.0.1:0".parse().unwrap();
    cfg.tick_hz = 20;
    cfg.quiet = true;
    cfg.resources_dir = Some(t.resources());
    cfg.protected_state_keys = vec!["role".into(), "money*".into()];
    let handle = vice_server::spawn(cfg).await.unwrap();

    let mut alice = NetClient::connect(handle.addr, "alice").unwrap();
    let mut bob = NetClient::connect(handle.addr, "bob").unwrap();
    let alice_rt = ClientRuntime::new(t.resources());
    alice_rt.load_all();
    let bob_rt = ClientRuntime::new(t.resources());
    bob_rt.load_all();
    let mut ca = Collected::new();
    let mut cb = Collected::new();
    ca.drain(&alice_rt);
    cb.drain(&bob_rt);
    let mut a_events = Vec::new();
    let mut b_events = Vec::new();
    let mut a_states: Vec<(String, Option<Vec<u8>>)> = Vec::new();
    let mut b_states: Vec<(String, Option<Vec<u8>>)> = Vec::new();

    let started = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut phase = 0;
    loop {
        let now = started.elapsed().as_millis() as u64;
        pump_client(&mut alice, &alice_rt, &mut ca, &mut a_events, &mut a_states, now);
        pump_client(&mut bob, &bob_rt, &mut cb, &mut b_events, &mut b_states, now);
        match phase {
            0 if alice.is_connected()
                && bob.is_connected()
                && ca.count_log("[st] state player:1 role player") == 1
                && cb.count_log("[st] state player:1 role player") == 1 =>
            {
                alice_rt.server_event("go-protected", &args_payload(&[]));
                phase = 1;
            }
            1 if ca.has_log("[st] optimistic admin top 999")
                && ca.count_log("[st] state player:1 role admin") == 1
                && ca.count_log("[st] state player:1 _secret top") == 1
                && ca.count_log("[st] state player:1 money_cash 999") == 1
                && ca.count_log("[st] state player:1 role player") == 2
                && ca.count_log("[st] state player:1 _secret nil") == 1
                && ca.count_log("[st] state player:1 money_cash nil") == 1 =>
            {
                alice_rt.server_event("probe", &args_payload(&[]));
                phase = 2;
            }
            2 if ca.has_log("[st] probe player nil nil nil") => {
                alice_rt.server_event("go-ok", &args_payload(&[]));
                phase = 3;
            }
            3 if ca.has_log("[st] srv nick x")
                && cb.has_log("[st] srv nick x")
                && ca.count_log("[st] state player:1 nick x") == 1
                && cb.count_log("[st] state player:1 nick x") == 1 =>
            {
                alice_rt.server_event("probe", &args_payload(&[]));
                phase = 4;
            }
            4 if ca.has_log("[st] probe player nil nil x") => break,
            _ => {}
        }
        if Instant::now() >= deadline {
            panic!("timed out in phase {phase}; alice:\n{}\nbob:\n{}", ca.log_lines(), cb.log_lines());
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    // Protected writes never reached the server's statebags or the other client.
    assert_eq!(ca.count_log("[st] state player:1 role admin"), 1, "only the optimistic local change: {}", ca.log_lines());
    assert_eq!(cb.count_log("[st] state player:1 role admin"), 0, "{}", cb.log_lines());
    assert_eq!(cb.count_log("[st] state player:1 _secret"), 0, "{}", cb.log_lines());
    assert_eq!(cb.count_log("[st] state player:1 money_cash"), 0, "{}", cb.log_lines());
    assert!(!ca.logs.iter().any(|l| l.contains("[st] srv role admin")), "{}", ca.log_lines());
    assert!(!ca.logs.iter().any(|l| l.contains("[st] srv _secret")), "{}", ca.log_lines());
    assert!(!ca.logs.iter().any(|l| l.contains("[st] srv money_cash")), "{}", ca.log_lines());
    assert_eq!(alice.take_state_rejections().len(), 0, "rejections were already consumed");

    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resource_lifecycle_controls_reach_clients_over_udp() {
    let t = TempDir::new("lifecycle-udp");
    t.write(
        "resources/alpha/fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta6'\nserver_scripts { 'server/main.lua' }\nclient_scripts { 'client/main.lua' }\n",
    );
    t.write(
        "resources/alpha/server/main.lua",
        r#"
print('alpha server up')
RegisterNetEvent('ctl:stop-beta', function() print('alpha stopping beta', tostring(StopResource('beta'))) end)
"#,
    );
    t.write(
        "resources/alpha/client/main.lua",
        r#"
print('alpha client up')
AddEventHandler('onClientResourceStop', function(n) print('alpha client stop', n) end)
AddEventHandler('onClientResourceStart', function(n) print('alpha client start', n) end)
RegisterNetEvent('client:ask-stop-beta', function() TriggerServerEvent('ctl:stop-beta') end)
"#,
    );
    t.write(
        "resources/beta/fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta6'\nserver_scripts { 'server/main.lua' }\nclient_scripts { 'client/main.lua' }\n",
    );
    t.write("resources/beta/server/main.lua", "print('beta server up')\n");
    t.write(
        "resources/beta/client/main.lua",
        r#"
print('beta client up')
AddEventHandler('onClientResourceStop', function(n) print('beta client stop', n) end)
"#,
    );

    let mut cfg = vice_server::ServerConfig::default();
    cfg.bind = "127.0.0.1:0".parse().unwrap();
    cfg.tick_hz = 20;
    cfg.quiet = true;
    cfg.resources_dir = Some(t.resources());
    let handle = vice_server::spawn(cfg).await.unwrap();
    // Stopped on the server before anyone joins; joining clients must mirror that.
    assert!(handle.stop_resource("beta"));

    let mut alice = NetClient::connect(handle.addr, "alice").unwrap();
    let alice_rt = ClientRuntime::new(t.resources());
    alice_rt.load_all();
    let mut ca = Collected::new();
    ca.drain(&alice_rt);
    assert_eq!(ca.count_log("[beta] beta client up"), 1, "{}", ca.log_lines());
    let mut a_events = Vec::new();
    let mut a_states: Vec<(String, Option<Vec<u8>>)> = Vec::new();

    let started = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut phase = 0;
    loop {
        let now = started.elapsed().as_millis() as u64;
        pump_client(&mut alice, &alice_rt, &mut ca, &mut a_events, &mut a_states, now);
        match phase {
            0 if alice.is_connected() && ca.count_log("[beta] beta client stop beta") == 1 => {
                assert_eq!(alice_rt.list().iter().find(|r| r.name == "beta").unwrap().status, ResourceStatus::Stopped);
                assert!(handle.start_resource("beta"));
                phase = 1;
            }
            1 if ca.count_log("[beta] beta client up") == 2 => {
                assert_eq!(alice_rt.list().iter().find(|r| r.name == "beta").unwrap().status, ResourceStatus::Started);
                alice_rt.server_event("client:ask-stop-beta", &args_payload(&[]));
                phase = 2;
            }
            2 if ca.count_log("[beta] beta client stop beta") == 2 => {
                assert!(handle.restart_resource("alpha"));
                phase = 3;
            }
            3 if ca.count_log("[alpha] alpha client up") == 2 => break,
            _ => {}
        }
        if Instant::now() >= deadline {
            panic!("timed out in phase {phase}; alice:\n{}", ca.log_lines());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(ca.has_log("[alpha] alpha client stop alpha"), "{}", ca.log_lines());
    assert_eq!(ca.count_log("[alpha] alpha client start alpha"), 2, "{}", ca.log_lines());
    assert_eq!(alice_rt.list().iter().find(|r| r.name == "alpha").unwrap().status, ResourceStatus::Started);
    assert_eq!(alice_rt.list().iter().find(|r| r.name == "beta").unwrap().status, ResourceStatus::Stopped);

    handle.shutdown().await;
}

#[test]
fn javascript_client_timers_and_events() {
    let dir = TempDir::new("js-client");
    dir.write("resources/js/fxmanifest.lua", "fx_version 'cerulean'\nclient_script 'main.js'\n");
    dir.write("resources/js/main.js", "onNet('js:reply', text => console.log(text)); setTimeout(() => emitNet('js:request', 'hello'), 10);");
    let runtime = ClientRuntime::new(dir.resources());
    runtime.start_resource("js").unwrap();
    runtime.tick(10);
    let mut collected = Collected::new();
    collected.drain(&runtime);
    assert!(collected.server_events.iter().any(|(name, payload)| name == "js:request" && codec::decode_args_value(payload).unwrap() == vec![s("hello")]));
    runtime.server_event("js:reply", &args_payload(&[s("hello!")]));
    collected.drain(&runtime);
    assert!(collected.has_log("hello!"));
}

#[test]
fn browser_ui_messages_and_resource_scoped_callbacks() {
    let dir = TempDir::new("nui");
    dir.write("resources/ui/fxmanifest.lua", "fx_version 'cerulean'\nclient_script 'main.lua'\nui_page 'index.html'\nfiles {'index.html'}\n");
    dir.write("resources/ui/index.html", "<h1>Test</h1>");
    dir.write("resources/ui/main.lua", "RegisterNUICallback('save', function(data, cb) SendNUIMessage({name=data.name}) cb({ok=true}) end)");
    let runtime = ClientRuntime::new(dir.resources());
    runtime.start_resource("ui").unwrap();
    let result = runtime.nui_callback("ui", "save", serde_json::json!({"name":"Player"})).unwrap();
    assert_eq!(result, serde_json::json!({"ok":true}));
    assert_eq!(runtime.drain_nui_messages(), vec![("ui".to_string(), serde_json::json!({"name":"Player"}))]);
    runtime.stop_resource("ui");
    assert!(runtime.nui_callback("ui", "save", serde_json::json!({})).is_err());
}
