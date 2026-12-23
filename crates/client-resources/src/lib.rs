//! Client-side resource runtime: runs `client_scripts` (and `shared_scripts`) of
//! every resource in a sandboxed Lua 5.4 state, with a FiveM-compatible subset:
//! `RegisterNetEvent` / `AddEventHandler` / `TriggerEvent` / `TriggerServerEvent`,
//! `CreateThread` / `Wait`, `exports`, timers, `GlobalState` / `LocalPlayer.state`
//! (read-only sync from the server) and `AddStateBagChangeHandler`.
//!
//! Wire events and state changes are pushed in by the host (the game plugin):
//! `server_event` for server -> client events from `NetClient::take_events`,
//! `sync_state` for the NetClient state maps, and `tick` once per frame.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use mlua::{Function, Lua, LuaSerdeExt, LuaOptions, RegistryKey, StdLib, Table, Thread, ThreadStatus, Value as LuaValue, Variadic};

use vice_proto as proto;
pub use vice_resources::codec;
pub mod nui;
use vice_resources::codec::Value;
use vice_resources::core::valid_resource_name;
use vice_resources::manifest::{self, Manifest, ScriptSet};
use vice_resources::{RESOURCE_EVENT_RESTART, RESOURCE_EVENT_START, RESOURCE_EVENT_STOP};
pub use vice_resources::{ResourceStatus, ResourceSummary};

pub const MAX_TRIGGER_DEPTH: usize = 32;
const MAX_THREAD_RESUMES_PER_TICK: usize = 512;
const EMPTY_ARGS: [u8; 3] = [6, 0, 0];

/// Side effects produced by client scripts; the host sends events over UDP and logs lines.
#[derive(Clone, Debug, PartialEq)]
pub enum ClientOutbound {
    Log(String),
    TriggerServerEvent { name: String, payload: Vec<u8> },
    /// A `LocalPlayer.state` write to replicate to the server (and from there to everyone).
    StateChange { key: String, value: Vec<u8>, delete: bool },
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

struct ThreadRef {
    resource: String,
    key: RegistryKey,
    wake_ms: u64,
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
    handlers: HashMap<String, Vec<HandlerRef>>,
    net_events: BTreeMap<String, BTreeSet<String>>,
    exports: HashMap<String, HashMap<String, HandlerRef>>,
    state_handlers: Vec<StateChangeHandler>,
    timers: Vec<Timer>,
    next_timer_id: u64,
    threads: Vec<ThreadRef>,
    nui_callbacks: HashMap<(String, String), usize>,
    nui_messages: Vec<(String, serde_json::Value)>,
    /// Raw codec-encoded values synced from NetClient.
    global_state: BTreeMap<String, Vec<u8>>,
    player_state: BTreeMap<u16, BTreeMap<String, Vec<u8>>>,
    /// LocalPlayer.state writes not yet confirmed by the server echo; a Nil entry
    /// is a pending delete that shadows the replicated value.
    local_state: BTreeMap<String, Value>,
    local_player: Option<u16>,
    outbox: Vec<ClientOutbound>,
    now_ms: u64,
    depth: usize,
    quiet: bool,
}

impl Core {
    fn log(&mut self, msg: impl Into<String>) {
        if !self.quiet {
            self.outbox.push(ClientOutbound::Log(msg.into()));
        }
    }
}

/// Runs the client scripts. `!Send`: keep it on the game/plugin thread.
#[derive(Clone)]
pub struct ClientRuntime {
    core: Rc<RefCell<Core>>,
}

impl ClientRuntime {
    pub fn new(resources_dir: impl Into<PathBuf>) -> Self {
        Self {
            core: Rc::new(RefCell::new(Core {
                resources_dir: resources_dir.into(),
                resources: BTreeMap::new(),
                failed: BTreeMap::new(),
                handlers: HashMap::new(),
                net_events: BTreeMap::new(),
                exports: HashMap::new(),
                state_handlers: Vec::new(),
                timers: Vec::new(),
                next_timer_id: 1,
                threads: Vec::new(),
                nui_callbacks: HashMap::new(),
                nui_messages: Vec::new(),
                global_state: BTreeMap::new(),
                player_state: BTreeMap::new(),
                local_state: BTreeMap::new(),
                local_player: None,
                outbox: Vec::new(),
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
                self.log(format!("[vice-client-resources] resource '{n}' failed: {e}"));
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
            files.extend(manifest.resolve_scripts(&dir, ScriptSet::Client)?);
            let mut javascript = None;
            for f in files {
                if f.extension().and_then(|e| e.to_str()) == Some("js") {
                    if javascript.is_none() { javascript = Some(vice_resources::javascript::JavaScriptRuntime::new(false)?); }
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
        self.log(format!("[{name}] started"));
        let args = codec::encode_args_values(&[Value::Str(name.to_string())]).unwrap_or_default();
        trigger_event(&self.core, "onClientResourceStart", &args);
        Ok(())
    }

    pub fn stop_resource(&self, name: &str) {
        if !self.core.borrow().resources.contains_key(name) {
            return;
        }
        let args = codec::encode_args_values(&[Value::Str(name.to_string())]).unwrap_or_default();
        trigger_event(&self.core, "onClientResourceStop", &args);
        purge_resource(&self.core, name);
        self.log(format!("[{name}] stopped"));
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
        c.log(format!("[{name}] {msg}"));
    }

    fn log(&self, msg: String) {
        self.core.borrow_mut().log(msg);
    }

    pub fn drain_outbox(&self) -> Vec<ClientOutbound> {
        std::mem::take(&mut self.core.borrow_mut().outbox)
    }

    /// Messages emitted by client resources for the browser UI transport.
    pub fn drain_nui_messages(&self) -> Vec<(String, serde_json::Value)> {
        std::mem::take(&mut self.core.borrow_mut().nui_messages)
    }

    /// Dispatch a browser callback to the named running resource. The callback
    /// must return its response through the provided callback function.
    pub fn nui_callback(&self, resource: &str, name: &str, data: serde_json::Value) -> Result<serde_json::Value, String> {
        let (lua, function) = {
            let core = self.core.borrow();
            let index = core.nui_callbacks.get(&(resource.to_string(), name.to_string())).ok_or("unknown NUI callback")?;
            let res = core.resources.get(resource).ok_or("resource is stopped")?;
            let func = res.lua.registry_value::<Function>(&res.handlers[*index]).map_err(|e| e.to_string())?;
            (Rc::clone(&res.lua), func)
        };
        let response = Rc::new(RefCell::new(None));
        let output = Rc::clone(&response);
        let cb = lua.create_function(move |lua, value: LuaValue| {
            *output.borrow_mut() = Some(lua.from_value::<serde_json::Value>(value)?);
            Ok(())
        }).map_err(|e| e.to_string())?;
        let value = lua.to_value(&data).map_err(|e| e.to_string())?;
        function.call::<()>((value, cb)).map_err(|e| e.to_string())?;
        let result = response.borrow_mut().take().ok_or("NUI callback did not provide a response".to_string());
        result
    }

    pub fn set_local_player(&self, id: Option<u16>) {
        self.core.borrow_mut().local_player = id;
    }

    pub fn local_player(&self) -> Option<u16> {
        self.core.borrow().local_player
    }

    pub fn now_ms(&self) -> u64 {
        self.core.borrow().now_ms
    }

    /// Dispatches a server -> client net event. Only events registered with
    /// `RegisterNetEvent` by at least one resource are delivered (like FiveM).
    /// Internal `vice:resource:*` events mirror the server's resource lifecycle.
    pub fn server_event(&self, name: &str, payload: &[u8]) {
        if matches!(name, RESOURCE_EVENT_START | RESOURCE_EVENT_STOP | RESOURCE_EVENT_RESTART) {
            self.apply_remote_lifecycle(name, payload);
            return;
        }
        let allowed = {
            let c = self.core.borrow();
            c.net_events.get(name).is_some_and(|s| !s.is_empty())
        };
        if !allowed {
            return;
        }
        if let Err(e) = codec::decode_args_value(payload) {
            self.log(format!("dropped malformed server event '{name}': {e}"));
            return;
        }
        trigger_event(&self.core, name, payload);
    }

    fn apply_remote_lifecycle(&self, name: &str, payload: &[u8]) {
        let resource = match codec::decode_args_value(payload) {
            Ok(mut vals) => match vals.drain(..).next() {
                Some(Value::Str(s)) => s,
                _ => {
                    self.log(format!("dropped malformed server event '{name}'"));
                    return;
                }
            },
            Err(e) => {
                self.log(format!("dropped malformed server event '{name}': {e}"));
                return;
            }
        };
        let result = if name == RESOURCE_EVENT_START {
            self.start_resource(&resource)
        } else if name == RESOURCE_EVENT_STOP {
            self.stop_resource(&resource);
            Ok(())
        } else {
            self.restart_resource(&resource)
        };
        if let Err(e) = result {
            self.log(format!("[{resource}] server lifecycle '{name}' failed: {e}"));
        }
    }

    /// The server refused a protected statebag key: drop the optimistic local
    /// value and tell scripts about the authoritative one again.
    pub fn state_rejected(&self, key: &str) {
        let (bag, value) = {
            let mut c = self.core.borrow_mut();
            if c.local_state.remove(key).is_none() {
                return;
            }
            let bag = c.local_player.map(|id| format!("player:{id}"));
            let replicated = c.local_player.and_then(|id| c.player_state.get(&id)).and_then(|m| m.get(key)).cloned();
            let value = replicated.and_then(|bytes| codec::decode_state_value(&bytes).ok()).unwrap_or(Value::Nil);
            (bag, value)
        };
        if let Some(bag) = bag {
            fire_state_change(&self.core, &bag, key, value);
        }
    }

    /// Diffs the NetClient state maps against the cached copies, updates the
    /// read-side statebags and fires `AddStateBagChangeHandler` handlers.
    pub fn sync_state(&self, global: &BTreeMap<String, Vec<u8>>, players: &BTreeMap<u16, BTreeMap<String, Vec<u8>>>) {
        let mut changes: Vec<(String, String, Value)> = Vec::new();
        {
            let mut c = self.core.borrow_mut();
            if c.global_state == *global && c.player_state == *players {
                return;
            }
            let old_global = std::mem::take(&mut c.global_state);
            for k in old_global.keys() {
                if !global.contains_key(k) {
                    changes.push(("global".into(), k.clone(), Value::Nil));
                }
            }
            for (k, bytes) in global {
                if old_global.get(k) != Some(bytes) {
                    match codec::decode_state_value(bytes) {
                        Ok(v) => changes.push(("global".into(), k.clone(), v)),
                        Err(e) => {
                            let m = format!("bad state value for 'global:{k}': {e}");
                            c.log(m);
                        }
                    }
                }
            }
            c.global_state = global.clone();

            let old_players = std::mem::take(&mut c.player_state);
            let mut new_players: BTreeMap<u16, BTreeMap<String, Vec<u8>>> = BTreeMap::new();
            for (pid, new_map) in players {
                let bag = format!("player:{pid}");
                let is_local = c.local_player == Some(*pid);
                let old_map = old_players.get(pid);
                if let Some(old) = old_map {
                    for k in old.keys() {
                        if !new_map.contains_key(k) {
                            // A pending local delete confirmed by the server already fired its handler.
                            if is_local && c.local_state.remove(k) == Some(Value::Nil) {
                                continue;
                            }
                            changes.push((bag.clone(), k.clone(), Value::Nil));
                        }
                    }
                }
                for (k, bytes) in new_map {
                    if old_map.and_then(|m| m.get(k)) != Some(bytes) {
                        match codec::decode_state_value(bytes) {
                            Ok(v) => {
                                // The server echoed our own pending write: the handler already ran locally
                                // unless the server overrode the value.
                                if is_local && c.local_state.remove(k).as_ref() == Some(&v) {
                                    continue;
                                }
                                changes.push((bag.clone(), k.clone(), v));
                            }
                            Err(e) => {
                                let m = format!("bad state value for '{bag}:{k}': {e}");
                                c.log(m);
                            }
                        }
                    }
                }
                if !new_map.is_empty() {
                    new_players.insert(*pid, new_map.clone());
                }
            }
            for (pid, old) in &old_players {
                if !players.contains_key(pid) {
                    let bag = format!("player:{pid}");
                    let is_local = c.local_player == Some(*pid);
                    for k in old.keys() {
                        // Our own pending delete confirmed by an empty bag: already fired locally.
                        if is_local && c.local_state.remove(k) == Some(Value::Nil) {
                            continue;
                        }
                        changes.push((bag.clone(), k.clone(), Value::Nil));
                    }
                    if is_local {
                        c.local_state.clear();
                    }
                }
            }
            c.player_state = new_players;
        }
        for (bag, key, value) in changes {
            fire_state_change(&self.core, &bag, &key, value);
        }
    }

    /// Advances script time to `now_ms`: fires due timers and resumes due
    /// `CreateThread` coroutines that are sleeping in `Wait(ms)`.
    pub fn tick(&self, now_ms: u64) {
        self.core.borrow_mut().now_ms = now_ms;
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
            run_handlers(&self.core, "timer", &[h], &EMPTY_ARGS);
        }

        let mut resumed = 0usize;
        while resumed < MAX_THREAD_RESUMES_PER_TICK {
            let due = {
                let c = self.core.borrow();
                c.threads.iter().enumerate().filter(|(_, t)| t.wake_ms <= now_ms).min_by_key(|(_, t)| t.wake_ms).map(|(i, _)| i)
            };
            let Some(idx) = due else { break };
            let fetched = {
                let mut c = self.core.borrow_mut();
                let t = c.threads.remove(idx);
                match c.resources.get(&t.resource) {
                    Some(r) => match r.lua.registry_value::<Thread>(&t.key) {
                        Ok(thread) => {
                            let lua = r.lua.clone();
                            Some((lua, thread, t))
                        }
                        Err(_) => None,
                    },
                    None => None,
                }
            };
            let Some((lua, thread, t)) = fetched else { continue };
            resumed += 1;
            match thread.resume::<Variadic<LuaValue>>(()) {
                Err(e) => {
                    self.log(format!("[{}] thread error: {e}", t.resource));
                    let _ = lua.remove_registry_value(t.key);
                }
                Ok(vals) => {
                    if thread.status() == ThreadStatus::Resumable {
                        let ms = vals
                            .iter()
                            .next()
                            .and_then(|v| match v {
                                LuaValue::Integer(i) => Some((*i).max(0) as u64),
                                LuaValue::Number(n) if n.is_finite() => Some(n.max(0.0).round() as u64),
                                _ => None,
                            })
                            .unwrap_or(0)
                            .min(60_000);
                        let wake_ms = now_ms.saturating_add(ms);
                        let mut c = self.core.borrow_mut();
                        if c.resources.contains_key(&t.resource) {
                            c.threads.push(ThreadRef { resource: t.resource, key: t.key, wake_ms });
                        }
                        if resumed >= MAX_THREAD_RESUMES_PER_TICK {
                            c.log(format!("thread budget ({MAX_THREAD_RESUMES_PER_TICK} resumes/tick) exhausted; yielding"));
                            break;
                        }
                    } else {
                        let _ = lua.remove_registry_value(t.key);
                    }
                }
            }
        }
    }
}

fn valid_event_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= proto::MAX_EVENT_NAME
}

fn new_lua() -> Result<Lua, String> {
    let libs = StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8 | StdLib::COROUTINE;
    let lua = Lua::new_with(libs, LuaOptions::new()).map_err(|e| format!("lua init: {e}"))?;
    for name in ["dofile", "loadfile", "require"] {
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
    c.threads.retain(|t| t.resource != name);
    c.nui_callbacks.retain(|(resource, _), _| resource != name);
    c.nui_messages.retain(|(resource, _)| resource != name);
}

fn invoke_lua_function(lua: &Lua, func: &Function, args_payload: &[u8]) -> Result<(), String> {
    let vals = codec::decode_args(lua, args_payload).map_err(|e| format!("bad event args: {e}"))?;
    func.call::<()>(Variadic::from_iter(vals)).map_err(|e| format!("lua error: {e}"))
}

fn invoke_handler(core: &Rc<RefCell<Core>>, h: &HandlerRef, args_payload: &[u8]) {
    let fetched = {
        let c = core.borrow();
        let Some(res) = c.resources.get(&h.resource) else { return };
        let Some(key) = res.handlers.get(h.index) else { return };
        let Ok(func) = res.lua.registry_value::<Function>(key) else { return };
        (res.lua.clone(), func, h.resource.clone())
    };
    let (lua, func, name) = fetched;
    if let Err(e) = invoke_lua_function(&lua, &func, args_payload) {
        core.borrow_mut().log(format!("[{name}] {e}"));
    }
}

fn run_handlers(core: &Rc<RefCell<Core>>, what: &str, list: &[HandlerRef], args_payload: &[u8]) {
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
        invoke_handler(core, h, args_payload);
    }
    core.borrow_mut().depth -= 1;
}

fn trigger_event(core: &Rc<RefCell<Core>>, event: &str, args_payload: &[u8]) {
    let list = core.borrow().handlers.get(event).cloned().unwrap_or_default();
    if list.is_empty() {
        return;
    }
    run_handlers(core, event, &list, args_payload);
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

fn bag_filter_matches(filter: &str, bag: &str) -> bool {
    if filter == bag {
        return true;
    }
    match filter.strip_suffix('*') {
        Some(prefix) => bag.starts_with(prefix),
        None => false,
    }
}

fn fire_state_change(core: &Rc<RefCell<Core>>, bag_name: &str, key: &str, value: Value) {
    let matching: Vec<HandlerRef> = {
        let c = core.borrow();
        c.state_handlers
            .iter()
            .filter(|h| {
                h.key_filter.as_deref().map_or(true, |f| f == key)
                    && h.bag_filter.as_deref().map_or(true, |f| bag_filter_matches(f, bag_name))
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
    run_handlers(core, "stateBagChange", &matching, &args);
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
enum StateRef {
    Global,
    Player(u16),
    LocalPlayer,
}

fn make_state_proxy(lua: &Lua, core: &Rc<RefCell<Core>>, what: StateRef) -> mlua::Result<Table> {
    let proxy = lua.create_table()?;
    let meta = lua.create_table()?;
    {
        let core = Rc::clone(core);
        meta.set(
            "__index",
            lua.create_function(move |lua, (_t, key): (Table, String)| -> mlua::Result<LuaValue> {
                let local_value: Option<Value> = {
                    let c = core.borrow();
                    match what {
                        StateRef::LocalPlayer => c.local_state.get(&key).cloned(),
                        _ => None,
                    }
                };
                if let Some(v) = local_value {
                    return codec::to_lua(lua, &v).map_err(lua_err);
                }
                let found: Option<Vec<u8>> = {
                    let c = core.borrow();
                    match what {
                        StateRef::Global => c.global_state.get(&key).cloned(),
                        StateRef::Player(id) => c.player_state.get(&id).and_then(|m| m.get(&key)).cloned(),
                        StateRef::LocalPlayer => c.local_player.and_then(|id| c.player_state.get(&id)).and_then(|m| m.get(&key)).cloned(),
                    }
                };
                match found {
                    Some(bytes) => match codec::decode_state_value(&bytes) {
                        Ok(v) => codec::to_lua(lua, &v).map_err(lua_err),
                        Err(_) => Ok(LuaValue::Nil),
                    },
                    None => Ok(LuaValue::Nil),
                }
            })?,
        )?;
    }
    {
        let core = Rc::clone(core);
        meta.set(
            "__newindex",
            lua.create_function(move |_lua, (_t, key, value): (Table, String, LuaValue)| -> mlua::Result<()> {
                match what {
                    StateRef::Global => return Err(lua_err("GlobalState is read-only on clients")),
                    StateRef::Player(_) => return Err(lua_err("state of other players is read-only on clients")),
                    StateRef::LocalPlayer => {}
                }
                if key.is_empty() || key.len() > proto::MAX_STATE_KEY {
                    return Err(lua_err(format!("state key must be 1..{} bytes", proto::MAX_STATE_KEY)));
                }
                let (bytes, neutral, delete) = if matches!(value, LuaValue::Nil) {
                    (Vec::new(), Value::Nil, true)
                } else {
                    let neutral = codec::from_lua(&value).map_err(lua_err)?;
                    let bytes = codec::encode_state_value(&neutral).map_err(lua_err)?;
                    (bytes, neutral, false)
                };
                let bag = {
                    let mut c = core.borrow_mut();
                    // Keep a local copy (a Nil tombstone for deletes) until the server echo lands.
                    c.local_state.insert(key.clone(), neutral.clone());
                    c.outbox.push(ClientOutbound::StateChange { key: key.clone(), value: bytes, delete });
                    c.local_player.map(|id| format!("player:{id}"))
                };
                if let Some(bag) = bag {
                    fire_state_change(&core, &bag, &key, neutral);
                }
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

    // Browser UI messages/callbacks are scoped to their resource.
    {
        let core = Rc::clone(&core_root);
        let res = resource.to_string();
        globals.set("SendNUIMessage", lua.create_function(move |lua, value: LuaValue| {
            let data = lua.from_value::<serde_json::Value>(value)?;
            let encoded = serde_json::to_vec(&data).map_err(mlua::Error::external)?;
            if encoded.len() > 65536 { return Err(lua_err("NUI message too large")); }
            let mut c = core.borrow_mut();
            if c.nui_messages.len() >= 256 { return Err(lua_err("NUI message queue full")); }
            c.nui_messages.push((res.clone(), data));
            Ok(())
        })?)?;
        let core = Rc::clone(&core_root);
        let res = resource.to_string();
        globals.set("RegisterNUICallback", lua.create_function(move |lua, (name, callback): (String, Function)| {
            if name.is_empty() || name.len() > 64 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                return Err(lua_err("invalid NUI callback name"));
            }
            let index = store_handler(lua, &core, &res, &callback)?;
            core.borrow_mut().nui_callbacks.insert((res.clone(), name), index);
            Ok(())
        })?)?;
    }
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

    // TriggerEvent(name, ...) - local only
    {
        let core = Rc::clone(&core_root);
        globals.set(
            "TriggerEvent",
            lua.create_function(move |_, (name, args): (String, Variadic<LuaValue>)| -> mlua::Result<()> {
                if !valid_event_name(&name) {
                    return Err(lua_err(format!("event name must be 1..{} bytes", proto::MAX_EVENT_NAME)));
                }
                let payload = codec::encode_args(&args).map_err(lua_err)?;
                trigger_event(&core, &name, &payload);
                Ok(())
            })?,
        )?;
    }

    // TriggerServerEvent(name, ...)
    {
        let core = Rc::clone(&core_root);
        globals.set(
            "TriggerServerEvent",
            lua.create_function(move |_, (name, args): (String, Variadic<LuaValue>)| -> mlua::Result<()> {
                if !valid_event_name(&name) {
                    return Err(lua_err(format!("event name must be 1..{} bytes", proto::MAX_EVENT_NAME)));
                }
                let payload = codec::encode_args(&args).map_err(lua_err)?;
                core.borrow_mut().outbox.push(ClientOutbound::TriggerServerEvent { name, payload });
                Ok(())
            })?,
        )?;
    }

    // CreateThread(fn) - runs fn on a Lua coroutine resumed by the runtime tick
    {
        let core = Rc::clone(&core_root);
        let res = resource.to_string();
        globals.set(
            "CreateThread",
            lua.create_function(move |lua, func: Function| -> mlua::Result<()> {
                let thread = lua.create_thread(func)?;
                let key = lua.create_registry_value(thread)?;
                let mut c = core.borrow_mut();
                let now = c.now_ms;
                c.threads.push(ThreadRef { resource: res.clone(), key, wake_ms: now });
                Ok(())
            })?,
        )?;
    }

    // Wait(ms): yields to the runtime scheduler. `Citizen.*` aliases live in the prelude.
    let prelude = r#"
function Wait(ms)
    return coroutine.yield(tonumber(ms) or 0)
end
Citizen = {
    CreateThread = CreateThread,
    Wait = Wait,
    SetTimeout = SetTimeout,
    SetInterval = SetInterval,
    ClearTimeout = ClearTimeout,
    ClearInterval = ClearInterval,
    TriggerServerEvent = TriggerServerEvent,
    TriggerEvent = TriggerEvent,
    RegisterNetEvent = RegisterNetEvent,
    AddEventHandler = AddEventHandler,
}
"#;
    lua.load(prelude).set_name("@vice-client-prelude").exec()?;

    // exports('name', fn) and exports.resource:name(...)
    {
        let exports_tbl = lua.create_table()?;
        exports_tbl.raw_set("__vn_exports_table", true)?;
        let meta = lua.create_table()?;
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

    // GetCurrentResourceName / IsDuplicityVersion / GetGameTimer / PlayerId
    {
        let res = resource.to_string();
        globals.set("GetCurrentResourceName", lua.create_function(move |_, _: ()| Ok(res.clone()))?)?;
        globals.set("IsDuplicityVersion", lua.create_function(|_, _: ()| Ok(false))?)?;
        let core = Rc::clone(&core_root);
        globals.set(
            "GetGameTimer",
            lua.create_function(move |_, _: ()| Ok(core.borrow().now_ms as i64))?,
        )?;
        let core = Rc::clone(&core_root);
        globals.set(
            "PlayerId",
            lua.create_function(move |_, _: ()| Ok(core.borrow().local_player.unwrap_or(0) as i64))?,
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
    }

    // LocalPlayer / Player / GlobalState
    {
        let lp = lua.create_table()?;
        lp.raw_set("state", make_state_proxy(lua, &core_root, StateRef::LocalPlayer)?)?;
        let meta = lua.create_table()?;
        let core = Rc::clone(&core_root);
        meta.set(
            "__index",
            lua.create_function(move |_, (_t, key): (Table, String)| -> mlua::Result<LuaValue> {
                if key == "source" {
                    return Ok(LuaValue::Integer(core.borrow().local_player.unwrap_or(0) as i64));
                }
                Ok(LuaValue::Nil)
            })?,
        )?;
        let _ = lp.set_metatable(Some(meta));
        globals.set("LocalPlayer", lp)?;

        globals.set(
            "Player",
            lua.create_function({
                let core = Rc::clone(&core_root);
                move |lua, id: LuaValue| -> mlua::Result<Table> {
                    let id = parse_player_id(&id).ok_or_else(|| lua_err("invalid player id"))?;
                    let t = lua.create_table()?;
                    t.raw_set("source", id as i64)?;
                    t.raw_set("state", make_state_proxy(lua, &core, StateRef::Player(id))?)?;
                    Ok(t)
                }
            })?,
        )?;
    }
    globals.set("GlobalState", make_state_proxy(lua, core, StateRef::Global)?)?;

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

    // LoadResourceFile (read-only on the client)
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
