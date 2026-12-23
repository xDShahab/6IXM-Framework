//! JavaScript resources use the same event, timer and lifecycle engine as Lua.
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mlua::{Function, Lua, LuaSerdeExt, Value as LuaValue, Variadic};
use rquickjs::{Context, Runtime};
use serde::Deserialize;
use serde_json::Value;

const BOOTSTRAP: &str = include_str!("javascript.js");
const EXECUTION_LIMIT: Duration = Duration::from_millis(100);

pub struct JavaScriptRuntime {
    context: Context,
    _runtime: Runtime,
    deadline: Arc<Mutex<Instant>>,
    server: bool,
    timers: RefCell<HashMap<u32, i64>>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Action {
    Listen {
        name: String,
        id: u32,
        network: bool,
    },
    Emit {
        name: String,
        args: Vec<Value>,
        network: bool,
    },
    Timer {
        id: u32,
        delay: f64,
        interval: bool,
    },
    CancelTimer {
        id: u32,
    },
    NuiListen {
        name: String,
        id: u32,
    },
    NuiMessage {
        data: Value,
    },
    Log {
        message: String,
    },
}

impl JavaScriptRuntime {
    pub fn new(server: bool) -> Result<Rc<Self>, String> {
        let runtime = Runtime::new().map_err(|e| e.to_string())?;
        runtime.set_memory_limit(32 * 1024 * 1024);
        let deadline = Arc::new(Mutex::new(Instant::now()));
        let guard = Arc::clone(&deadline);
        runtime.set_interrupt_handler(Some(Box::new(move || {
            Instant::now() >= *guard.lock().unwrap()
        })));
        let context = Context::full(&runtime).map_err(|e| e.to_string())?;
        let vm = Rc::new(Self {
            context,
            _runtime: runtime,
            deadline,
            server,
            timers: RefCell::new(HashMap::new()),
        });
        vm.evaluate(BOOTSTRAP)?;
        Ok(vm)
    }

    fn evaluate(&self, script: &str) -> Result<(), String> {
        *self.deadline.lock().unwrap() = Instant::now() + EXECUTION_LIMIT;
        self.context
            .with(|ctx| ctx.eval::<(), _>(script))
            .map_err(|e| e.to_string())
    }

    pub fn run(self: &Rc<Self>, lua: &Lua, script: &str) -> Result<(), String> {
        self.refresh_context(lua).map_err(|e| e.to_string())?;
        self.evaluate(script)?;
        self.flush(lua).map_err(|e| e.to_string())
    }

    fn refresh_context(&self, lua: &Lua) -> mlua::Result<()> {
        let globals = lua.globals();
        let name = globals
            .get::<Function>("GetCurrentResourceName")?
            .call::<String>(())?;
        let time = globals.get::<Function>("GetGameTimer")?.call::<i64>(())?;
        let name_json = serde_json::to_string(&name).map_err(mlua::Error::external)?;
        self.evaluate(&format!(
            "__sixmContext({name_json}, {time}, {})",
            self.server
        ))
        .map_err(mlua::Error::RuntimeError)
    }
    fn invoke(
        self: &Rc<Self>,
        lua: &Lua,
        id: u32,
        args: Variadic<LuaValue>,
        once: bool,
    ) -> mlua::Result<()> {
        self.refresh_context(lua)?;
        if once {
            self.timers.borrow_mut().remove(&id);
        }
        let source: LuaValue = lua.globals().get("source").unwrap_or(LuaValue::Nil);
        let source: Value = lua.from_value(source)?;
        let values = args
            .into_iter()
            .map(|value| lua.from_value::<Value>(value))
            .collect::<mlua::Result<Vec<_>>>()?;
        let source_json = serde_json::to_string(&source).map_err(mlua::Error::external)?;
        let args_json = serde_json::to_string(&values).map_err(mlua::Error::external)?;
        self.evaluate(&format!(
            "__sixmInvoke({id}, {source_json}, {args_json}, {once})"
        ))
        .map_err(mlua::Error::RuntimeError)?;
        self.flush(lua)
    }

    fn flush(self: &Rc<Self>, lua: &Lua) -> mlua::Result<()> {
        *self.deadline.lock().unwrap() = Instant::now() + EXECUTION_LIMIT;
        let text = self
            .context
            .with(|ctx| ctx.eval::<String, _>("__sixmDrain()"))
            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
        let actions: Vec<Action> = serde_json::from_str(&text).map_err(mlua::Error::external)?;
        let globals = lua.globals();
        for action in actions {
            match action {
                Action::Listen { name, id, network } => {
                    let vm = Rc::clone(self);
                    let callback = lua.create_function(move |lua, args: Variadic<LuaValue>| {
                        vm.invoke(lua, id, args, false)
                    })?;
                    let register: Function = globals.get(if network {
                        "RegisterNetEvent"
                    } else {
                        "AddEventHandler"
                    })?;
                    register.call::<()>((name, callback))?;
                }
                Action::Emit {
                    name,
                    args,
                    network,
                } => {
                    let api = if !network {
                        "TriggerEvent"
                    } else if self.server {
                        "TriggerClientEvent"
                    } else {
                        "TriggerServerEvent"
                    };
                    let emit: Function = globals.get(api)?;
                    let mut values = Vec::with_capacity(args.len());
                    for value in args {
                        values.push(if value.is_null() {
                            LuaValue::Nil
                        } else {
                            lua.to_value(&value)?
                        });
                    }
                    emit.call::<()>((name, Variadic::from_iter(values)))?;
                }
                Action::Timer {
                    id,
                    delay,
                    interval,
                } => {
                    let vm = Rc::clone(self);
                    let callback = lua.create_function(move |lua, args: Variadic<LuaValue>| {
                        vm.invoke(lua, id, args, !interval)
                    })?;
                    let set_timer: Function = globals.get(if interval {
                        "SetInterval"
                    } else {
                        "SetTimeout"
                    })?;
                    let timer_id = set_timer.call::<i64>((delay, callback))?;
                    self.timers.borrow_mut().insert(id, timer_id);
                }
                Action::CancelTimer { id } => {
                    if let Some(timer_id) = self.timers.borrow_mut().remove(&id) {
                        globals
                            .get::<Function>("ClearTimeout")?
                            .call::<()>(timer_id)?;
                    }
                }
                Action::NuiListen { name, id } => {
                    if self.server {
                        return Err(mlua::Error::RuntimeError("NUI is client-only".into()));
                    }
                    let vm = Rc::clone(self);
                    let callback =
                        lua.create_function(move |lua, (data, respond): (LuaValue, Function)| {
                            let data: Value = lua.from_value(data)?;
                            let data_json =
                                serde_json::to_string(&data).map_err(mlua::Error::external)?;
                            *vm.deadline.lock().unwrap() = Instant::now() + EXECUTION_LIMIT;
                            let response = vm
                                .context
                                .with(|ctx| {
                                    ctx.eval::<String, _>(format!(
                                        "__sixmNuiInvoke({id}, {data_json})"
                                    ))
                                })
                                .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                            vm.flush(lua)?;
                            let response = serde_json::from_str::<Value>(&response)
                                .map_err(mlua::Error::external)?;
                            respond.call::<()>(lua.to_value(&response)?)
                        })?;
                    globals
                        .get::<Function>("RegisterNUICallback")?
                        .call::<()>((name, callback))?;
                }
                Action::NuiMessage { data } => {
                    if self.server {
                        return Err(mlua::Error::RuntimeError("NUI is client-only".into()));
                    }
                    globals
                        .get::<Function>("SendNUIMessage")?
                        .call::<()>(lua.to_value(&data)?)?;
                }
                Action::Log { message } => globals.get::<Function>("print")?.call::<()>(message)?,
            }
        }
        Ok(())
    }
}
