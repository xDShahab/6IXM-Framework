//! Server-side resource runtime: one sandboxed Lua 5.4 state per resource,
//! FiveM-compatible event, export and statebag APIs, all driven from a single thread.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use mlua::{Function, Lua, LuaOptions, RegistryKey, StdLib, Table, Value as LuaValue, Variadic};

use vice_proto as proto;

use crate::codec::{self, Value};
use crate::manifest::{self, Manifest, ScriptSet};

/// Maximum nesting of TriggerEvent / export / state-handler calls.
pub const MAX_TRIGGER_DEPTH: usize = 32;
const EMPTY_ARGS: [u8; 3] = [6, 0, 0];

/// Internal reliable events the server runtime sends to clients so the client
/// runtime mirrors resource lifecycle on the server. Handled by the client
/// runtime itself and never delivered to scripts.
pub const RESOURCE_EVENT_START: &str = "vice:resource:start";
pub const RESOURCE_EVENT_STOP: &str = "vice:resource:stop";
pub const RESOURCE_EVENT_RESTART: &str = "vice:resource:restart";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceAction {
    Start,
    Stop,
    Restart,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventTarget {
    All,
    Player(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateTarget {
    All,
    Player(u16),
}

/// Side effects produced by scripts; the host turns these into UDP messages or logs.
#[derive(Clone, Debug, PartialEq)]
pub enum Outbound {
    Log(String),
    ClientEvent { target: EventTarget, name: String, payload: Vec<u8> },
    State { bag: u8, owner: u16, key: String, value: Vec<u8>, delete: bool, to: StateTarget },
    /// Wraps a full state replay sent to one player (STATE_SYNC start/end frames).
    StateSyncBegin { to: StateTarget },
    StateSyncEnd { to: StateTarget },
    DropPlayer { id: u16, reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResourceStatus {
    Started,
    Stopped,
    Error(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResourceSummary {
    pub name: String,
    pub manifest: Option<Manifest>,
    pub status: ResourceStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HandlerRef {
    resource: String,
    index: usize,
}

#[derive(Clone, Debug)]
struct StateChangeHandler {
    resource: String,
    index: usize,
    key_filter: Option<String>,
    bag_filter: Option<String>,
}

#[derive(Clone, Debug)]
struct Timer {
    id: u64,
    resource: String,
    index: usize,
    interval_ms: Option<u64>,
    due_ms: u64,
}

struct Resource {
    manifest: Manifest,
    lua: Rc<Lua>,
    handlers: Vec<RegistryKey>,
}

struct Core {
    resources_dir: PathBuf,
    resources: BTreeMap<String, Resource>,
    failed: BTreeMap<String, String>,
    /// event name -> registered handlers (local and net events alike)
    handlers: HashMap<String, Vec<HandlerRef>>,
    /// event name -> resources that called RegisterNetEvent (client -> server allowed)
    net_events: HashMap<String, BTreeSet<String>>,
    /// resource name -> export name -> function
    exports: HashMap<String, HashMap<String, HandlerRef>>,
    state_handlers: Vec<StateChangeHandler>,
    timers: Vec<Timer>,
    next_timer_id: u64,
    players: BTreeMap<u16, String>,
    global_state: BTreeMap<String, Value>,
    player_state: BTreeMap<u16, BTreeMap<String, Value>>,
    outbox: Vec<Outbound>,
    /// Start/Stop/Restart requests made by scripts; applied at the next tick so a
    /// script can stop or restart the resource it is currently running in.
    pending_resource_actions: Vec<(ResourceAction, String)>,
    now_ms: u64,
    depth: usize,
    quiet: bool,
}

impl Core {
    fn log(&mut self, msg: impl Into<String>) {
        self.outbox.push(Outbound::Log(msg.into()));
    }
}

/// Cheap handle to the runtime. `Runtime` is `!Send` and must stay on one thread.
#[derive(Clone)]
pub struct Runtime {
    core: Rc<RefCell<Core>>,
}

pub fn valid_resource_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

impl Runtime {
    pub fn new(resources_dir: impl Into<PathBuf>) -> Self {
        Self {
            core: Rc::new(RefCell::new(Core {
                resources_dir: resources_dir.into(),
                resources: BTreeMap::new(),
                failed: BTreeMap::new(),
                handlers: HashMap::new(),
                net_events: HashMap::new(),
                exports: HashMap::new(),
                state_handlers: Vec::new(),
                timers: Vec::new(),
                next_timer_id: 1,
                players: BTreeMap::new(),
                global_state: BTreeMap::new(),
                player_state: BTreeMap::new(),
                outbox: Vec::new(),
                pending_resource_actions: Vec::new(),
                now_ms: 0,
                depth: 0,
                quiet: false,
            })),
        }
    }

    pub fn set_quiet(&self, quiet: bool) {
        self.core.borrow_mut().quiet = quiet;
    }

    pub fn resources_dir(&self) -> PathBuf {
        self.core.borrow().resources_dir.clone()
    }

    /// Starts every resource folder found in the resources directory (sorted by name).
    /// Individual failures are reported as log lines and do not stop the rest.
    pub fn load_all(&self) -> Vec<ResourceSummary> {
        let dir = self.resources_dir();
        let mut names: Vec<String> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                if !e.path().is_dir() {
                    continue;
                }
                let Some(n) = e.file_name().into_string().ok() else { continue };
                if manifest::manifest_path(&e.path()).is_some() {
                    names.push(n);
                }
            }
        }
        names.sort();
        for n in names {
            if let Err(e) = self.start_resource(&n) {
                self.log(format!("[vice-resources] resource '{n}' failed: {e}"));
            }
        }
        self.list()
    }

    pub fn start_resource(&self, name: &str) -> Result<(), String> {
        self.start_with_dependencies(name, &[])
    }

    fn start_with_dependencies(&self, name: &str, ancestors: &[String]) -> Result<(), String> {
        if ancestors.iter().any(|ancestor| ancestor == name) {
            return Err(format!("cyclic resource dependency involving '{name}'"));
        }
        if !valid_resource_name(name) {
            return Err(format!("invalid resource name '{name}'"));
        }
        let dir = self.resources_dir().join(name);
        {
            let c = self.core.borrow();
            if c.resources.contains_key(name) {
                return Ok(());
            }
            if !dir.is_dir() {
                return Err(format!("resource '{name}' not found in {}", c.resources_dir.display()));
            }
        }
        let manifest = match manifest::load(&dir) {
            Ok(m) => m,
            Err(e) => {
                self.record_failure(name, e.clone());
                return Err(e);
            }
        };
        let mut chain = ancestors.to_vec();
        chain.push(name.to_string());
        for dep in &manifest.dependencies {
            if let Err(e) = self.start_with_dependencies(dep, &chain) {
                let msg = format!("dependency '{dep}' failed: {e}");
                self.record_failure(name, msg.clone());
                return Err(msg);
            }
        }
        let core = Rc::clone(&self.core);
        let lua = match new_lua() {
            Ok(l) => Rc::new(l),
            Err(e) => {
                self.record_failure(name, e.clone());
                return Err(e);
            }
        };
        if let Err(e) = install_api(&lua, &core, name) {
            let msg = format!("api setup: {e}");
            self.record_failure(name, msg.clone());
            return Err(msg);
        }
        {
            let mut c = core.borrow_mut();
            c.resources.insert(
                name.to_string(),
                Resource { manifest: manifest.clone(), lua: Rc::clone(&lua), handlers: Vec::new() },
            );
            c.failed.remove(name);
        }
        let result = (|| -> Result<(), String> {
            let mut files = manifest.resolve_scripts(&dir, ScriptSet::Shared)?;
            files.extend(manifest.resolve_scripts(&dir, ScriptSet::Server)?);
            let mut javascript = None;
            for f in files {
                if f.extension().and_then(|e| e.to_str()) == Some("js") {
                    if javascript.is_none() { javascript = Some(crate::javascript::JavaScriptRuntime::new(true)?); }
                    let code = std::fs::read_to_string(&f).map_err(|e| format!("{}: {e}", f.display()))?;
                    javascript.as_ref().unwrap().run(&lua, &code)?;
                } else {
                    run_script(&lua, &dir, &f)?;
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            purge_resource(&core, name);
            let msg = format!("failed to start: {e}");
            self.record_failure(name, msg.clone());
            return Err(msg);
        }
        if !self.core.borrow().quiet {
            self.log(format!("[{name}] started"));
        }
        push_resource_event(&self.core, EventTarget::All, RESOURCE_EVENT_START, name);
        let args = codec::encode_args_values(&[Value::Str(name.to_string())]).unwrap_or_default();
        trigger_event(&self.core, "onResourceStart", &args, 0);
        Ok(())
    }

    pub fn stop_resource(&self, name: &str) {
        let live = self.core.borrow().resources.contains_key(name);
        if !live {
            return;
        }
        let args = codec::encode_args_values(&[Value::Str(name.to_string())]).unwrap_or_default();
        trigger_event(&self.core, "onResourceStop", &args, 0);
        purge_resource(&self.core, name);
        if !self.core.borrow().quiet {
            self.log(format!("[{name}] stopped"));
        }
        push_resource_event(&self.core, EventTarget::All, RESOURCE_EVENT_STOP, name);
    }

    pub fn restart_resource(&self, name: &str) -> Result<(), String> {
        self.stop_resource(name);
        self.start_resource(name)
    }

    pub fn list(&self) -> Vec<ResourceSummary> {
        let c = self.core.borrow();
        let mut names: BTreeSet<String> = c.resources.keys().cloned().collect();
        names.extend(c.failed.keys().cloned());
        if let Ok(rd) = std::fs::read_dir(&c.resources_dir) {
            for e in rd.flatten() {
                if e.path().is_dir() && manifest::manifest_path(&e.path()).is_some() {
                    if let Some(n) = e.file_name().into_string().ok() {
                        names.insert(n);
                    }
                }
            }
        }
        names
            .into_iter()
            .map(|name| {
                if let Some(r) = c.resources.get(&name) {
                    ResourceSummary { name, manifest: Some(r.manifest.clone()), status: ResourceStatus::Started }
                } else if let Some(err) = c.failed.get(&name) {
                    ResourceSummary {
                        name: name.clone(),
                        manifest: manifest::load(&c.resources_dir.join(&name)).ok(),
                        status: ResourceStatus::Error(err.clone()),
                    }
                } else {
                    let m = manifest::load(&c.resources_dir.join(&name));
                    match m {
                        Ok(m) => ResourceSummary { name, manifest: Some(m), status: ResourceStatus::Stopped },
                        Err(e) => ResourceSummary { name, manifest: None, status: ResourceStatus::Error(e) },
                    }
                }
            })
            .collect()
    }

    fn record_failure(&self, name: &str, msg: String) {
        let mut c = self.core.borrow_mut();
        c.failed.insert(name.to_string(), msg.clone());
        if !c.quiet {
            c.log(format!("[{name}] {msg}"));
        }
    }

    pub(crate) fn log(&self, msg: String) {
        self.core.borrow_mut().log(msg);
    }

    pub fn drain_outbox(&self) -> Vec<Outbound> {
        std::mem::take(&mut self.core.borrow_mut().outbox)
    }

    pub fn player_joined(&self, id: u16, name: &str) {
        let not_started: Vec<String> = self
            .list()
            .into_iter()
            .filter(|r| r.status != ResourceStatus::Started)
            .map(|r| r.name)
            .collect();
        {
            let mut c = self.core.borrow_mut();
            c.players.insert(id, name.to_string());
            push_state_replay(&mut c, StateTarget::Player(id));
            // Mirror resources that are stopped on the server onto the new client.
            for rname in not_started {
                push_resource_event_to(&mut c, EventTarget::Player(id), RESOURCE_EVENT_STOP, &rname);
            }
        }
        let args = codec::encode_args_values(&[Value::Str(name.to_string())]).unwrap_or_default();
        trigger_event(&self.core, "playerJoining", &args, id);
    }

    /// Replays every statebag entry (global and all player bags) to one player,
    /// framed by STATE_SYNC start/end so the client can drop stale keys.
    pub fn resync_state(&self, player: u16) {
        let mut c = self.core.borrow_mut();
        if !c.players.contains_key(&player) {
            return;
        }
        c.outbox.push(Outbound::StateSyncBegin { to: StateTarget::Player(player) });
        push_state_replay(&mut c, StateTarget::Player(player));
        c.outbox.push(Outbound::StateSyncEnd { to: StateTarget::Player(player) });
    }

    pub fn player_left(&self, id: u16, reason: &str) {
        let existed = self.core.borrow_mut().players.remove(&id).is_some();
        if !existed {
            return;
        }
        let args = codec::encode_args_values(&[Value::Str(reason.to_string())]).unwrap_or_default();
        trigger_event(&self.core, "playerDropped", &args, id);
        let removed: Vec<String> = {
            let mut c = self.core.borrow_mut();
            match c.player_state.remove(&id) {
                Some(map) => {
                    let keys: Vec<String> = map.keys().cloned().collect();
                    for k in &keys {
                        c.outbox.push(Outbound::State {
                            bag: proto::bags::PLAYER,
                            owner: id,
                            key: k.clone(),
                            value: Vec::new(),
                            delete: true,
                            to: StateTarget::All,
                        });
                    }
                    keys
                }
                None => Vec::new(),
            }
        };
        let bag_name = format!("player:{id}");
        for k in removed {
            fire_state_change(&self.core, &bag_name, &k, Value::Nil);
        }
    }

    pub fn client_event(&self, player: u16, name: &str, payload: Vec<u8>) {
        let allowed = {
            let c = self.core.borrow();
            c.players.contains_key(&player) && c.net_events.get(name).map_or(false, |s| !s.is_empty())
        };
        if !allowed {
            return;
        }
        if codec::decode_args_value(&payload).is_err() {
            self.log(format!("dropped malformed event '{name}' from player #{player}"));
            return;
        }
        trigger_event(&self.core, name, &payload, player);
    }

    /// Applies a statebag write sent by `player` for their own player bag:
    /// updates the runtime state, fires state-change handlers and replicates
    /// the change to every client. No-op writes are ignored.
    pub fn client_state(&self, player: u16, key: &str, value: &[u8], delete: bool) {
        if key.is_empty() || key.len() > proto::MAX_STATE_KEY {
            return;
        }
        let neutral = if delete {
            Value::Nil
        } else {
            match codec::decode_state_value(value) {
                Ok(v) => v,
                Err(e) => {
                    self.log(format!("dropped bad state '{key}' from player #{player}: {e}"));
                    return;
                }
            }
        };
        let bytes = if delete { Vec::new() } else { value.to_vec() };
        {
            let mut c = self.core.borrow_mut();
            if !c.players.contains_key(&player) {
                return;
            }
            match (delete, c.player_state.get(&player).and_then(|m| m.get(key))) {
                (true, None) => return,
                (false, Some(old)) if *old == neutral => return,
                _ => {}
            }
            let mut empty = false;
            {
                let map = c.player_state.entry(player).or_default();
                if delete {
                    map.remove(key);
                    empty = map.is_empty();
                } else {
                    map.insert(key.to_string(), neutral.clone());
                }
            }
            if empty {
                c.player_state.remove(&player);
            }
            c.outbox.push(Outbound::State {
                bag: proto::bags::PLAYER,
                owner: player,
                key: key.to_string(),
                value: bytes,
                delete,
                to: StateTarget::All,
            });
        }
        let bag_name = format!("player:{player}");
        fire_state_change(&self.core, &bag_name, key, neutral);
    }

    pub fn tick(&self, now_ms: u64) {
        self.core.borrow_mut().now_ms = now_ms;
        loop {
            let next = {
                let mut c = self.core.borrow_mut();
                if c.pending_resource_actions.is_empty() {
                    None
                } else {
                    Some(c.pending_resource_actions.remove(0))
                }
            };
            let Some((action, name)) = next else { break };
            match action {
                ResourceAction::Start => {
                    if let Err(e) = self.start_resource(&name) {
                        self.log(format!("[{name}] start failed: {e}"));
                    }
                }
                ResourceAction::Stop => self.stop_resource(&name),
                ResourceAction::Restart => {
                    if let Err(e) = self.restart_resource(&name) {
                        self.log(format!("[{name}] restart failed: {e}"));
                    }
                }
            }
        }
        loop {
            let due = {
                let c = self.core.borrow();
                c.timers.iter().filter(|t| t.due_ms <= now_ms).min_by_key(|t| t.due_ms).map(|t| (t.id, t.resource.clone(), t.index))
            };
            let Some((id, resource, index)) = due else { break };
            {
                let mut c = self.core.borrow_mut();
                if let Some(pos) = c.timers.iter().position(|t| t.id == id) {
                    let t = c.timers.remove(pos);
                    if let Some(iv) = t.interval_ms {
                        c.timers.push(Timer { due_ms: now_ms.saturating_add(iv.max(1)), ..t });
                    }
                }
            }
            let h = HandlerRef { resource, index };
            run_handlers(&self.core, "timer", &[h], &EMPTY_ARGS, 0);
        }
    }

    /// Current server script time (what `GetGameTimer()` returns).
    pub fn now_ms(&self) -> u64 {
        self.core.borrow().now_ms
    }
}

fn valid_event_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= proto::MAX_EVENT_NAME
}

fn push_resource_event(core: &Rc<RefCell<Core>>, target: EventTarget, event: &str, name: &str) {
    push_resource_event_to(&mut core.borrow_mut(), target, event, name);
}

fn push_resource_event_to(c: &mut Core, target: EventTarget, event: &str, name: &str) {
    let payload = codec::encode_args_values(&[Value::Str(name.to_string())]).unwrap_or_default();
    c.outbox.push(Outbound::ClientEvent { target, name: event.to_string(), payload });
}

fn push_state_replay(c: &mut Core, to: StateTarget) {
    for (k, v) in &c.global_state {
        if let Ok(bytes) = codec::encode_state_value(v) {
            c.outbox.push(Outbound::State {
                bag: proto::bags::GLOBAL,
                owner: 0,
                key: k.clone(),
                value: bytes,
                delete: false,
                to,
            });
        }
    }
    for (owner, map) in &c.player_state {
        for (k, v) in map {
            if let Ok(bytes) = codec::encode_state_value(v) {
                c.outbox.push(Outbound::State {
                    bag: proto::bags::PLAYER,
                    owner: *owner,
                    key: k.clone(),
                    value: bytes,
                    delete: false,
                    to,
                });
            }
        }
    }
}

fn new_lua() -> Result<Lua, String> {
    let libs = StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8 | StdLib::COROUTINE;
    let lua = Lua::new_with(libs, LuaOptions::new()).map_err(|e| format!("lua init: {e}"))?;
    for name in ["dofile", "loadfile"] {
        let _ = lua.globals().set(name, LuaValue::Nil);
    }
    Ok(lua)
}

fn run_script(lua: &Lua, dir: &Path, path: &Path) -> Result<(), String> {
    let code = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let rel = path.strip_prefix(dir).unwrap_or(path).to_string_lossy().replace('\\', "/");
    lua.load(&code).set_name(format!("@{rel}")).exec().map_err(|e| format!("{rel}: {e}"))
}

fn purge_resource(core: &Rc<RefCell<Core>>, name: &str) {
    let mut c = core.borrow_mut();
    c.resources.remove(name);
    for list in c.handlers.values_mut() {
        list.retain(|h| h.resource != name);
    }
    c.handlers.retain(|_, v| !v.is_empty());
    for set in c.net_events.values_mut() {
        set.remove(name);
    }
    c.net_events.retain(|_, v| !v.is_empty());
    c.exports.remove(name);
    c.state_handlers.retain(|h| h.resource != name);
    c.timers.retain(|t| t.resource != name);
}

fn invoke_lua_function(lua: &Lua, func: &Function, args_payload: &[u8], source: u16) -> Result<(), String> {
    let vals = codec::decode_args(lua, args_payload).map_err(|e| format!("bad event args: {e}"))?;
    lua.globals().set("source", source as i64).map_err(|e| e.to_string())?;
    func.call::<()>(Variadic::from_iter(vals)).map_err(|e| format!("lua error: {e}"))
}

fn invoke_handler(core: &Rc<RefCell<Core>>, h: &HandlerRef, args_payload: &[u8], source: u16) {
    let fetched = {
        let c = core.borrow();
        let Some(res) = c.resources.get(&h.resource) else { return };
        let Some(key) = res.handlers.get(h.index) else { return };
        let Ok(func) = res.lua.registry_value::<Function>(key) else { return };
        (res.lua.clone(), func, h.resource.clone())
    };
    let (lua, func, name) = fetched;
    if let Err(e) = invoke_lua_function(&lua, &func, args_payload, source) {
        core.borrow_mut().log(format!("[{name}] {e}"));
    }
}

fn run_handlers(
    core: &Rc<RefCell<Core>>,
    what: &str,
    list: &[HandlerRef],
    args_payload: &[u8],
    source: u16,
) {
    let entered = {
        let mut c = core.borrow_mut();
        if c.depth >= MAX_TRIGGER_DEPTH {
            c.log(format!("'{what}' nested deeper than {MAX_TRIGGER_DEPTH}; dropped"));
            false
        } else {
            c.depth += 1;
            true
        }
    };
    if !entered {
        return;
    }
    for h in list {
        invoke_handler(core, h, args_payload, source);
    }
    core.borrow_mut().depth -= 1;
}

fn trigger_event(core: &Rc<RefCell<Core>>, event: &str, args_payload: &[u8], source: u16) {
    let list = core.borrow().handlers.get(event).cloned().unwrap_or_default();
    if list.is_empty() {
        return;
    }
    run_handlers(core, event, &list, args_payload, source);
}

fn call_export(core: &Rc<RefCell<Core>>, target: &str, name: &str, args_payload: &[u8]) -> Result<Value, String> {
    let (lua, func) = {
        let mut c = core.borrow_mut();
        if c.depth >= MAX_TRIGGER_DEPTH {
            return Err(format!("export call nested deeper than {MAX_TRIGGER_DEPTH}"));
        }
        let h = c
            .exports
            .get(target)
            .and_then(|m| m.get(name))
            .cloned()
            .ok_or_else(|| format!("no export '{name}' in resource '{target}'"))?;
        let (lua, func) = {
            let res = c.resources.get(&h.resource).ok_or_else(|| format!("resource '{target}' is not running"))?;
            let key = res.handlers.get(h.index).ok_or_else(|| "stale export".to_string())?;
            let func = res.lua.registry_value::<Function>(key).map_err(|e| e.to_string())?;
            (res.lua.clone(), func)
        };
        c.depth += 1;
        (lua, func)
    };
    let vals = match codec::decode_args(&lua, args_payload) {
        Ok(v) => v,
        Err(e) => {
            core.borrow_mut().depth -= 1;
            return Err(e);
        }
    };
    let result = func.call::<LuaValue>(Variadic::from_iter(vals));
    core.borrow_mut().depth -= 1;
    let ret = result.map_err(|e| format!("export '{target}:{name}' failed: {e}"))?;
    codec::from_lua(&ret)
}

fn fire_state_change(core: &Rc<RefCell<Core>>, bag_name: &str, key: &str, value: Value) {
    let matching: Vec<HandlerRef> = {
        let c = core.borrow();
        c.state_handlers
            .iter()
            .filter(|h| {
                h.key_filter.as_deref().map_or(true, |f| f == key) && h.bag_filter.as_deref().map_or(true, |f| f == bag_name)
            })
            .map(|h| HandlerRef { resource: h.resource.clone(), index: h.index })
            .collect()
    };
    if matching.is_empty() {
        return;
    }
    let args = match codec::encode_args_values(&[
        Value::Str(bag_name.to_string()),
        Value::Str(key.to_string()),
        value,
        Value::Int(0),
        Value::Bool(true),
    ]) {
        Ok(a) => a,
        Err(e) => {
            core.borrow_mut().log(format!("state change args: {e}"));
            return;
        }
    };
    run_handlers(core, "stateBagChange", &matching, &args, 0);
}

fn store_handler(lua: &Lua, core: &Rc<RefCell<Core>>, resource: &str, func: &Function) -> mlua::Result<usize> {
    let key = lua.create_registry_value(func.clone())?;
    let mut c = core.borrow_mut();
    let res = c
        .resources
        .get_mut(resource)
        .ok_or_else(|| mlua::Error::RuntimeError(format!("resource '{resource}' is not running")))?;
    res.handlers.push(key);
    Ok(res.handlers.len() - 1)
}

fn parse_player_id(v: &LuaValue) -> Option<u16> {
    match v {
        LuaValue::Integer(i) if (0..=u16::MAX as i64).contains(i) => Some(*i as u16),
        LuaValue::String(s) => s.to_string_lossy().trim().parse::<u16>().ok(),
        _ => None,
    }
}

fn lua_err(msg: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(msg.into())
}

#[derive(Clone, Copy)]
enum StateBagRef {
    Global,
    Player(u16),
}

fn encode_state_input(value: &LuaValue) -> mlua::Result<(Vec<u8>, Value, bool)> {
    if matches!(value, LuaValue::Nil) {
        return Ok((Vec::new(), Value::Nil, true));
    }
    let neutral = codec::from_lua(value).map_err(lua_err)?;
    let bytes = codec::encode_state_value(&neutral).map_err(lua_err)?;
    Ok((bytes, neutral, false))
}

fn make_state_proxy(lua: &Lua, core: &Rc<RefCell<Core>>, what: StateBagRef) -> mlua::Result<Table> {
    let proxy = lua.create_table()?;
    let meta = lua.create_table()?;
    {
        let core = Rc::clone(&core);
        meta.set(
            "__index",
            lua.create_function(move |lua, (_t, key): (Table, String)| -> mlua::Result<LuaValue> {
                let found = {
                    let c = core.borrow();
                    match what {
                        StateBagRef::Global => c.global_state.get(&key).cloned(),
                        StateBagRef::Player(id) => c.player_state.get(&id).and_then(|m| m.get(&key)).cloned(),
                    }
                };
                match found {
                    Some(v) => codec::to_lua(lua, &v).map_err(lua_err),
                    None => Ok(LuaValue::Nil),
                }
            })?,
        )?;
    }
    {
        let core = Rc::clone(&core);
        meta.set(
            "__newindex",
            lua.create_function(move |_lua, (_t, key, value): (Table, String, LuaValue)| -> mlua::Result<()> {
                if key.is_empty() || key.len() > proto::MAX_STATE_KEY {
                    return Err(lua_err(format!("state key must be 1..{} bytes", proto::MAX_STATE_KEY)));
                }
                let (bytes, neutral, delete) = encode_state_input(&value)?;
                let bag_name = match what {
                    StateBagRef::Global => {
                        let mut c = core.borrow_mut();
                        if delete {
                            c.global_state.remove(&key);
                        } else {
                            c.global_state.insert(key.clone(), neutral.clone());
                        }
                        c.outbox.push(Outbound::State {
                            bag: proto::bags::GLOBAL,
                            owner: 0,
                            key: key.clone(),
                            value: bytes,
                            delete,
                            to: StateTarget::All,
                        });
                        "global".to_string()
                    }
                    StateBagRef::Player(id) => {
                        let mut c = core.borrow_mut();
                        let mut empty = false;
                        {
                            let map = c.player_state.entry(id).or_default();
                            if delete {
                                map.remove(&key);
                                empty = map.is_empty();
                            } else {
                                map.insert(key.clone(), neutral.clone());
                            }
                        }
                        if empty {
                            c.player_state.remove(&id);
                        }
                        c.outbox.push(Outbound::State {
                            bag: proto::bags::PLAYER,
                            owner: id,
                            key: key.clone(),
                            value: bytes,
                            delete,
                            to: StateTarget::All,
                        });
                        format!("player:{id}")
                    }
                };
                fire_state_change(&core, &bag_name, &key, neutral);
                Ok(())
            })?,
        )?;
    }
    let _ = proxy.set_metatable(Some(meta));
    Ok(proxy)
}

fn install_api(lua: &Lua, core: &Rc<RefCell<Core>>, resource: &str) -> mlua::Result<()> {
    let globals = lua.globals();
    let core_root = Rc::clone(core);

    // print -> log line prefixed with the resource name
    {
        let core = Rc::clone(&core_root);
        let res = resource.to_string();
        globals.set(
            "print",
            lua.create_function(move |lua, args: Variadic<LuaValue>| -> mlua::Result<()> {
                let tostring: Option<Function> = lua.globals().get("tostring").ok();
                let mut parts = Vec::with_capacity(args.len());
                for a in args {
                    let s = match &a {
                        LuaValue::String(s) => s.to_string_lossy().to_string(),
                        other => tostring
                            .as_ref()
                            .and_then(|f| f.call::<String>(other.clone()).ok())
                            .unwrap_or_else(|| format!("<{}>", other.type_name())),
                    };
                    parts.push(s);
                }
                core.borrow_mut().log(format!("[{res}] {}", parts.join("\t")));
                Ok(())
            })?,
        )?;
    }

    // RegisterNetEvent(name [, handler])
    {
        let core = Rc::clone(&core_root);
        let res = resource.to_string();
        globals.set(
            "RegisterNetEvent",
            lua.create_function(move |lua, (name, handler): (String, Option<Function>)| -> mlua::Result<()> {
                if !valid_event_name(&name) {
                    return Err(lua_err(format!("event name must be 1..{} bytes", proto::MAX_EVENT_NAME)));
                }
                if let Some(f) = handler {
                    let index = store_handler(lua, &core, &res, &f)?;
                    let mut c = core.borrow_mut();
                    c.handlers.entry(name.clone()).or_default().push(HandlerRef { resource: res.clone(), index });
                    c.net_events.entry(name).or_default().insert(res.clone());
                } else {
                    core.borrow_mut().net_events.entry(name).or_default().insert(res.clone());
                }
                Ok(())
            })?,
        )?;
    }

    // AddEventHandler(name, handler)
    {
        let core = Rc::clone(&core_root);
        let res = resource.to_string();
        globals.set(
            "AddEventHandler",
            lua.create_function(move |lua, (name, handler): (String, Function)| -> mlua::Result<()> {
                if !valid_event_name(&name) {
                    return Err(lua_err(format!("event name must be 1..{} bytes", proto::MAX_EVENT_NAME)));
                }
                let index = store_handler(lua, &core, &res, &handler)?;
                core.borrow_mut().handlers.entry(name).or_default().push(HandlerRef { resource: res.clone(), index });
                Ok(())
            })?,
        )?;
    }

    // TriggerEvent(name, ...)
    {
        let core = Rc::clone(&core_root);
        globals.set(
            "TriggerEvent",
            lua.create_function(move |_, (name, args): (String, Variadic<LuaValue>)| -> mlua::Result<()> {
                if !valid_event_name(&name) {
                    return Err(lua_err(format!("event name must be 1..{} bytes", proto::MAX_EVENT_NAME)));
                }
                let payload = codec::encode_args(&args).map_err(lua_err)?;
                trigger_event(&core, &name, &payload, 0);
                Ok(())
            })?,
        )?;
    }

    // TriggerClientEvent(name, target, ...)
    {
        let core = Rc::clone(&core_root);
        globals.set(
            "TriggerClientEvent",
            lua.create_function(move |_, (name, target, args): (String, LuaValue, Variadic<LuaValue>)| -> mlua::Result<()> {
                if !valid_event_name(&name) {
                    return Err(lua_err(format!("event name must be 1..{} bytes", proto::MAX_EVENT_NAME)));
                }
                let target = match target {
                    LuaValue::Integer(-1) => EventTarget::All,
                    LuaValue::Integer(i) if (0..=u16::MAX as i64).contains(&i) => EventTarget::Player(i as u16),
                    _ => return Err(lua_err("target must be -1 (all) or a player id")),
                };
                let payload = codec::encode_args(&args).map_err(lua_err)?;
                core.borrow_mut().outbox.push(Outbound::ClientEvent { target, name, payload });
                Ok(())
            })?,
        )?;
    }

    // exports('name', fn) and exports.resource:name(...)
    {
        let exports_tbl = lua.create_table()?;
        exports_tbl.raw_set("__vn_exports_table", true)?;
        let meta = lua.create_table()?;

        // registration function: exports(name, fn)
        meta.raw_set(
            "__call",
            lua.create_function({
                let core = Rc::clone(&core_root);
                let res = resource.to_string();
                move |lua, (_t, name, func): (Table, String, Function)| -> mlua::Result<()> {
                    if name.is_empty() || name.len() > 64 {
                        return Err(lua_err("export name must be 1..64 bytes"));
                    }
                    let index = store_handler(lua, &core, &res, &func)?;
                    core.borrow_mut()
                        .exports
                        .entry(res.clone())
                        .or_default()
                        .insert(name, HandlerRef { resource: res.clone(), index });
                    Ok(())
                }
            })?,
        )?;

        // exports.something
        let core_idx = Rc::clone(&core_root);
        let res_idx = resource.to_string();
        meta.set(
            "__index",
            lua.create_function(move |lua, (_t, key): (Table, String)| -> mlua::Result<LuaValue> {
                let is_resource = core_idx.borrow().resources.contains_key(&key);
                if is_resource {
                    let proxy = lua.create_table()?;
                    proxy.raw_set("__vn_export_proxy", true)?;
                    let pm = lua.create_table()?;
                    let core_fn = Rc::clone(&core_idx);
                    let target = key.clone();
                    pm.set(
                        "__index",
                        lua.create_function(move |lua, (_p, name): (Table, String)| -> mlua::Result<LuaValue> {
                            let core = Rc::clone(&core_fn);
                            let target = target.clone();
                            Ok(LuaValue::Function(lua.create_function(
                                move |lua, args: Variadic<LuaValue>| -> mlua::Result<LuaValue> {
                                    let vals = strip_export_proxy(args);
                                    let payload = codec::encode_args(&vals).map_err(lua_err)?;
                                    let out = call_export(&core, &target, &name, &payload).map_err(lua_err)?;
                                    codec::to_lua(lua, &out).map_err(lua_err)
                                },
                            )?))
                        })?,
                    )?;
                    let _ = proxy.set_metatable(Some(pm));
                    Ok(LuaValue::Table(proxy))
                } else {
                    // own export called as exports:name(...) / exports.name(...)
                    let core = Rc::clone(&core_idx);
                    let target = res_idx.clone();
                    let name = key;
                    Ok(LuaValue::Function(lua.create_function(
                        move |lua, args: Variadic<LuaValue>| -> mlua::Result<LuaValue> {
                            let mut vals: Vec<LuaValue> = args.into_iter().collect();
                            if let Some(LuaValue::Table(t)) = vals.first() {
                                if t.raw_get::<Option<bool>>("__vn_exports_table").ok().flatten().unwrap_or(false) {
                                    vals.remove(0);
                                }
                            }
                            let payload = codec::encode_args(&vals).map_err(lua_err)?;
                            let out = call_export(&core, &target, &name, &payload).map_err(lua_err)?;
                            codec::to_lua(lua, &out).map_err(lua_err)
                        },
                    )?))
                }
            })?,
        )?;
        let _ = exports_tbl.set_metatable(Some(meta));
        globals.set("exports", exports_tbl)?;
    }

    // GetCurrentResourceName / IsDuplicityVersion / GetGameTimer
    {
        let res = resource.to_string();
        globals.set("GetCurrentResourceName", lua.create_function(move |_, _: ()| Ok(res.clone()))?)?;
        globals.set("IsDuplicityVersion", lua.create_function(|_, _: ()| Ok(true))?)?;
        let core = Rc::clone(&core_root);
        globals.set(
            "GetGameTimer",
            lua.create_function(move |_, _: ()| Ok(core.borrow().now_ms as i64))?,
        )?;
    }

    // GetResourceState / GetResourcePath
    {
        let core = Rc::clone(&core_root);
        globals.set(
            "GetResourceState",
            lua.create_function(move |_, name: String| -> mlua::Result<String> {
                let c = core.borrow();
                Ok(if c.resources.contains_key(&name) {
                    "started".into()
                } else if c.failed.contains_key(&name) {
                    "stopped".into()
                } else if c.resources_dir.join(&name).is_dir() {
                    "stopped".into()
                } else {
                    "missing".into()
                })
            })?,
        )?;
        let core = Rc::clone(&core_root);
        let this = resource.to_string();
        globals.set(
            "GetResourcePath",
            lua.create_function(move |_, name: Option<String>| -> mlua::Result<String> {
                let name = name.unwrap_or_else(|| this.clone());
                Ok(core.borrow().resources_dir.join(name).to_string_lossy().into_owned())
            })?,
        )?;
        // StartResource / StopResource / RestartResource: queued and applied by
        // the runtime tick, so a script may stop or restart itself.
        for (lua_name, action) in [
            ("StartResource", ResourceAction::Start),
            ("StopResource", ResourceAction::Stop),
            ("RestartResource", ResourceAction::Restart),
        ] {
            let core = Rc::clone(&core_root);
            globals.set(
                lua_name,
                lua.create_function(move |_, name: String| -> mlua::Result<bool> {
                    if !valid_resource_name(&name) {
                        return Ok(false);
                    }
                    core.borrow_mut().pending_resource_actions.push((action, name));
                    Ok(true)
                })?,
            )?;
        }
        let core = Rc::clone(&core_root);
        globals.set(
            "GetResources",
            lua.create_function(move |lua, _: ()| -> mlua::Result<Table> {
                let c = core.borrow();
                let t = lua.create_table()?;
                for (i, name) in c.resources.keys().enumerate() {
                    t.raw_set(i as i64 + 1, name.clone())?;
                }
                Ok(t)
            })?,
        )?;
    }

    // Players
    {
        let core = Rc::clone(&core_root);
        globals.set(
            "GetPlayers",
            lua.create_function(move |lua, _: ()| -> mlua::Result<Table> {
                let t = lua.create_table()?;
                for (i, id) in core.borrow().players.keys().enumerate() {
                    t.raw_set(i as i64 + 1, id.to_string())?;
                }
                Ok(t)
            })?,
        )?;
        let core = Rc::clone(&core_root);
        globals.set(
            "GetPlayerName",
            lua.create_function(move |_, id: LuaValue| -> mlua::Result<Option<String>> {
                Ok(parse_player_id(&id).and_then(|id| core.borrow().players.get(&id).cloned()))
            })?,
        )?;
        let core = Rc::clone(&core_root);
        globals.set(
            "DropPlayer",
            lua.create_function(move |_, (id, reason): (LuaValue, Option<String>)| -> mlua::Result<()> {
                let id = parse_player_id(&id).ok_or_else(|| lua_err("invalid player id"))?;
                core.borrow_mut().outbox.push(Outbound::DropPlayer { id, reason: reason.unwrap_or_default() });
                Ok(())
            })?,
        )?;
        globals.set(
            "Player",
            lua.create_function({
                let core = Rc::clone(&core_root);
                move |lua, id: LuaValue| -> mlua::Result<Table> {
                    let id = parse_player_id(&id).ok_or_else(|| lua_err("invalid player id"))?;
                    let t = lua.create_table()?;
                    t.raw_set("source", id as i64)?;
                    t.raw_set("state", make_state_proxy(lua, &core, StateBagRef::Player(id))?)?;
                    Ok(t)
                }
            })?,
        )?;
    }

    // GlobalState
    globals.set("GlobalState", make_state_proxy(lua, core, StateBagRef::Global)?)?;

    // AddStateBagChangeHandler(keyFilter, bagFilter, cb)
    {
        let core = Rc::clone(&core_root);
        let res = resource.to_string();
        globals.set(
            "AddStateBagChangeHandler",
            lua.create_function(
                move |lua, (key_filter, bag_filter, cb): (Option<String>, Option<String>, Function)| -> mlua::Result<()> {
                    let norm = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty() && s != "*");
                    let key_filter = norm(key_filter);
                    let bag_filter = norm(bag_filter);
                    let index = store_handler(lua, &core, &res, &cb)?;
                    core.borrow_mut().state_handlers.push(StateChangeHandler {
                        resource: res.clone(),
                        index,
                        key_filter,
                        bag_filter,
                    });
                    Ok(())
                },
            )?,
        )?;
    }

    // Resource files
    {
        let core = Rc::clone(&core_root);
        globals.set(
            "LoadResourceFile",
            lua.create_function(move |lua, (res, file): (String, String)| -> mlua::Result<LuaValue> {
                let base = core.borrow().resources_dir.join(&res);
                let path = manifest::safe_join(&base, &file).map_err(lua_err)?;
                match std::fs::read(&path) {
                    Ok(bytes) => Ok(LuaValue::String(lua.create_string(&bytes)?)),
                    Err(_) => Ok(LuaValue::Nil),
                }
            })?,
        )?;
        let core = Rc::clone(&core_root);
        globals.set(
            "SaveResourceFile",
            lua.create_function(move |_, (res, file, data, length): (String, String, mlua::String, Option<i64>)| -> mlua::Result<bool> {
                let base = core.borrow().resources_dir.join(&res);
                let path = match manifest::safe_join(&base, &file) {
                    Ok(p) => p,
                    Err(_) => return Ok(false),
                };
                let mut bytes = data.as_bytes().to_vec();
                if let Some(n) = length {
                    if n >= 0 {
                        bytes.truncate(n as usize);
                    }
                }
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                Ok(std::fs::write(&path, &bytes).is_ok())
            })?,
        )?;
    }

    // Timers
    {
        let core = Rc::clone(&core_root);
        let res = resource.to_string();
        globals.set(
            "SetTimeout",
            lua.create_function(move |lua, (ms, cb): (f64, Function)| -> mlua::Result<i64> {
                add_timer(lua, &core, &res, ms, cb, false)
            })?,
        )?;
        let core = Rc::clone(&core_root);
        let res = resource.to_string();
        globals.set(
            "SetInterval",
            lua.create_function(move |lua, (ms, cb): (f64, Function)| -> mlua::Result<i64> {
                add_timer(lua, &core, &res, ms, cb, true)
            })?,
        )?;
        let core = Rc::clone(&core_root);
        globals.set(
            "ClearTimeout",
            lua.create_function(move |_, id: i64| -> mlua::Result<()> {
                core.borrow_mut().timers.retain(|t| t.id != id as u64);
                Ok(())
            })?,
        )?;
        let core = Rc::clone(&core_root);
        globals.set(
            "ClearInterval",
            lua.create_function(move |_, id: i64| -> mlua::Result<()> {
                core.borrow_mut().timers.retain(|t| t.id != id as u64);
                Ok(())
            })?,
        )?;
    }

    Ok(())
}

fn strip_export_proxy(args: Variadic<LuaValue>) -> Vec<LuaValue> {
    let mut vals: Vec<LuaValue> = args.into_iter().collect();
    if let Some(LuaValue::Table(t)) = vals.first() {
        if t.raw_get::<Option<bool>>("__vn_export_proxy").ok().flatten().unwrap_or(false) {
            vals.remove(0);
        }
    }
    vals
}

fn add_timer(lua: &Lua, core: &Rc<RefCell<Core>>, resource: &str, ms: f64, cb: Function, repeating: bool) -> mlua::Result<i64> {
    if !ms.is_finite() || ms < 0.0 {
        return Err(lua_err("timer delay must be a non-negative number"));
    }
    let ms = (ms.round() as u64).max(if repeating { 1 } else { 0 });
    let index = store_handler(lua, core, resource, &cb)?;
    let mut c = core.borrow_mut();
    let id = c.next_timer_id;
    c.next_timer_id += 1;
    let due_ms = c.now_ms.saturating_add(ms);
    c.timers.push(Timer {
        id,
        resource: resource.to_string(),
        index,
        interval_ms: if repeating { Some(ms) } else { None },
        due_ms,
    });
    Ok(id as i64)
}
