//! The startup policy: values from the caller's configuration, given once when the daemon starts and kept for its
//! life.

use serde_json::{Map, Value};

use crate::spec::{Args, Spec};

/// The refusal a request gets when its policy is not the daemon's.
pub const MISMATCH: &str = "the daemon runs with another policy; stop it first";

/// Reads a `--policy` value: a JSON object, or `@FILE` holding one.
pub fn read(text: &str) -> Result<Value, String> {
    let (text, from) = match text.strip_prefix('@') {
        Some(path) => (
            std::fs::read_to_string(path)
                .map_err(|e| format!("cannot read the policy {path}: {e}"))?,
            format!(" in {path}"),
        ),
        None => (text.to_owned(), String::new()),
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(_) => Err(format!("the policy{from} is not a JSON object")),
        Err(e) => Err(format!("the policy{from} is not JSON: {e}")),
    }
}

/// Checks a policy object against the harness's policy spec.
pub fn check(spec: &Spec, value: &Value) -> Result<Args, String> {
    let Value::Object(fields) = value else {
        return Err("a policy is a JSON object".to_owned());
    };
    spec.check(fields.clone())
        .map_err(|why| format!("the policy: {why}"))
}

/// The empty policy, for a daemon started without one.
pub fn none() -> Value {
    Value::Object(Map::new())
}
