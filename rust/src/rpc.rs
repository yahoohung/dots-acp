//! ACP JSON-RPC validation. Duplicate members and invalid IDs are rejected.

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};
use std::{
    fmt,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub code: i32,
    pub message: &'static str,
    pub id: Value,
}
impl Fault {
    pub fn new(code: i32, message: &'static str, id: Value) -> Self {
        Self { code, message, id }
    }
}

struct Unique(Value);
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Unique;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "a JSON value without duplicate members")
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Unique, E> {
                Number::from_f64(v)
                    .map(|n| Unique(Value::Number(n)))
                    .ok_or_else(|| E::custom("nonfinite number"))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Unique, E> {
                Ok(Unique(Value::Null))
            }
            fn visit_none<E: de::Error>(self) -> Result<Unique, E> {
                Ok(Unique(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Unique, A::Error> {
                let mut v = Vec::new();
                while let Some(Unique(i)) = a.next_element()? {
                    v.push(i);
                }
                Ok(Unique(Value::Array(v)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Unique, A::Error> {
                let mut v = Map::new();
                while let Some((k, Unique(i))) = a.next_entry::<String, Unique>()? {
                    if v.insert(k, i).is_some() {
                        return Err(de::Error::custom("duplicate JSON member"));
                    }
                }
                Ok(Unique(Value::Object(v)))
            }
        }
        d.deserialize_any(V)
    }
}

#[derive(Clone, Debug)]
pub struct Request {
    pub id: Option<Value>,
    pub method: String,
    pub params: Value,
}
impl Request {
    pub fn response_id(&self) -> Value {
        self.id.clone().unwrap_or(Value::Null)
    }
    pub fn object_params(&self) -> Result<&Map<String, Value>, Fault> {
        self.params
            .as_object()
            .ok_or_else(|| Fault::new(-32602, "Invalid params", self.response_id()))
    }
}
pub(crate) fn unique_json(raw: &[u8]) -> Result<Value, Fault> {
    serde_json::from_slice::<Unique>(raw)
        .map(|u| u.0)
        .map_err(|_| Fault::new(-32700, "Parse error", Value::Null))
}
pub fn decode(raw: &[u8]) -> Result<Request, Fault> {
    request(unique_json(raw)?)
}
pub(crate) fn request(value: Value) -> Result<Request, Fault> {
    let obj = value
        .as_object()
        .ok_or_else(|| Fault::new(-32600, "Invalid request", Value::Null))?;
    let id = obj.get("id").cloned();
    let valid = id
        .as_ref()
        .is_none_or(|v| v.is_null() || v.is_string() || v.is_i64() || v.is_u64());
    let response_id = if valid {
        id.clone().unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || !valid
        || obj.contains_key("result")
        || obj.contains_key("error")
    {
        return Err(Fault::new(-32600, "Invalid request", response_id));
    }
    let method = obj
        .get("method")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Fault::new(-32600, "Invalid request", response_id))?;
    Ok(Request {
        id,
        method: method.into(),
        params: obj
            .get("params")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new())),
    })
}
pub fn session_directory(params: &Map<String, Value>) -> Result<PathBuf, &'static str> {
    let path = Path::new(
        params
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("Session cwd must be an absolute directory")?,
    );
    if !path.is_absolute() {
        return Err("Session cwd must be an absolute directory");
    }
    let path = path
        .canonicalize()
        .map_err(|_| "Session cwd is unavailable")?;
    if !path.is_dir() {
        return Err("Session cwd is not a directory");
    }
    if !params.get("mcpServers").is_some_and(Value::is_array) {
        return Err("mcpServers must be an array");
    }
    Ok(path)
}
