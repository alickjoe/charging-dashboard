//! Volvo GenAI Hub environment presets (port of `genaihub/environments.py`).

use serde_json::{Value, json};

pub const TENANT_ID: &str = "f25493ae-1c98-41d7-8a33-0be75f5fe603";
pub const AUTHORITY: &str = "https://login.microsoftonline.com";

pub const ENV_KEYS: [&str; 2] = ["qa", "prd"];

#[derive(Debug, Clone, PartialEq)]
pub struct GenaihubEnv {
    pub key: String,
    pub label: String,
    pub base_url: String,
    pub client_id: String,
    pub tenant_id: String,
}

#[cfg(test)]
pub(crate) static TEST_AUTHORITY: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn authority() -> String {
    #[cfg(test)]
    if let Some(a) = TEST_AUTHORITY.lock().unwrap().clone() {
        return a;
    }
    AUTHORITY.to_string()
}

impl GenaihubEnv {
    pub fn scope(&self) -> String {
        format!("api://{}/user.access openid profile offline_access", self.client_id)
    }
    pub fn token_url(&self) -> String {
        format!("{}/{}/oauth2/v2.0/token", authority(), self.tenant_id)
    }
    pub fn devicecode_url(&self) -> String {
        format!("{}/{}/oauth2/v2.0/devicecode", authority(), self.tenant_id)
    }
}

fn preset(key: &str) -> Option<(&'static str, &'static str, &'static str)> {
    match key {
        "qa" => Some(("QA", "https://api-gw.genaihub.qa.volvogroup.net", "a18b5274-e7df-4ae7-a9af-b5d200dd200f")),
        "prd" => Some(("PROD", "https://api-gw.genaihub.prd.volvogroup.net", "4fc1162a-2445-40f9-b3fd-0198e3c4f204")),
        _ => None,
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// `get_env`; Err is the Python `ValueError` text.
pub fn get_env(key: &str) -> Result<GenaihubEnv, String> {
    let Some((label, base_url, client_id)) = preset(key) else {
        return Err(format!("unknown GenAI Hub environment: {}", crate::util::pystr::py_repr_str(key)));
    };
    let prefix = format!("AIDBQUERY_GENAIHUB_{}_", key.to_uppercase());
    let base = env_nonempty(&format!("{prefix}BASE_URL")).unwrap_or_else(|| base_url.to_string());
    Ok(GenaihubEnv {
        key: key.to_string(),
        label: label.to_string(),
        base_url: base.trim_end_matches('/').to_string(),
        client_id: env_nonempty(&format!("{prefix}CLIENT_ID")).unwrap_or_else(|| client_id.to_string()),
        tenant_id: TENANT_ID.to_string(),
    })
}

pub fn list_envs() -> Value {
    Value::Array(
        ENV_KEYS
            .iter()
            .map(|k| {
                let e = get_env(k).unwrap();
                json!({"key": k, "label": e.label, "base_url": e.base_url})
            })
            .collect(),
    )
}

/// `tls_verify()`: off when `AIDBQUERY_GENAIHUB_INSECURE_TLS` is 1/true/yes.
pub fn tls_verify() -> bool {
    let v = std::env::var("AIDBQUERY_GENAIHUB_INSECURE_TLS").unwrap_or_default();
    let v = crate::util::pystr::py_strip(&v).to_lowercase();
    !matches!(v.as_str(), "1" | "true" | "yes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets() {
        assert_eq!(get_env("x").unwrap_err(), "unknown GenAI Hub environment: 'x'");
        let e = get_env("prd").unwrap();
        assert_eq!(e.scope(), "api://4fc1162a-2445-40f9-b3fd-0198e3c4f204/user.access openid profile offline_access");
        assert_eq!(e.label, "PROD");
    }
}
