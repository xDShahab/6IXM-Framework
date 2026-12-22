//! Compact binary encoding for Lua values carried inside script event payloads
//! and statebag entries. Keeps the wire format self-describing so the server
//! runtime and clients do not need a JSON parser or a shared type schema.

use mlua::{Lua, Table, Value as LuaValue};
use vice_proto as proto;

/// Maximum nesting depth accepted by the encoder/decoder.
pub const MAX_DEPTH: usize = 8;

/// A Lua value detached from any Lua state.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<Value>),
    Map(Vec<(Value, Value)>),
}

impl Value {
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Nil => "nil",
            Value::Bool(_) => "boolean",
            Value::Int(_) => "integer",
            Value::Float(_) => "number",
            Value::Str(_) => "string",
            Value::Array(_) => "table",
            Value::Map(_) => "table",
        }
    }
}

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn encode_into(v: &Value, out: &mut Vec<u8>, depth: usize) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!("value nested deeper than {MAX_DEPTH} levels"));
    }
    match v {
        Value::Nil => out.push(0),
        Value::Bool(false) => out.push(1),
        Value::Bool(true) => out.push(2),
        Value::Int(i) => {
            out.push(3);
            out.extend_from_slice(&i.to_le_bytes());
        }
        Value::Float(f) => {
            out.push(4);
            out.extend_from_slice(&f.to_le_bytes());
        }
        Value::Str(s) => {
            if s.len() > u16::MAX as usize {
                return Err("string is too long".into());
            }
            out.push(5);
            put_u16(out, s.len() as u16);
            out.extend_from_slice(s.as_bytes());
        }
        Value::Array(items) => {
            if items.len() > u16::MAX as usize {
                return Err("table is too long".into());
            }
            out.push(6);
            put_u16(out, items.len() as u16);
            for it in items {
                encode_into(it, out, depth + 1)?;
            }
        }
        Value::Map(pairs) => {
            if pairs.len() > u16::MAX as usize {
                return Err("table is too long".into());
            }
            out.push(7);
            put_u16(out, pairs.len() as u16);
            for (k, val) in pairs {
                encode_into(k, out, depth + 1)?;
                encode_into(val, out, depth + 1)?;
            }
        }
    }
    Ok(())
}

/// Encodes a single value with a byte cap. The caller's cap keeps every result
/// within one protocol datagram.
pub fn encode_value(v: &Value, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    encode_into(v, &mut out, 0)?;
    if out.len() > max_bytes {
        return Err(format!("value is {} bytes encoded, limit is {max_bytes} bytes", out.len()));
    }
    Ok(out)
}

struct Dec<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Dec<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.b.len() - self.i < n {
            return Err("truncated value".into());
        }
        let s = &self.b[self.i..self.i + n];
        self.i += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, String> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn value(&mut self, depth: usize) -> Result<Value, String> {
        if depth > MAX_DEPTH {
            return Err(format!("value nested deeper than {MAX_DEPTH} levels"));
        }
        Ok(match self.u8()? {
            0 => Value::Nil,
            1 => Value::Bool(false),
            2 => Value::Bool(true),
            3 => {
                let b = self.take(8)?;
                Value::Int(i64::from_le_bytes(b.try_into().unwrap()))
            }
            4 => {
                let b = self.take(8)?;
                Value::Float(f64::from_le_bytes(b.try_into().unwrap()))
            }
            5 => {
                let len = self.u16()? as usize;
                let b = self.take(len)?;
                Value::Str(String::from_utf8(b.to_vec()).map_err(|_| "string is not UTF-8")?)
            }
            6 => {
                let n = self.u16()? as usize;
                let mut items = Vec::with_capacity(n.min(1024));
                for _ in 0..n {
                    items.push(self.value(depth + 1)?);
                }
                Value::Array(items)
            }
            7 => {
                let n = self.u16()? as usize;
                let mut pairs = Vec::with_capacity(n.min(1024));
                for _ in 0..n {
                    let k = self.value(depth + 1)?;
                    let v = self.value(depth + 1)?;
                    pairs.push((k, v));
                }
                Value::Map(pairs)
            }
            tag => return Err(format!("unknown value tag {tag}")),
        })
    }
}

/// Decodes one value; trailing bytes are rejected.
pub fn decode_value(bytes: &[u8]) -> Result<Value, String> {
    let mut d = Dec { b: bytes, i: 0 };
    let v = d.value(0)?;
    if d.i != bytes.len() {
        return Err("trailing bytes after value".into());
    }
    Ok(v)
}

fn lua_to_value(v: &LuaValue, depth: usize) -> Result<Value, String> {
    if depth > MAX_DEPTH {
        return Err(format!("value nested deeper than {MAX_DEPTH} levels"));
    }
    #[allow(unreachable_patterns)]
    match v {
        LuaValue::Nil => Ok(Value::Nil),
        LuaValue::Boolean(b) => Ok(Value::Bool(*b)),
        LuaValue::Integer(i) => Ok(Value::Int(*i)),
        LuaValue::Number(f) => Ok(Value::Float(*f)),
        LuaValue::String(s) => Ok(Value::Str(s.to_string_lossy().to_string())),
        LuaValue::Table(t) => table_to_value(t, depth),
        other => Err(format!("cannot serialize a {} value", other.type_name())),
    }
}

fn table_to_value(t: &Table, depth: usize) -> Result<Value, String> {
    let mut pairs: Vec<(LuaValue, LuaValue)> = Vec::new();
    for pair in t.pairs::<LuaValue, LuaValue>() {
        let (k, v) = pair.map_err(|e| e.to_string())?;
        pairs.push((k, v));
    }
    if pairs.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    // Contiguous integer keys 1..n encode as an array.
    let mut slots: Vec<Option<Value>> = Vec::new();
    let mut is_array = true;
    for (k, v) in &pairs {
        if let LuaValue::Integer(i) = k {
            if *i >= 1 && *i <= 16_384 {
                let idx = (*i - 1) as usize;
                if idx <= slots.len() {
                    if idx == slots.len() {
                        slots.push(None);
                    }
                    if slots[idx].is_none() {
                        slots[idx] = Some(lua_to_value(v, depth + 1)?);
                        continue;
                    }
                }
            }
        }
        is_array = false;
        break;
    }
    if is_array && slots.iter().all(|s| s.is_some()) {
        return Ok(Value::Array(slots.into_iter().map(|s| s.unwrap()).collect()));
    }
    let mut out = Vec::with_capacity(pairs.len());
    for (k, v) in &pairs {
        out.push((lua_to_value(k, depth + 1)?, lua_to_value(v, depth + 1)?));
    }
    Ok(Value::Map(out))
}

fn value_to_lua(lua: &Lua, v: &Value, depth: usize) -> Result<LuaValue, String> {
    if depth > MAX_DEPTH {
        return Err(format!("value nested deeper than {MAX_DEPTH} levels"));
    }
    Ok(match v {
        Value::Nil => LuaValue::Nil,
        Value::Bool(b) => LuaValue::Boolean(*b),
        Value::Int(i) => LuaValue::Integer(*i),
        Value::Float(f) => LuaValue::Number(*f),
        Value::Str(s) => LuaValue::String(lua.create_string(s.as_bytes()).map_err(|e| e.to_string())?),
        Value::Array(items) => {
            let t = lua.create_table().map_err(|e| e.to_string())?;
            for (i, it) in items.iter().enumerate() {
                t.raw_set(i as i64 + 1, value_to_lua(lua, it, depth + 1)?).map_err(|e| e.to_string())?;
            }
            LuaValue::Table(t)
        }
        Value::Map(pairs) => {
            let t = lua.create_table().map_err(|e| e.to_string())?;
            for (k, val) in pairs {
                t.raw_set(value_to_lua(lua, k, depth + 1)?, value_to_lua(lua, val, depth + 1)?)
                    .map_err(|e| e.to_string())?;
            }
            LuaValue::Table(t)
        }
    })
}

/// Converts a Lua value from `lua` into the detached form.
pub fn from_lua(v: &LuaValue) -> Result<Value, String> {
    lua_to_value(v, 0)
}

/// Converts a detached value into a value owned by `lua`.
pub fn to_lua(lua: &Lua, v: &Value) -> Result<LuaValue, String> {
    value_to_lua(lua, v, 0)
}

/// Encodes one detached value under the protocol's event/state byte cap.
pub fn encode_state_value(v: &Value) -> Result<Vec<u8>, String> {
    encode_value(v, proto::MAX_STATE_VALUE)
}

pub fn decode_state_value(bytes: &[u8]) -> Result<Value, String> {
    decode_value(bytes)
}

/// Encodes an argument list as an array; used for script event payloads.
pub fn encode_args(values: &[LuaValue]) -> Result<Vec<u8>, String> {
    let mut items = Vec::with_capacity(values.len());
    for v in values {
        items.push(from_lua(v)?);
    }
    encode_value(&Value::Array(items), proto::MAX_EVENT_PAYLOAD)
}

/// Decodes an event payload into Lua values owned by `lua`.
pub fn decode_args(lua: &Lua, payload: &[u8]) -> Result<Vec<LuaValue>, String> {
    let v = decode_value(payload)?;
    match v {
        Value::Array(items) => items.iter().map(|it| to_lua(lua, it)).collect(),
        other => Err(format!("event payload must be an array, got {}", other.type_name())),
    }
}

/// Decodes an event payload without a Lua state (for tests and clients).
pub fn decode_args_value(payload: &[u8]) -> Result<Vec<Value>, String> {
    match decode_value(payload)? {
        Value::Array(items) => Ok(items),
        other => Err(format!("event payload must be an array, got {}", other.type_name())),
    }
}

pub fn encode_args_values(args: &[Value]) -> Result<Vec<u8>, String> {
    encode_value(&Value::Array(args.to_vec()), proto::MAX_EVENT_PAYLOAD)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_values() {
        let v = Value::Map(vec![
            (Value::Str("name".into()), Value::Str("ali".into())),
            (Value::Str("hp".into()), Value::Int(100)),
            (Value::Str("pos".into()), Value::Array(vec![Value::Float(1.5), Value::Float(-2.0), Value::Int(3)])),
            (Value::Str("ok".into()), Value::Bool(true)),
            (Value::Str("none".into()), Value::Nil),
        ]);
        let b = encode_value(&v, 1000).unwrap();
        assert_eq!(decode_value(&b).unwrap(), v);
        assert!(decode_value(&b[..b.len() - 1]).is_err());
        let mut extra = b.clone();
        extra.push(0);
        assert!(decode_value(&extra).is_err());
    }

    #[test]
    fn caps_and_depth() {
        let big = Value::Str("x".repeat(1200));
        assert!(encode_value(&big, proto::MAX_EVENT_PAYLOAD).is_err());
        let mut deep = Value::Nil;
        for _ in 0..MAX_DEPTH + 2 {
            deep = Value::Array(vec![deep]);
        }
        assert!(encode_value(&deep, 1000).is_err());
    }

    #[test]
    fn lua_tables_convert_between_states() {
        let a = Lua::new();
        let b = Lua::new();
        let t = a.create_table().unwrap();
        t.set("x", 1).unwrap();
        t.set("list", vec![1, 2, 3]).unwrap();
        let v = from_lua(&LuaValue::Table(t)).unwrap();
        // a table with extra string keys serializes as a map, the list inside stays an array
        match &v {
            Value::Map(_) => {}
            other => panic!("expected map, got {other:?}"),
        }
        let back = to_lua(&b, &v).unwrap();
        let LuaValue::Table(tb) = back else { panic!("not a table") };
        assert_eq!(tb.get::<i64>("x").unwrap(), 1);
        assert_eq!(tb.get::<Table>("list").unwrap().get::<i64>(2).unwrap(), 2);
    }
}
