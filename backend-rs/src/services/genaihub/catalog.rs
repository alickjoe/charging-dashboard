//! GenAI Hub model catalog (`GET /modelcatalog/deployments`), port of `genaihub/catalog.py`.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use super::environments::{get_env, tls_verify};
use super::errors::HubError;
use super::oauth::now;
use crate::util::pyval::{py_str, py_truthy};

pub const CACHE_TTL_S: f64 = 300.0;

static EXCLUDE_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(embedding|realtime|transcribe|audio|image|ocr|rerank|document|decision|codex)").unwrap()
});
const DEPRECATED: [&str; 5] = ["gaih-o3", "gaih-o4-mini", "gaih-codex-mini", "gaih-o1", "gaih-o3-mini"];
static NO_TOOLS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^gaih-gpt-6").unwrap());

#[derive(Default)]
pub struct CatalogCache {
    entries: Mutex<HashMap<String, (f64, Vec<Value>)>>,
}

fn get_or_empty<'a>(v: Option<&'a Value>) -> Option<&'a serde_json::Map<String, Value>> {
    match v {
        Some(x) if py_truthy(x) => x.as_object(),
        _ => None,
    }
}

fn str_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(x) if py_truthy(x) => py_str(x),
        _ => String::new(),
    }
}

pub fn filter_deployments(raw: &Value) -> Vec<Value> {
    let mut models: Vec<(bool, bool, String, Value)> = Vec::new();
    let empty = serde_json::Map::new();
    for item in raw.as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
        let Some(item) = item.as_object() else { continue };
        let name = str_or_empty(item.get("name"));
        let props = get_or_empty(item.get("properties")).unwrap_or(&empty);
        let caps = get_or_empty(props.get("capabilities")).unwrap_or(&empty);
        let kind = str_or_empty(item.get("type"));
        if name.is_empty() || kind == "ai-foundry-anthropic" || name.to_lowercase().starts_with("gaih-claude") {
            continue;
        }
        let chat = caps.get("chatCompletion").map(py_str).unwrap_or_else(|| "None".into());
        if chat.to_lowercase() != "true" {
            continue;
        }
        match props.get("provisioningState") {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) if s == "Succeeded" => {}
            _ => continue,
        }
        if DEPRECATED.contains(&name.as_str()) || EXCLUDE_NAME.is_match(&name) {
            continue;
        }
        let max_out = str_or_empty(caps.get("maxOutputToken"));
        let max_output_tokens = if !max_out.is_empty() && max_out.chars().all(|c| c.is_ascii_digit()) {
            max_out
                .trim_start_matches('0')
                .parse::<i64>()
                .map(|n| json!(n))
                .unwrap_or_else(|_| if max_out.trim_start_matches('0').is_empty() { json!(0) } else { Value::Null })
        } else {
            Value::Null
        };
        let onprem = kind == "external";
        let supports = !NO_TOOLS.is_match(&name);
        models.push((
            onprem,
            !supports,
            name.clone(),
            json!({
                "name": name,
                "onprem": onprem,
                "supports_tools": supports,
                "max_output_tokens": max_output_tokens,
            }),
        ));
    }
    models.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    models.into_iter().map(|m| m.3).collect()
}

/// httpx `raise_for_status()` message.
pub fn status_error_message(status: u16, url: &str, location: Option<&str>) -> String {
    let reason = reqwest::StatusCode::from_u16(status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("");
    let kind = match status {
        100..=199 => "Informational response",
        300..=399 => "Redirect response",
        400..=499 => "Client error",
        500..=599 => "Server error",
        _ => "Invalid status code",
    };
    let mut msg = format!("{kind} '{status} {reason}' for url '{url}'\n");
    if (300..400).contains(&status) {
        if let Some(loc) = location {
            msg.push_str(&format!("Redirect location: '{loc}'\n"));
        }
    }
    msg.push_str(&format!(
        "For more information check: https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/{status}"
    ));
    msg
}

impl CatalogCache {
    pub fn clear(&self) {
        self.entries.lock().unwrap().clear();
    }

    pub async fn list_models(&self, env_key: &str, access_token: &str, use_cache: bool) -> Result<Vec<Value>, HubError> {
        if use_cache {
            if let Some((at, models)) = self.entries.lock().unwrap().get(env_key) {
                if now() - at < CACHE_TTL_S {
                    return Ok(models.clone());
                }
            }
        }
        let env = get_env(env_key).map_err(HubError::Other)?;
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(30))
            .danger_accept_invalid_certs(!tls_verify())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| HubError::Other(e.to_string()))?;
        let url = format!("{}/modelcatalog/deployments", env.base_url);
        let resp = client
            .get(&url)
            .header("Authorization", format!("Bearer {access_token}"))
            .send()
            .await
            .map_err(|e| HubError::http(&e))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            return Err(HubError::Http { message: status_error_message(status, &url, loc.as_deref()), timeout: false });
        }
        let text = resp.text().await.map_err(|e| HubError::http(&e))?;
        let raw: Value = serde_json::from_str(&text).map_err(|e| HubError::Other(e.to_string()))?;
        let models = filter_deployments(&raw);
        self.entries.lock().unwrap().insert(env_key.to_string(), (now(), models.clone()));
        Ok(models)
    }
}

pub fn supports_tools(model: &str) -> bool {
    !NO_TOOLS.is_match(model)
}

/// Return an error message for names that can never work, else None.
pub fn validate_model_name(model: &str) -> Option<&'static str> {
    if crate::util::pystr::py_strip(model).to_lowercase().starts_with("gaih-claude") {
        return Some("本期 GenAI Hub 只支持 OpenAI 兼容模型，Claude（gaih-claude-*）暂不支持");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dep(name: &str, kind: &str, caps: Value) -> Value {
        json!({"name": name, "type": kind, "properties": {"capabilities": caps, "provisioningState": "Succeeded"}})
    }

    #[test]
    fn catalog_filter() {
        let raw = json!([
            dep("gaih-gpt-5-1", "ai-foundry", json!({"chatCompletion": "true", "maxOutputToken": "128000"})),
            dep("gaih-gpt-6-sol", "ai-foundry", json!({"chatCompletion": "true"})),
            dep("gaih-claude-opus-5-5", "ai-foundry-anthropic", json!({"chatCompletion": "true"})),
            dep("gaih-text-embedding-3-small", "ai-foundry", json!({"embeddings": "true"})),
            dep("gaih-gpt-5.3-codex", "ai-foundry", json!({"chatCompletion": "false", "responses": "true"})),
            dep("gaih-gpt-realtime", "ai-foundry", json!({"chatCompletion": "true"})),
            dep("gaih-o3", "ai-foundry", json!({"chatCompletion": "true"})),
            dep("granite-4.0-h-small", "external", json!({"chatCompletion": true, "maxOutputToken": 4.5})),
        ]);
        let models = filter_deployments(&raw);
        let names: Vec<&str> = models.iter().map(|m| m["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["gaih-gpt-5-1", "gaih-gpt-6-sol", "granite-4.0-h-small"]);
        assert_eq!(models[2]["onprem"], json!(true));
        assert_eq!(models[1]["supports_tools"], json!(false));
        assert_eq!(models[0]["max_output_tokens"], json!(128000));
        assert_eq!(models[2]["max_output_tokens"], Value::Null);
        assert!(validate_model_name("gaih-claude-opus-5-5").is_some());
        assert!(validate_model_name("gaih-gpt-5-1").is_none());
    }

    #[test]
    fn httpx_status_message() {
        assert_eq!(
            status_error_message(401, "https://x/y", None),
            "Client error '401 Unauthorized' for url 'https://x/y'\nFor more information check: https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/401"
        );
    }
}
