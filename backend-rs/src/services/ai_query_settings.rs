//! App-level (model-agnostic) AI query settings (port of `services/ai_query_settings.py`).
//!
//! Only customized keys are persisted in `app_settings` under the `ai_query.`
//! prefix; defaults live here.

use serde_json::{Map, Value, json};

use crate::store;

pub const SETTINGS_PREFIX: &str = "ai_query.";

/// Setting names in declaration order (`AI_QUERY_SETTINGS_DEFAULTS`).
pub const NAMES: [&str; 8] = [
    "max_rounds",
    "max_tokens",
    "request_timeout_sec",
    "max_result_rows",
    "auto_continue_rounds",
    "max_history_messages",
    "max_tool_calls",
    "max_query_seconds",
];

/// Inclusive bounds (`AI_QUERY_SETTINGS_BOUNDS`).
pub fn bounds(name: &str) -> (i64, i64) {
    match name {
        "max_rounds" => (1, 2000),
        "max_tokens" => (1, 32768),
        "request_timeout_sec" => (10, 1800),
        "max_result_rows" => (10, 1000),
        "auto_continue_rounds" => (0, 5),
        "max_history_messages" => (0, 200),
        "max_tool_calls" => (10, 3000),
        "max_query_seconds" => (60, 7200),
        _ => (i64::MIN, i64::MAX),
    }
}

/// Effective settings.
#[derive(Debug, Clone, PartialEq)]
pub struct AiQuerySettings {
    pub max_rounds: i64,
    pub max_tokens: Option<i64>,
    pub request_timeout_sec: i64,
    pub max_result_rows: i64,
    pub auto_continue_rounds: i64,
    pub max_history_messages: i64,
    pub max_tool_calls: i64,
    pub max_query_seconds: i64,
}

impl Default for AiQuerySettings {
    fn default() -> Self {
        Self {
            max_rounds: 500,
            max_tokens: None,
            request_timeout_sec: 120,
            max_result_rows: 100,
            auto_continue_rounds: 1,
            max_history_messages: 20,
            max_tool_calls: 150,
            max_query_seconds: 900,
        }
    }
}

impl AiQuerySettings {
    fn set(&mut self, name: &str, v: i64) {
        match name {
            "max_rounds" => self.max_rounds = v,
            "max_tokens" => self.max_tokens = Some(v),
            "request_timeout_sec" => self.request_timeout_sec = v,
            "max_result_rows" => self.max_result_rows = v,
            "auto_continue_rounds" => self.auto_continue_rounds = v,
            "max_history_messages" => self.max_history_messages = v,
            "max_tool_calls" => self.max_tool_calls = v,
            "max_query_seconds" => self.max_query_seconds = v,
            _ => {}
        }
    }

    pub fn get(&self, name: &str) -> Option<i64> {
        match name {
            "max_rounds" => Some(self.max_rounds),
            "max_tokens" => self.max_tokens,
            "request_timeout_sec" => Some(self.request_timeout_sec),
            "max_result_rows" => Some(self.max_result_rows),
            "auto_continue_rounds" => Some(self.auto_continue_rounds),
            "max_history_messages" => Some(self.max_history_messages),
            "max_tool_calls" => Some(self.max_tool_calls),
            "max_query_seconds" => Some(self.max_query_seconds),
            _ => None,
        }
    }

    /// JSON object in declaration order.
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        for n in NAMES {
            m.insert(n.into(), self.get(n).map(|v| json!(v)).unwrap_or(Value::Null));
        }
        Value::Object(m)
    }
}

pub fn defaults_json() -> Value {
    AiQuerySettings::default().to_json()
}

pub fn clamp(name: &str, value: i64) -> i64 {
    let (lo, hi) = bounds(name);
    value.clamp(lo, hi)
}

/// Clamp an arbitrarily large Python int given as sign + decimal digits.
fn clamp_big(name: &str, neg: bool, digits: &str) -> i64 {
    let (lo, hi) = bounds(name);
    let trimmed = digits.trim_start_matches('0');
    let v: i128 = if trimmed.len() > 30 {
        if neg { i128::MIN } else { i128::MAX }
    } else {
        let n: i128 = if trimmed.is_empty() { 0 } else { trimmed.parse().unwrap_or(i128::MAX) };
        if neg { -n } else { n }
    };
    v.clamp(lo as i128, hi as i128) as i64
}

/// Python `int(str)`: surrounding whitespace, optional sign, digits with
/// single underscores between digits. Returns `(negative, digits)`.
fn py_int_parse(raw: &str) -> Option<(bool, String)> {
    let t = crate::util::pystr::py_strip(raw);
    let (neg, body) = match t.chars().next() {
        Some('-') => (true, &t[1..]),
        Some('+') => (false, &t[1..]),
        _ => (false, t),
    };
    if body.is_empty() || body.starts_with('_') || body.ends_with('_') || body.contains("__") {
        return None;
    }
    let mut digits = String::new();
    for c in body.chars() {
        if c == '_' {
            continue;
        }
        let d = c.to_digit(10)?;
        digits.push(char::from_digit(d, 10).unwrap());
    }
    Some((neg, digits))
}

/// `_parse_stored`. A non-integer `max_tokens` propagates (Python ValueError).
pub fn parse_stored(raw: &[(String, String)]) -> Result<Vec<(&'static str, i64)>, String> {
    let mut out = Vec::new();
    for name in NAMES {
        let key = format!("{SETTINGS_PREFIX}{name}");
        let Some((_, raw_value)) = raw.iter().find(|(k, _)| *k == key) else { continue };
        if name == "max_tokens" {
            let text = crate::util::pystr::py_strip(raw_value);
            if text.is_empty() {
                continue;
            }
            match py_int_parse(text) {
                Some((neg, d)) => out.push((name, clamp_big(name, neg, &d))),
                None => {
                    return Err(format!(
                        "invalid literal for int() with base 10: {}",
                        crate::util::pystr::py_repr_str(text)
                    ));
                }
            }
            continue;
        }
        match py_int_parse(raw_value) {
            Some((neg, d)) => out.push((name, clamp_big(name, neg, &d))),
            None => tracing::warn!("ignoring invalid ai_query setting {name}={raw_value:?}"),
        }
    }
    Ok(out)
}

/// `load_ai_query_settings`.
pub async fn load() -> anyhow::Result<AiQuerySettings> {
    let raw = match store::settings::get_all(Some(SETTINGS_PREFIX)).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("failed to load ai_query settings, using defaults: {e}");
            Vec::new()
        }
    };
    let mut eff = AiQuerySettings::default();
    for (name, v) in parse_stored(&raw).map_err(anyhow::Error::msg)? {
        eff.set(name, v);
    }
    Ok(eff)
}

/// `save_ai_query_settings`: `None` clears the override.
pub async fn save(patch: Vec<(String, Option<i64>)>) -> anyhow::Result<AiQuerySettings> {
    let mut to_upsert: Vec<(String, String)> = Vec::new();
    let mut to_delete: Vec<String> = Vec::new();
    for (name, value) in patch {
        if !NAMES.contains(&name.as_str()) {
            continue;
        }
        let key = format!("{SETTINGS_PREFIX}{name}");
        match value {
            None => to_delete.push(key),
            Some(v) => {
                let s = clamp(&name, v).to_string();
                if let Some(e) = to_upsert.iter_mut().find(|(k, _)| *k == key) {
                    e.1 = s;
                } else {
                    to_upsert.push((key, s));
                }
            }
        }
    }
    if !to_delete.is_empty() {
        store::settings::delete_many(to_delete).await?;
    }
    if !to_upsert.is_empty() {
        store::settings::upsert_many(to_upsert).await?;
    }
    load().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kv(k: &str, v: &str) -> (String, String) {
        (format!("{SETTINGS_PREFIX}{k}"), v.to_string())
    }

    #[test]
    fn parse_and_clamp() {
        let raw = vec![
            kv("max_rounds", " 5_000 "),
            kv("max_tokens", "  "),
            kv("request_timeout_sec", "abc"),
            kv("max_result_rows", "-3"),
            kv("max_tool_calls", "99999999999999999999999999999999999999"),
        ];
        let p = parse_stored(&raw).unwrap();
        assert_eq!(p, vec![("max_rounds", 2000), ("max_result_rows", 10), ("max_tool_calls", 3000)]);
        assert!(parse_stored(&[kv("max_tokens", "x")]).is_err());
        assert_eq!(parse_stored(&[kv("max_tokens", "0")]).unwrap(), vec![("max_tokens", 1)]);
        assert!(parse_stored(&[kv("max_rounds", "1__0")]).unwrap().is_empty());
    }

    #[test]
    fn defaults_order_and_bounds() {
        assert_eq!(
            crate::json::dumps(&defaults_json(), crate::json::RESPONSE),
            "{\"max_rounds\":500,\"max_tokens\":null,\"request_timeout_sec\":120,\"max_result_rows\":100,\"auto_continue_rounds\":1,\"max_history_messages\":20,\"max_tool_calls\":150,\"max_query_seconds\":900}"
        );
        assert_eq!(clamp("auto_continue_rounds", 9), 5);
        assert_eq!(clamp("max_query_seconds", 1), 60);
    }
}
