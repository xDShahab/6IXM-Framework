//! Integration tests for the server-side resource runtime (no network) and the
//! full UDP path through `vice-net-server` + `NetClient`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use vice_net::NetClient;
use vice_resources::codec::{self, Value};
use vice_resources::{EventTarget, Outbound, ResourceStatus, Runtime, StateTarget};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("vn-res-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }

    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let p = self.path(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&p, content).unwrap();
        p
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

fn logs(items: &[Outbound]) -> Vec<String> {
    items
        .iter()
        .filter_map(|o| match o {
            Outbound::Log(l) => Some(l.replace('\t', " ")),
            _ => None,
        })
        .collect()
}

fn has_log(items: &[Outbound], needle: &str) -> bool {
    logs(items).iter().any(|l| l.contains(needle))
}

fn find_event<'a>(items: &'a [Outbound], name: &str) -> Vec<&'a Outbound> {
    items
        .iter()
        .filter(|o| matches!(o, Outbound::ClientEvent { name: n, .. } if n == name))
        .collect()
}

fn state_items(items: &[Outbound]) -> Vec<&Outbound> {
    items.iter().filter(|o| matches!(o, Outbound::State { .. })).collect()
}

fn s(v: &str) -> Value {
    Value::Str(v.to_string())
}

fn args_to_payload(args: &[Value]) -> Vec<u8> {
    codec::encode_args_values(args).unwrap()
}

#[test]
fn events_players_and_state_replication() {
    let t = TempDir::new("events");
    t.write(
        "resources/core/fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta6'\nserver_scripts { 'server/*.lua' }\n",
    );
    t.write(
        "resources/core/server/main.lua",
        r#"
print('core booted', GetCurrentResourceName(), IsDuplicityVersion())
RegisterNetEvent('greet:hello', function(name)
    print('server got greet from', source, name)
    TriggerClientEvent('greet:reply', source, { msg = 'hi ' .. name, from = source })
end)
AddEventHandler('playerJoining', function(name)
    print('join', source, name)
    Player(source).state.role = 'civilian'
    GlobalState.serverName = 'ViceNet Test'
    TriggerClientEvent('player:welcome', source, source, name)
end)
AddEventHandler('playerDropped', function(reason)
    print('drop', source, reason)
end)
"#,
    );
    let rt = Runtime::new(t.resources());
    let list = rt.load_all();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].name, "core");
    assert_eq!(list[0].status, ResourceStatus::Started);
    let out = rt.drain_outbox();
    assert!(has_log(&out, "[core] core booted core true"), "logs: {out:?}");

    // Join player 7: state + targeted event are produced.
    rt.player_joined(7, "ali");
    let out = rt.drain_outbox();
    assert!(has_log(&out, "[core] join 7 ali"), "logs: {out:?}");
    let states = state_items(&out);
    assert!(states.iter().any(|o| matches!(o, Outbound::State { bag, owner: 7, key, delete: false, to: StateTarget::All, .. } if *bag == 1 && key == "role")));
    assert!(states.iter().any(|o| matches!(o, Outbound::State { bag, owner: 0, key, delete: false, to: StateTarget::All, .. } if *bag == 0 && key == "serverName")));
    let welcome = find_event(&out, "player:welcome");
    assert_eq!(welcome.len(), 1);
    match welcome[0] {
        Outbound::ClientEvent { target, payload, .. } => {
            assert_eq!(*target, EventTarget::Player(7));
            assert_eq!(codec::decode_args_value(payload).unwrap(), vec![Value::Int(7), s("ali")]);
        }
        _ => unreachable!(),
    }

    // A second player gets a replay of existing global and player state.
    rt.player_joined(8, "sara");
    let out = rt.drain_outbox();
    let states = state_items(&out);
    assert!(states.iter().any(|o| matches!(o, Outbound::State { bag: 0, key, to: StateTarget::Player(8), delete: false, .. } if key == "serverName")));
    assert!(states.iter().any(|o| matches!(o, Outbound::State { bag: 1, owner: 7, key, to: StateTarget::Player(8), delete: false, .. } if key == "role")));
    assert!(states.iter().any(|o| matches!(o, Outbound::State { bag: 1, owner: 8, key, to: StateTarget::All, delete: false, .. } if key == "role")));

    // Client -> server event goes through RegisterNetEvent and gets source.
    rt.client_event(7, "greet:hello", args_to_payload(&[s("bob")]));
    let out = rt.drain_outbox();
    assert!(has_log(&out, "[core] server got greet from 7 bob"), "logs: {out:?}");
    let replies = find_event(&out, "greet:reply");
    assert_eq!(replies.len(), 1);
    match replies[0] {
        Outbound::ClientEvent { target, payload, .. } => {
            assert_eq!(*target, EventTarget::Player(7));
            let args = codec::decode_args_value(payload).unwrap();
            assert_eq!(args.len(), 1);
            match &args[0] {
                Value::Map(pairs) => {
                    assert!(pairs.contains(&(s("msg"), s("hi bob"))));
                    assert!(pairs.contains(&(s("from"), Value::Int(7))));
                }
                other => panic!("expected map, got {other:?}"),
            }
        }
        _ => unreachable!(),
    }

    // Unknown net events are dropped, malformed payloads are logged.
    rt.client_event(7, "not:registered", args_to_payload(&[s("x")]));
    assert!(rt.drain_outbox().is_empty());
    rt.client_event(7, "greet:hello", vec![0xff, 0x01]);
    let out = rt.drain_outbox();
    assert!(has_log(&out, "malformed event 'greet:hello'"), "logs: {out:?}");
    // Events from a player that never joined are ignored.
    rt.client_event(99, "greet:hello", args_to_payload(&[s("x")]));
    assert!(rt.drain_outbox().is_empty());

    // Leaving fires playerDropped and deletes the player's statebag on clients.
    rt.player_left(7, "quit");
    let out = rt.drain_outbox();
    assert!(has_log(&out, "[core] drop 7 quit"), "logs: {out:?}");
    assert!(out.iter().any(|o| matches!(o, Outbound::State { bag: 1, owner: 7, key, delete: true, to: StateTarget::All, .. } if key == "role")));
}

#[test]
fn exports_work_within_and_across_resources() {
    let t = TempDir::new("exports");
    t.write(
        "resources/mathx/fxmanifest.lua",
        "fx_version 'cerulean'\nserver_scripts { 'main.lua' }\n",
    );
    t.write(
        "resources/mathx/main.lua",
        r#"
exports('add', function(a, b) return a + b end)
exports('stats', function(list)
    local total = 0
    for _, v in ipairs(list) do total = total + v end
    return { total = total, n = #list, tag = 'ok' }
end)
"#,
    );
    t.write(
        "resources/app/fxmanifest.lua",
        "fx_version 'cerulean'\ndependency 'mathx'\nserver_scripts { 'main.lua' }\n",
    );
    t.write(
        "resources/app/main.lua",
        r#"
print('add2', exports.mathx:add(2, 3))
local st = exports.mathx:stats({ 1, 2, 3, 4 })
print('stats', st.total, st.n, st.tag)
exports('double', function(x) return x * 2 end)
print('own', exports:double(21))
RegisterNetEvent('app:calc', function(x)
    TriggerClientEvent('app:result', source, exports.mathx:add(x, 10), exports:double(x))
end)
"#,
    );
    let rt = Runtime::new(t.resources());
    let list = rt.load_all();
    let by = |n: &str| list.iter().find(|r| r.name == n).map(|r| r.status.clone());
    assert_eq!(by("mathx"), Some(ResourceStatus::Started));
    assert_eq!(by("app"), Some(ResourceStatus::Started));
    let out = rt.drain_outbox();
    assert!(has_log(&out, "[app] add2 5"), "logs: {out:?}");
    assert!(has_log(&out, "[app] stats 10 4 ok"), "logs: {out:?}");
    assert!(has_log(&out, "[app] own 42"), "logs: {out:?}");

    rt.player_joined(3, "x");
    rt.drain_outbox();
    rt.client_event(3, "app:calc", args_to_payload(&[Value::Int(5)]));
    let out = rt.drain_outbox();
    let res = find_event(&out, "app:result");
    assert_eq!(res.len(), 1);
    match res[0] {
        Outbound::ClientEvent { payload, .. } => {
            assert_eq!(codec::decode_args_value(payload).unwrap(), vec![Value::Int(15), Value::Int(10)]);
        }
        _ => unreachable!(),
    }
}

#[test]
fn local_events_nested_and_recursion_guard() {
    let t = TempDir::new("local");
    t.write(
        "resources/bus/fxmanifest.lua",
        "fx_version 'cerulean'\nserver_scripts { 'main.lua' }\n",
    );
    t.write(
        "resources/bus/main.lua",
        r#"
AddEventHandler('ping', function(v) TriggerClientEvent('pong', -1, v * 2) end)
AddEventHandler('relay', function(a, b) TriggerEvent('ping', a + b) end)
RegisterNetEvent('go', function() TriggerEvent('relay', 4, 6) end)
AddEventHandler('boom', function() TriggerEvent('boom', 1) end)
RegisterNetEvent('fireboom', function() TriggerEvent('boom') end)
"#,
    );
    let rt = Runtime::new(t.resources());
    rt.load_all();
    rt.drain_outbox();
    rt.player_joined(1, "p");
    rt.drain_outbox();
    rt.client_event(1, "go", args_to_payload(&[]));
    let out = rt.drain_outbox();
    let pong = find_event(&out, "pong");
    assert_eq!(pong.len(), 1);
    match pong[0] {
        Outbound::ClientEvent { target, payload, .. } => {
            assert_eq!(*target, EventTarget::All);
            assert_eq!(codec::decode_args_value(payload).unwrap(), vec![Value::Int(20)]);
        }
        _ => unreachable!(),
    }

    // A self-triggering event must stop at the depth guard instead of hanging.
    rt.client_event(1, "fireboom", args_to_payload(&[]));
    let out = rt.drain_outbox();
    assert!(has_log(&out, "nested deeper"), "logs: {out:?}");
}

#[test]
fn client_state_updates_bags_fires_handlers_and_replicates() {
    let t = TempDir::new("clientstate");
    t.write("resources/st/fxmanifest.lua", "fx_version 'cerulean'\nserver_scripts { 'main.lua' }\n");
    t.write(
        "resources/st/main.lua",
        r#"
AddStateBagChangeHandler(nil, nil, function(bagName, key, value, reserved, replicated)
    print('change', bagName, key, tostring(value), replicated)
end)
RegisterNetEvent('st:probe', function(id)
    print('probe', tostring(Player(id).state.mood))
end)
"#,
    );
    let rt = Runtime::new(t.resources());
    rt.load_all();
    rt.drain_outbox();
    rt.player_joined(5, "alice");
    rt.drain_outbox();

    let happy = codec::encode_state_value(&s("happy")).unwrap();
    rt.client_state(5, "mood", &happy, false);
    let out = rt.drain_outbox();
    assert!(has_log(&out, "[st] change player:5 mood happy true"), "logs:\n{}", logs(&out).join("\n"));
    assert!(state_items(&out).iter().any(|o| matches!(o,
        Outbound::State { bag: 1, owner: 5, key, value, delete: false, to: StateTarget::All } if key == "mood" && *value == happy
    )));
    rt.client_event(5, "st:probe", args_to_payload(&[Value::Int(5)]));
    let out = rt.drain_outbox();
    assert!(has_log(&out, "[st] probe happy"), "logs:\n{}", logs(&out).join("\n"));

    // Repeating the same value is a no-op: no handler, no outbound state.
    rt.client_state(5, "mood", &happy, false);
    let out = rt.drain_outbox();
    assert!(state_items(&out).is_empty(), "unexpected state outbox: {out:?}");
    assert!(!has_log(&out, "change"), "logs:\n{}", logs(&out).join("\n"));

    // A delete removes the key, fires the handler with nil, and replicates the delete.
    rt.client_state(5, "mood", &[], true);
    let out = rt.drain_outbox();
    assert!(has_log(&out, "[st] change player:5 mood nil true"), "logs:\n{}", logs(&out).join("\n"));
    assert!(state_items(&out).iter().any(|o| matches!(o,
        Outbound::State { bag: 1, owner: 5, key, value, delete: true, to: StateTarget::All } if key == "mood" && value.is_empty()
    )));

    // Unknown players, bad keys and bad values are ignored (bad values are logged).
    rt.client_state(99, "mood", &happy, false);
    assert!(rt.drain_outbox().is_empty());
    rt.client_state(5, "bad", &[0xff, 0xff], false);
    let out = rt.drain_outbox();
    assert!(has_log(&out, "dropped bad state 'bad' from player #5"), "logs:\n{}", logs(&out).join("\n"));
    assert!(state_items(&out).is_empty());
    rt.client_state(5, "", &happy, false);
    assert!(rt.drain_outbox().is_empty());

    // A late joiner receives the stored player state in the replay.
    let calm = codec::encode_state_value(&s("calm")).unwrap();
    rt.client_state(5, "mood", &calm, false);
    rt.drain_outbox();
    rt.player_joined(6, "bob");
    let out = rt.drain_outbox();
    assert!(state_items(&out).iter().any(|o| matches!(o,
        Outbound::State { bag: 1, owner: 5, key, value, delete: false, to: StateTarget::Player(6) } if key == "mood" && *value == calm
    )));
}

#[test]
fn statebags_notify_handlers_and_enforce_limits() {
    let t = TempDir::new("state");
    t.write(
        "resources/st/fxmanifest.lua",
        "fx_version 'cerulean'\nserver_scripts { 'main.lua' }\n",
    );
    t.write(
        "resources/st/main.lua",
        r#"
AddStateBagChangeHandler('hp', nil, function(bagName, key, value, reserved, replicated)
    print('changed', bagName, key, value, replicated)
    GlobalState.mirror = value
end)
AddStateBagChangeHandler('gold', 'player:*', function() end)
AddStateBagChangeHandler('gold', nil, function(bagName, key, value)
    print('gold', bagName, value)
end)
RegisterNetEvent('st:run', function(id)
    GlobalState.hp = 100
    GlobalState.temp = 'x'
    GlobalState.temp = nil
    print('read hp', GlobalState.hp)
    Player(id).state.gold = 50
    print('read gold', Player(id).state.gold)
    local ok, err = pcall(function() GlobalState.huge = string.rep('x', 1200) end)
    print('huge blocked', not ok, err ~= nil)
    local ok2 = pcall(function() GlobalState[''] = 1 end)
    print('empty key blocked', not ok2)
end)
"#,
    );
    let rt = Runtime::new(t.resources());
    rt.load_all();
    rt.drain_outbox();
    rt.player_joined(4, "p");
    rt.drain_outbox();
    rt.client_event(4, "st:run", args_to_payload(&[Value::Int(4)]));
    let out = rt.drain_outbox();
    let all_logs = logs(&out).join("\n");
    assert!(all_logs.contains("[st] changed global hp 100 true"), "logs:\n{all_logs}");
    assert!(all_logs.contains("[st] read hp 100"), "logs:\n{all_logs}");
    assert!(all_logs.contains("[st] gold player:4 50"), "logs:\n{all_logs}");
    assert!(all_logs.contains("[st] read gold 50"), "logs:\n{all_logs}");
    assert!(all_logs.contains("huge blocked true true"), "logs:\n{all_logs}");
    assert!(all_logs.contains("empty key blocked true"), "logs:\n{all_logs}");

    let states = state_items(&out);
    assert!(states.iter().any(|o| matches!(o, Outbound::State { bag: 0, key, delete: false, .. } if key == "hp")));
    assert!(states.iter().any(|o| matches!(o, Outbound::State { bag: 0, key, delete: false, .. } if key == "mirror")));
    assert!(states.iter().any(|o| matches!(o, Outbound::State { bag: 0, key, delete: true, .. } if key == "temp")));
    assert!(states.iter().any(|o| matches!(o, Outbound::State { bag: 1, owner: 4, key, delete: false, .. } if key == "gold")));
    // Nothing was stored under "huge" or "".
    assert!(!states.iter().any(|o| matches!(o, Outbound::State { key, delete: false, .. } if key == "huge" || key.is_empty())));

    // Leaving deletes the player statebag and notifies handlers.
    out.iter().for_each(drop);
    rt.player_left(4, "gone");
    let out = rt.drain_outbox();
    assert!(state_items(&out).iter().any(|o| matches!(o, Outbound::State { bag: 1, owner: 4, key, delete: true, .. } if key == "gold")));
}

#[test]
fn timers_fire_once_or_repeat_and_can_be_cleared() {
    let t = TempDir::new("timers");
    t.write(
        "resources/tm/fxmanifest.lua",
        "fx_version 'cerulean'\nserver_scripts { 'main.lua' }\n",
    );
    t.write(
        "resources/tm/main.lua",
        r#"
SetTimeout(100, function()
    TriggerClientEvent('tm:once', -1, GetGameTimer())
end)
local count = 0
local iv
iv = SetInterval(50, function()
    count = count + 1
    TriggerClientEvent('tm:tick', -1, count)
    if count == 3 then ClearInterval(iv) end
end)
SetTimeout(10, function() print('never') end)
"#,
    );
    let rt = Runtime::new(t.resources());
    rt.load_all();
    rt.drain_outbox();
    rt.player_joined(1, "p");
    rt.drain_outbox();

    rt.tick(0);
    assert!(rt.drain_outbox().is_empty());
    rt.tick(50);
    assert_eq!(find_event(&rt.drain_outbox(), "tm:tick").len(), 1);
    rt.tick(100);
    let out = rt.drain_outbox();
    assert!(find_event(&out, "tm:once").len() == 1);
    match find_event(&out, "tm:once")[0] {
        Outbound::ClientEvent { payload, .. } => assert_eq!(codec::decode_args_value(payload).unwrap(), vec![Value::Int(100)]),
        _ => unreachable!(),
    }
    assert_eq!(find_event(&out, "tm:tick").len(), 1); // second tick of the interval
    rt.tick(150);
    let out = rt.drain_outbox();
    match find_event(&out, "tm:tick")[0] {
        Outbound::ClientEvent { payload, .. } => assert_eq!(codec::decode_args_value(payload).unwrap(), vec![Value::Int(3)]),
        _ => unreachable!(),
    }
    // cleared interval stays silent; the 10ms timeout already fired at tick 50
    rt.tick(400);
    assert!(rt.drain_outbox().is_empty());
    assert_eq!(rt.now_ms(), 400);
}

#[test]
fn failed_resource_is_isolated_and_can_be_restarted() {
    let t = TempDir::new("restart");
    t.write(
        "resources/bad/fxmanifest.lua",
        "fx_version 'cerulean'\nserver_scripts { 'main.lua' }\n",
    );
    t.write(
        "resources/bad/main.lua",
        "AddEventHandler('probe', function() print('BAD HANDLER RAN') end)\nerror('boom')\n",
    );
    t.write(
        "resources/good/fxmanifest.lua",
        "fx_version 'cerulean'\nserver_scripts { 'main.lua' }\n",
    );
    t.write(
        "resources/good/main.lua",
        r#"
AddEventHandler('onResourceStart', function(n) print('started-event', n) end)
AddEventHandler('probe', function() print('good probe') end)
RegisterNetEvent('good:hi', function() TriggerClientEvent('good:out', source, 'hi') end)
"#,
    );
    let rt = Runtime::new(t.resources());
    let list = rt.load_all();
    let status = |n: &str| list.iter().find(|r| r.name == n).map(|r| r.status.clone());
    assert!(matches!(status("bad"), Some(ResourceStatus::Error(ref e)) if e.contains("boom")), "{:?}", status("bad"));
    assert_eq!(status("good"), Some(ResourceStatus::Started));
    let out = rt.drain_outbox();
    assert!(has_log(&out, "[good] started-event good"), "{:?}", logs(&out));

    // The handler registered by the failed script before its error was purged.
    rt.player_joined(1, "p");
    rt.drain_outbox();
    rt.client_event(1, "good:hi", args_to_payload(&[]));
    let out = rt.drain_outbox();
    assert_eq!(find_event(&out, "good:out").len(), 1);
    assert!(!has_log(&out, "BAD HANDLER RAN"));

    // Stop: handlers are gone.
    rt.stop_resource("good");
    rt.drain_outbox();
    rt.client_event(1, "good:hi", args_to_payload(&[]));
    assert!(rt.drain_outbox().is_empty());
    assert_eq!(rt.list().iter().find(|r| r.name == "good").unwrap().status, ResourceStatus::Stopped);

    // Restart: scripts run again and the start event fires again.
    rt.restart_resource("good").unwrap();
    let out = rt.drain_outbox();
    assert!(has_log(&out, "[good] started-event good"));
    rt.client_event(1, "good:hi", args_to_payload(&[]));
    let out = rt.drain_outbox();
    assert_eq!(find_event(&out, "good:out").len(), 1);
}

#[test]
fn resource_files_are_sandboxed() {
    let t = TempDir::new("files");
    t.write("resources/fs/data.txt", "seed data");
    t.write(
        "resources/fs/fxmanifest.lua",
        "fx_version 'cerulean'\nfiles { 'data.txt' }\nserver_scripts { 'main.lua' }\n",
    );
    t.write(
        "resources/fs/main.lua",
        r#"
print('loaded:', LoadResourceFile('fs', 'data.txt'))
print('saved:', SaveResourceFile('fs', 'out/result.txt', 'saved!'))
local ok, err = pcall(function() return LoadResourceFile('fs', '../escape.txt') end)
print('escape blocked', not ok, err ~= nil)
"#,
    );
    // A file outside the resource folder that must stay unreachable.
    t.write("resources/escape.txt", "secret");
    let rt = Runtime::new(t.resources());
    rt.load_all();
    let out = rt.drain_outbox();
    let all = logs(&out).join("\n");
    assert!(all.contains("[fs] loaded: seed data"), "{all}");
    assert!(all.contains("[fs] saved: true"), "{all}");
    assert!(all.contains("[fs] escape blocked true true"), "{all}");
    assert_eq!(std::fs::read_to_string(t.path("resources/fs/out/result.txt")).unwrap(), "saved!");
}

#[test]
fn host_thread_runs_scripts_and_forwards_outbox() {
    let t = TempDir::new("host");
    t.write(
        "resources/h/fxmanifest.lua",
        "fx_version 'cerulean'\nserver_scripts { 'main.lua' }\n",
    );
    t.write(
        "resources/h/main.lua",
        r#"
RegisterNetEvent('h:echo', function(v) TriggerClientEvent('h:back', source, v) end)
AddEventHandler('playerJoining', function(name)
    TriggerClientEvent('h:join', source, name)
end)
"#,
    );
    let host = vice_resources::ResourceHost::spawn(t.resources());
    host.send(vice_resources::Command::PlayerJoined { id: 2, name: "z".into() });
    host.send(vice_resources::Command::ClientEvent { player: 2, name: "h:echo".into(), payload: args_to_payload(&[Value::Int(9)]) });
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut got = Vec::new();
    while Instant::now() < deadline {
        got.extend(host.drain());
        if got.iter().filter(|o| matches!(o, Outbound::ClientEvent { .. })).count() >= 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // Console-style lifecycle commands: failures are logged even in quiet host mode.
    host.send(vice_resources::Command::StartResource("missing".into()));
    host.send(vice_resources::Command::RestartResource("missing".into()));
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        got.extend(host.drain());
        if has_log(&got, "[missing] start failed") && has_log(&got, "[missing] restart failed") {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    host.shutdown();
    assert!(has_log(&got, "[missing] start failed"), "{:?}", logs(&got));
    assert!(has_log(&got, "[missing] restart failed"), "{:?}", logs(&got));
    assert_eq!(find_event(&got, "h:join").len(), 1);
    let back = find_event(&got, "h:back");
    assert_eq!(back.len(), 1);
    match back[0] {
        Outbound::ClientEvent { target, payload, .. } => {
            assert_eq!(*target, EventTarget::Player(2));
            assert_eq!(codec::decode_args_value(payload).unwrap(), vec![Value::Int(9)]);
        }
        _ => unreachable!(),
    }
}

fn lifecycle_events(items: &[Outbound]) -> Vec<(&'static str, String, EventTarget)> {
    items
        .iter()
        .filter_map(|o| match o {
            Outbound::ClientEvent { target, name, payload } => {
                let kind = match name.as_str() {
                    "vice:resource:start" => "start",
                    "vice:resource:stop" => "stop",
                    "vice:resource:restart" => "restart",
                    _ => return None,
                };
                let resource = match codec::decode_args_value(payload).ok()?.into_iter().next()? {
                    Value::Str(s) => s,
                    _ => return None,
                };
                Some((kind, resource, *target))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn resource_lifecycle_events_and_script_control() {
    let t = TempDir::new("lifecycle");
    t.write("resources/core/fxmanifest.lua", "fx_version 'cerulean'\ngame 'gta6'\nserver_scripts { 'main.lua' }\n");
    t.write(
        "resources/core/main.lua",
        r#"
print('core booted')
AddEventHandler('onResourceStart', function(name) print('start-event', name) end)
AddEventHandler('onResourceStop', function(name) print('stop-event', name) end)
RegisterNetEvent('ctl:stop-other', function() print('request stop', tostring(StopResource('other'))) end)
RegisterNetEvent('ctl:restart-self', function() print('request restart', tostring(RestartResource(GetCurrentResourceName()))) end)
RegisterNetEvent('ctl:bad', function() print('bad start', tostring(StartResource('../evil'))) end)
RegisterNetEvent('ctl:missing', function() print('missing start', tostring(StartResource('missing'))) end)
RegisterNetEvent('ctl:list', function() print('list', table.concat(GetResources(), ',')) end)
"#,
    );
    t.write("resources/other/fxmanifest.lua", "fx_version 'cerulean'\ngame 'gta6'\nserver_scripts { 'main.lua' }\n");
    t.write(
        "resources/other/main.lua",
        "print('other booted')\nAddEventHandler('onResourceStop', function(name) print('other stop-event', name) end)\n",
    );

    let rt = Runtime::new(t.resources());
    rt.load_all();
    let out = rt.drain_outbox();
    assert_eq!(lifecycle_events(&out), vec![("start", "core".to_string(), EventTarget::All), ("start", "other".to_string(), EventTarget::All)]);
    assert!(has_log(&out, "[core] core booted"));
    assert!(has_log(&out, "[other] other booted"));

    // A restart emits stop then start for the same resource.
    rt.restart_resource("other").unwrap();
    let out = rt.drain_outbox();
    assert_eq!(lifecycle_events(&out), vec![("stop", "other".to_string(), EventTarget::All), ("start", "other".to_string(), EventTarget::All)]);

    // Stopping a resource leaves it stopped; a player joining afterwards is told to mirror that.
    rt.stop_resource("other");
    let out = rt.drain_outbox();
    assert_eq!(lifecycle_events(&out), vec![("stop", "other".to_string(), EventTarget::All)]);
    rt.player_joined(1, "ali");
    let out = rt.drain_outbox();
    assert_eq!(lifecycle_events(&out), vec![("stop", "other".to_string(), EventTarget::Player(1))]);
    assert_eq!(rt.list().iter().find(|r| r.name == "other").unwrap().status, ResourceStatus::Stopped);

    rt.start_resource("other").unwrap();
    let out = rt.drain_outbox();
    assert_eq!(lifecycle_events(&out), vec![("start", "other".to_string(), EventTarget::All)]);

    // Script-driven StopResource is queued until the next tick.
    rt.client_event(1, "ctl:stop-other", args_to_payload(&[]));
    let out = rt.drain_outbox();
    assert!(has_log(&out, "[core] request stop true"), "logs: {out:?}");
    assert!(lifecycle_events(&out).is_empty(), "stop must wait for tick: {out:?}");
    rt.tick(1000);
    let out = rt.drain_outbox();
    assert_eq!(lifecycle_events(&out), vec![("stop", "other".to_string(), EventTarget::All)], "outbox: {out:?}");
    assert!(has_log(&out, "[other] other stop-event other"), "logs: {out:?}");
    assert_eq!(rt.list().iter().find(|r| r.name == "other").unwrap().status, ResourceStatus::Stopped);

    // A resource can restart itself from inside its own handler.
    rt.client_event(1, "ctl:restart-self", args_to_payload(&[]));
    let out = rt.drain_outbox();
    assert!(has_log(&out, "[core] request restart true"), "logs: {out:?}");
    rt.tick(2000);
    let out = rt.drain_outbox();
    assert_eq!(lifecycle_events(&out), vec![("stop", "core".to_string(), EventTarget::All), ("start", "core".to_string(), EventTarget::All)], "outbox: {out:?}");
    assert!(has_log(&out, "[core] stop-event core"), "logs: {out:?}");
    assert!(has_log(&out, "[core] core booted"), "logs: {out:?}");
    assert!(has_log(&out, "[core] start-event core"), "logs: {out:?}");
    assert_eq!(rt.list().iter().find(|r| r.name == "core").unwrap().status, ResourceStatus::Started);

    // GetResources lists the running resources; bad names are refused by the API itself.
    rt.client_event(1, "ctl:list", args_to_payload(&[]));
    let out = rt.drain_outbox();
    assert!(has_log(&out, "[core] list core"), "logs: {out:?}");
    rt.client_event(1, "ctl:bad", args_to_payload(&[]));
    let out = rt.drain_outbox();
    assert!(has_log(&out, "[core] bad start false"), "logs: {out:?}");
    rt.tick(3000);
    assert!(lifecycle_events(&rt.drain_outbox()).is_empty());

    // Starting a missing resource fails at tick time without killing the runtime.
    rt.client_event(1, "ctl:missing", args_to_payload(&[]));
    rt.tick(4000);
    let out = rt.drain_outbox();
    assert!(has_log(&out, "[missing] start failed"), "logs: {out:?}");
    assert!(lifecycle_events(&out).is_empty(), "outbox: {out:?}");
}

#[test]
fn resync_state_replays_existing_state_between_sync_frames() {
    let t = TempDir::new("resync");
    t.write("resources/core/fxmanifest.lua", "fx_version 'cerulean'\ngame 'gta6'\nserver_scripts { 'main.lua' }\n");
    t.write(
        "resources/core/main.lua",
        r#"
AddEventHandler('playerJoining', function(name)
    GlobalState.serverName = 'ViceNet Test'
    Player(source).state.role = 'civilian'
    Player(source).state.money = 250
end)
"#,
    );
    let rt = Runtime::new(t.resources());
    rt.load_all();
    let _ = rt.drain_outbox();
    rt.player_joined(7, "ali");
    let out = rt.drain_outbox();
    assert!(out.iter().all(|o| !matches!(o, Outbound::StateSyncBegin { .. } | Outbound::StateSyncEnd { .. })));

    rt.resync_state(7);
    let out = rt.drain_outbox();
    assert_eq!(out.first(), Some(&Outbound::StateSyncBegin { to: StateTarget::Player(7) }));
    assert_eq!(out.last(), Some(&Outbound::StateSyncEnd { to: StateTarget::Player(7) }));
    let states = state_items(&out);
    assert_eq!(states.len(), 3, "outbox: {out:?}");
    for o in &states {
        match o {
            Outbound::State { to, .. } => assert_eq!(*to, StateTarget::Player(7)),
            _ => unreachable!(),
        }
    }
    assert!(states.iter().any(|o| matches!(o, Outbound::State { bag: 0, key, .. } if key == "serverName")));
    assert!(states.iter().any(|o| matches!(o, Outbound::State { bag: 1, owner: 7, key, .. } if key == "role")));
    assert!(states.iter().any(|o| matches!(o, Outbound::State { bag: 1, owner: 7, key, .. } if key == "money")));

    // Unknown players get nothing.
    rt.resync_state(99);
    assert!(rt.drain_outbox().is_empty());
}

fn wait<T>(timeout: Duration, mut body: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = body() {
            return Some(v);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn udp_server_delivers_script_events_and_state() {
    let t = TempDir::new("e2e");
    t.write(
        "resources/chat/fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta6'\nserver_scripts { 'main.lua' }\n",
    );
    t.write(
        "resources/chat/main.lua",
        r#"
RegisterNetEvent('chat:send', function(text)
    TriggerClientEvent('chat:message', -1, { from = source, name = GetPlayerName(source), text = text })
end)
AddEventHandler('playerJoining', function(name)
    Player(source).state.role = 'player'
    GlobalState.lastJoiner = name
    TriggerClientEvent('player:hello', source, name)
end)
RegisterNetEvent('chat:kickme', function() DropPlayer(source, 'kicked by test') end)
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

    // Connect both.
    wait(Duration::from_secs(3), || {
        alice.tick();
        bob.tick();
        (alice.is_connected() && bob.is_connected()).then_some(())
    })
    .expect("both clients connect");
    let alice_id = alice.player_id().unwrap();
    let bob_id = bob.player_id().unwrap();
    assert_ne!(alice_id, bob_id);

    // Alice gets her join event and both states; bob's join updated GlobalState.
    let mut alice_events = Vec::new();
    let mut bob_events = Vec::new();
    wait(Duration::from_secs(3), || {
        alice.tick();
        bob.tick();
        alice_events.extend(alice.take_events());
        bob_events.extend(bob.take_events());
        (alice_events.iter().any(|e| e.name == "player:hello")
            && bob.global_state("lastJoiner").and_then(|b| codec::decode_value(b).ok()) == Some(s("bob")))
            .then_some(())
    })
    .expect("state and join event arrive");

    let hellos: Vec<_> = alice_events.iter().filter(|e| e.name == "player:hello").collect();
    assert_eq!(hellos.len(), 1, "each event is delivered once");
    assert_eq!(codec::decode_args_value(&hellos[0].payload).unwrap(), vec![s("alice")]);
    // everyone got GlobalState.lastJoiner from bob's join; state values are codec-encoded
    assert_eq!(codec::decode_value(alice.global_state("lastJoiner").unwrap()).unwrap(), s("bob"));
    assert_eq!(codec::decode_value(alice.player_state(bob_id, "role").unwrap()).unwrap(), s("player"));
    assert_eq!(codec::decode_value(bob.player_state(alice_id, "role").unwrap()).unwrap(), s("player"));

    // Alice triggers a net event; both clients receive the broadcast with source + name.
    alice.send_event("chat:send", &args_to_payload(&[s("hello world")])).unwrap();
    let mut bob_chat = None;
    let mut alice_chat = None;
    wait(Duration::from_secs(3), || {
        alice.tick();
        bob.tick();
        alice_events.extend(alice.take_events());
        bob_events.extend(bob.take_events());
        for e in &bob_events {
            if e.name == "chat:message" {
                bob_chat = Some(e.clone());
            }
        }
        for e in &alice_events {
            if e.name == "chat:message" {
                alice_chat = Some(e.clone());
            }
        }
        (bob_chat.is_some() && alice_chat.is_some()).then_some(())
    })
    .expect("chat broadcast reaches everyone");
    let args = codec::decode_args_value(&bob_chat.unwrap().payload).unwrap();
    assert_eq!(args.len(), 1);
    match &args[0] {
        Value::Map(pairs) => {
            assert!(pairs.contains(&(s("from"), Value::Int(alice_id as i64))));
            assert!(pairs.contains(&(s("name"), s("alice"))));
            assert!(pairs.contains(&(s("text"), s("hello world"))));
        }
        other => panic!("unexpected chat arg: {other:?}"),
    }

    // Client -> server event is acknowledged, so the client stops retransmitting it.
    assert_eq!(alice.stats.events_sent, 1);
    assert_eq!(bob.stats.events_sent, 0);

    // DropPlayer disconnects the sender while the other client stays online.
    bob.send_event("chat:kickme", &args_to_payload(&[])).unwrap();
    wait(Duration::from_secs(3), || {
        alice.tick();
        bob.tick();
        (!bob.is_connected() && alice.is_connected()).then_some(())
    })
    .expect("DropPlayer disconnects bob");
    // The remaining client loses bob's statebag.
    wait(Duration::from_secs(3), || {
        alice.tick();
        alice.take_events();
        alice.player_state(bob_id, "role").is_none().then_some(())
    })
    .expect("player state removed after leave");

    handle.shutdown().await;
}

fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        let dest = to.join(e.file_name());
        if p.is_dir() {
            copy_tree(&p, &dest);
        } else {
            std::fs::copy(&p, &dest).unwrap();
        }
    }
}

fn state_of(items: &[Outbound], owner: u16, key: &str) -> Option<Value> {
    items.iter().rev().find_map(|o| match o {
        Outbound::State { owner: o_owner, key: k, delete, value, .. } if *o_owner == owner && k == key => {
            Some(if *delete { Value::Nil } else { codec::decode_state_value(value).unwrap() })
        }
        _ => None,
    })
}

fn notify_texts(items: &[Outbound]) -> Vec<String> {
    items
        .iter()
        .filter_map(|o| match o {
            Outbound::ClientEvent { name, payload, .. } if name == "rp:notify" => {
                let args = codec::decode_args_value(payload).ok()?;
                match args.first()? {
                    Value::Map(pairs) => pairs.iter().find(|(k, _)| *k == s("text")).and_then(|(_, v)| match v {
                        Value::Str(t) => Some(t.clone()),
                        _ => None,
                    }),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

#[test]
fn rp_example_jobs_money_inventory_and_persistence() {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/resources");
    let t = TempDir::new("rp");
    copy_tree(&src, &t.resources());
    // Extra resource that drives the rp exports for Sara.
    t.write("resources/boss/fxmanifest.lua", "fx_version 'cerulean'\nserver_scripts { 'main.lua' }\n");
    t.write(
        "resources/boss/main.lua",
        r#"
AddEventHandler('playerJoining', function(name)
    if name ~= 'Sara' then return end
    local id = source
    SetTimeout(0, function()
        local ok = exports.rp:GiveItem(id, 'medkit', 2)
        local bank = exports.rp:AddMoney(id, 'bank', 100)
        local job = exports.rp:SetJob(id, 'medic')
        local prof = exports.rp:GetProfile(id)
        print('boss-grant', ok, bank, job, prof and prof.job, prof and prof.inventory and prof.inventory.medkit)
    end)
end)
"#,
    );
    let rt = Runtime::new(t.resources());
    let list = rt.load_all();
    for want in ["rp", "chat", "boss"] {
        assert_eq!(
            list.iter().find(|r| r.name == want).map(|r| r.status.clone()),
            Some(ResourceStatus::Started),
            "{want}: {list:?}"
        );
    }
    rt.drain_outbox();

    // Join: default profile is pushed into the player's statebag.
    rt.tick(1000);
    rt.player_joined(7, "Ali");
    let out = rt.drain_outbox();
    assert_eq!(state_of(&out, 7, "job"), Some(s("civilian")), "{out:?}");
    assert_eq!(state_of(&out, 7, "cash"), Some(Value::Int(500)));
    assert_eq!(state_of(&out, 7, "bank"), Some(Value::Int(2500)));
    assert!(matches!(state_of(&out, 7, "inventory"), Some(Value::Array(a)) if a.is_empty()), "{out:?}");
    assert!(notify_texts(&out).iter().any(|x| x.contains("Welcome Ali")), "{:?}", notify_texts(&out));

    // Jobs: valid job changes state, unknown job is rejected without a state write.
    rt.client_event(7, "rp:setJob", args_to_payload(&[s("police")]));
    let out = rt.drain_outbox();
    assert_eq!(state_of(&out, 7, "job"), Some(s("police")));
    rt.client_event(7, "rp:setJob", args_to_payload(&[s("hacker")]));
    let out = rt.drain_outbox();
    assert_eq!(state_of(&out, 7, "job"), None);
    assert!(notify_texts(&out).iter().any(|x| x.contains("Unknown job")), "{:?}", notify_texts(&out));

    // Work: salary goes to the bank, a second shift inside the interval is refused.
    rt.client_event(7, "rp:work", args_to_payload(&[]));
    let out = rt.drain_outbox();
    assert_eq!(state_of(&out, 7, "bank"), Some(Value::Int(3000)));
    rt.client_event(7, "rp:work", args_to_payload(&[]));
    let out = rt.drain_outbox();
    assert_eq!(state_of(&out, 7, "bank"), None);
    assert!(notify_texts(&out).iter().any(|x| x.contains("Shift not finished")), "{:?}", notify_texts(&out));
    rt.tick(121000);
    rt.client_event(7, "rp:work", args_to_payload(&[]));
    let out = rt.drain_outbox();
    assert_eq!(state_of(&out, 7, "bank"), Some(Value::Int(3500)));

    // Shop: 2 water costs $10 from the bank; unknown items and overweight buys change nothing.
    rt.client_event(7, "rp:buy", args_to_payload(&[s("water"), Value::Int(2)]));
    let out = rt.drain_outbox();
    assert_eq!(state_of(&out, 7, "bank"), Some(Value::Int(3490)));
    match state_of(&out, 7, "inventory") {
        Some(Value::Map(pairs)) => assert!(pairs.contains(&(s("water"), Value::Int(2))), "{pairs:?}"),
        other => panic!("unexpected inventory: {other:?}"),
    }
    rt.client_event(7, "rp:buy", args_to_payload(&[s("rocket"), Value::Int(1)]));
    let out = rt.drain_outbox();
    assert!(notify_texts(&out).iter().any(|x| x.contains("Unknown item")), "{:?}", notify_texts(&out));
    // 6 repair kits weigh 24 + 2 water = 26 > 20.
    rt.client_event(7, "rp:buy", args_to_payload(&[s("repairkit"), Value::Int(6)]));
    let out = rt.drain_outbox();
    assert!(state_items(&out).is_empty(), "overweight purchase must not change state: {out:?}");
    assert!(notify_texts(&out).iter().any(|x| x.contains("Too heavy")), "{:?}", notify_texts(&out));

    // Use one water, drop the last one; phone is not usable.
    rt.client_event(7, "rp:use", args_to_payload(&[s("water")]));
    let out = rt.drain_outbox();
    match state_of(&out, 7, "inventory") {
        Some(Value::Map(pairs)) => assert!(pairs.contains(&(s("water"), Value::Int(1))), "{pairs:?}"),
        other => panic!("unexpected inventory: {other:?}"),
    }
    rt.client_event(7, "rp:dropItem", args_to_payload(&[s("water"), Value::Int(1)]));
    let out = rt.drain_outbox();
    assert!(matches!(state_of(&out, 7, "inventory"), Some(Value::Array(a)) if a.is_empty()), "{out:?}");
    rt.client_event(7, "rp:use", args_to_payload(&[s("phone")]));
    let out = rt.drain_outbox();
    assert!(notify_texts(&out).iter().any(|x| x.contains("cannot use")), "{:?}", notify_texts(&out));

    // Sara joins; the boss resource grants a medkit, $100 bank and the medic job through exports.
    rt.player_joined(9, "Sara");
    rt.drain_outbox();
    rt.tick(121000);
    let out = rt.drain_outbox();
    assert!(has_log(&out, "[boss] boss-grant true 2600 true medic 2"), "{:?}", logs(&out));
    assert_eq!(state_of(&out, 9, "job"), Some(s("medic")));
    assert_eq!(state_of(&out, 9, "bank"), Some(Value::Int(2600)));
    assert!(matches!(state_of(&out, 9, "inventory"), Some(Value::Map(p)) if p.contains(&(s("medkit"), Value::Int(2)))));

    // Pay: cash moves between players, overpaying and self-pay are refused.
    rt.client_event(7, "rp:pay", args_to_payload(&[Value::Int(9), Value::Int(200)]));
    let out = rt.drain_outbox();
    assert_eq!(state_of(&out, 7, "cash"), Some(Value::Int(300)));
    assert_eq!(state_of(&out, 9, "cash"), Some(Value::Int(700)));
    rt.client_event(7, "rp:pay", args_to_payload(&[Value::Int(9), Value::Int(1000)]));
    let out = rt.drain_outbox();
    assert!(state_items(&out).is_empty());
    assert!(notify_texts(&out).iter().any(|x| x.contains("Not enough cash")), "{:?}", notify_texts(&out));
    rt.client_event(7, "rp:pay", args_to_payload(&[Value::Int(7), Value::Int(10)]));
    let out = rt.drain_outbox();
    assert!(notify_texts(&out).iter().any(|x| x.contains("not online")), "{:?}", notify_texts(&out));

    // Leaving saves the profile; a fresh runtime restores it for the same name.
    rt.player_left(7, "quit");
    let out = rt.drain_outbox();
    assert!(has_log(&out, "profile saved"), "{:?}", logs(&out));
    let saved = std::fs::read_to_string(t.path("resources/rp/data/profiles.txt")).unwrap();
    assert!(saved.contains("ali\tAli\tpolice\t300\t3490\t"), "{saved:?}");
    drop(rt);

    let rt2 = Runtime::new(t.resources());
    let list = rt2.load_all();
    assert!(list.iter().any(|r| r.name == "rp" && r.status == ResourceStatus::Started), "{list:?}");
    rt2.drain_outbox();
    rt2.player_joined(3, "ali");
    let out = rt2.drain_outbox();
    assert_eq!(state_of(&out, 3, "job"), Some(s("police")));
    assert_eq!(state_of(&out, 3, "cash"), Some(Value::Int(300)));
    assert_eq!(state_of(&out, 3, "bank"), Some(Value::Int(3490)));
}

#[test]
fn javascript_network_event_can_reply_to_lua_client() {
    let dir = TempDir::new("js-event");
    dir.write("resources/js/fxmanifest.lua", "fx_version 'cerulean'\nserver_script 'main.js'\n");
    dir.write("resources/js/main.js", "onNet('js:request', text => emitNet('js:reply', Number(source), text + '!'));\n");
    let runtime = Runtime::new(dir.resources());
    runtime.start_resource("js").unwrap();
    runtime.player_joined(7, "test");
    runtime.drain_outbox();
    runtime.client_event(7, "js:request", args_to_payload(&[s("hello")]));
    let output = runtime.drain_outbox();
    assert!(output.iter().any(|item| matches!(item, Outbound::ClientEvent { target: EventTarget::Player(7), name, payload } if name == "js:reply" && codec::decode_args_value(payload).unwrap() == vec![s("hello!")])));
}

#[test]
fn resource_dependency_cycle_returns_error() {
    let dir = TempDir::new("cycle");
    dir.write("resources/a/fxmanifest.lua", "fx_version 'cerulean'\ndependency 'b'\n");
    dir.write("resources/b/fxmanifest.lua", "fx_version 'cerulean'\ndependency 'a'\n");
    let runtime = Runtime::new(dir.resources());
    assert!(runtime.start_resource("a").unwrap_err().contains("cyclic"));
}
