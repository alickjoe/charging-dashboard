//! Structured errors for GenAI Hub authentication (port of `genaihub/errors.py`).

use serde_json::{Map, Value};

use crate::util::pystr::{py_head, py_splitlines};
use crate::util::pyval::{or_str, py_str};

/// Authentication failure with a stable `code` the UI can translate.
#[derive(Debug, Clone, PartialEq)]
pub struct GenaihubAuthError {
    pub code: String,
    pub message: String,
}

impl GenaihubAuthError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into() }
    }
}

impl std::fmt::Display for GenaihubAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for GenaihubAuthError {}

pub const LOGIN_REQUIRED_MESSAGE: &str = "GenAI Hub 登录已失效，请在「AI 配置」页重新登录";

/// `LoginRequired()`.
pub fn login_required() -> GenaihubAuthError {
    GenaihubAuthError::new("LOGIN_REQUIRED", LOGIN_REQUIRED_MESSAGE)
}

/// Any failure of a GenAI Hub operation: a structured auth error, or any
/// other Python exception (rendered as `str(exc)`).
#[derive(Debug, Clone)]
pub enum HubError {
    Auth(GenaihubAuthError),
    /// An `httpx.HTTPError` (transport failure or `raise_for_status`);
    /// `timeout` marks `httpx.TimeoutException`.
    Http { message: String, timeout: bool },
    Other(String),
}

impl HubError {
    pub fn http(e: &reqwest::Error) -> Self {
        HubError::Http { message: e.to_string(), timeout: e.is_timeout() }
    }
}

impl std::fmt::Display for HubError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HubError::Auth(e) => f.write_str(&e.message),
            HubError::Http { message, .. } => f.write_str(message),
            HubError::Other(s) => f.write_str(s),
        }
    }
}
impl std::error::Error for HubError {}

impl From<GenaihubAuthError> for HubError {
    fn from(e: GenaihubAuthError) -> Self {
        HubError::Auth(e)
    }
}

const AADSTS_CODES: [(&str, &str); 10] = [
    ("AADSTS50126", "CREDENTIALS"),
    ("AADSTS50076", "MFA_REQUIRED"),
    ("AADSTS50079", "MFA_REQUIRED"),
    ("AADSTS53003", "MFA_REQUIRED"),
    ("AADSTS500011", "SCOPE_MISMATCH"),
    ("AADSTS7000218", "CLIENT_UNSUPPORTED"),
    ("AADSTS700016", "CLIENT_UNSUPPORTED"),
    ("AADSTS50034", "CREDENTIALS"),
    ("AADSTS50053", "ACCOUNT_LOCKED"),
    ("AADSTS50055", "PASSWORD_EXPIRED"),
];

/// Turn an Entra ID token-endpoint error body into a `GenaihubAuthError`.
pub fn map_aad_error(payload: &Map<String, Value>, default: &str) -> GenaihubAuthError {
    let desc = match payload.get("error_description") {
        Some(v) if crate::util::pyval::py_truthy(v) => py_str(v),
        _ => or_str(payload.get("error"), "unknown error"),
    };
    let first_line = py_head(py_splitlines(&desc).first().map(String::as_str).unwrap_or(""), 300);
    let head40 = py_head(&desc, 40);
    for (aadsts, code) in AADSTS_CODES {
        let pat = format!("{aadsts}:");
        if desc.starts_with(&pat) || head40.contains(&pat) {
            return GenaihubAuthError::new(code, first_line);
        }
    }
    if payload.get("error") == Some(&Value::String("invalid_grant".into())) {
        return GenaihubAuthError::new("INVALID_GRANT", first_line);
    }
    GenaihubAuthError::new(default, first_line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn m(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn aad_error_mapping() {
        let e = map_aad_error(
            &m(json!({"error": "invalid_grant", "error_description": "AADSTS50076: Due to ... MFA"})),
            "AAD_ERROR",
        );
        assert_eq!(e.code, "MFA_REQUIRED");
        assert_eq!(
            map_aad_error(&m(json!({"error": "invalid_grant", "error_description": "AADSTS70043: x"})), "AAD_ERROR").code,
            "INVALID_GRANT"
        );
        let e = map_aad_error(&m(json!({"error": "x", "error_description": "Trace: AADSTS50126: bad\nline2"})), "D");
        assert_eq!((e.code.as_str(), e.message.as_str()), ("CREDENTIALS", "Trace: AADSTS50126: bad"));
        let e = map_aad_error(&m(json!({})), "DEVICE_CODE");
        assert_eq!((e.code.as_str(), e.message.as_str()), ("DEVICE_CODE", "unknown error"));
    }
}
