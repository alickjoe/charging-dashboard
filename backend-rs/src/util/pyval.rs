//! Python semantics for JSON-decoded values (`bool(x)`, `str(x)`, `repr(x)`).

use serde_json::Value;

use crate::util::pystr::py_repr_str;

/// Python truthiness of a `json.loads` result.
pub fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn number_str(n: &serde_json::Number) -> String {
    let s = n.to_string();
    if s.contains(['.', 'e', 'E']) {
        match s.parse::<f64>() {
            Ok(f) => crate::json::py_float_repr(f),
            Err(_) => s,
        }
    } else {
        s
    }
}

/// Python `str(x)`.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// Python `repr(x)`.
pub fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True".into() } else { "False".into() },
        Value::Number(n) => number_str(n),
        Value::String(s) => py_repr_str(s),
        Value::Array(a) => {
            let items: Vec<String> = a.iter().map(py_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(m) => {
            let items: Vec<String> = m.iter().map(|(k, v)| format!("{}: {}", py_repr_str(k), py_repr(v))).collect();
            format!("{{{}}}", items.join(", "))
        }
    }
}

/// `x or default` for an optional JSON value.
pub fn or_str(v: Option<&Value>, default: &str) -> String {
    match v {
        Some(x) if py_truthy(x) => py_str(x),
        _ => default.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repr_values() {
        assert_eq!(py_str(&json!({"a": [1, 2.0, true, null, "x'"]})), "{'a': [1, 2.0, True, None, \"x'\"]}");
        assert!(!py_truthy(&json!(0)));
        assert!(py_truthy(&json!("0")));
    }
}
