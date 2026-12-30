//! Access-token lifecycle for saved GitHub Copilot configs.
//!
//! OAuth Apps may issue expiring user tokens (8 h access + rotating refresh
//! token; mandatory for apps registered from 2027-01-05). Device-flow tokens
//! refresh without a client secret. A refresh rotates the pair and
//! invalidates the old one, so refreshes are serialised and persisted before
//! use. Non-expiring tokens (no `expires_in`) are used as-is.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};
use tokio::sync::Mutex;

use super::{CopilotError, client_id};
use crate::store::llm_configs;
use crate::util::pyval::py_str;

pub const TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
/// Minimum remaining lifetime for short calls (model list, test, single turn).
pub const SHORT_CALL_SECS: u64 = 600;

static REFRESH_LOCK: Mutex<()> = Mutex::const_new(());

/// Test-only override of [`TOKEN_URL`] (points at a local mock).
#[cfg(test)]
pub static TEST_TOKEN_URL: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn token_url() -> String {
    #[cfg(test)]
    if let Some(url) = TEST_TOKEN_URL.lock().unwrap().clone() {
        return url;
    }
    TOKEN_URL.to_string()
}

#[derive(Debug, Clone, PartialEq)]
pub struct TokenPair {
    pub access: String,
    pub refresh: Option<String>,
    /// Unix seconds; `None` for non-expiring tokens.
    pub expires_at: Option<f64>,
}

pub fn now_epoch() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Token pair from a GitHub `access_token` response, if it carries one.
pub fn parse_token_response(v: &Value, now: f64) -> Option<TokenPair> {
    let access = v.get("access_token").and_then(Value::as_str).filter(|t| !t.is_empty())?;
    let refresh = v.get("refresh_token").and_then(Value::as_str).filter(|t| !t.is_empty());
    let expires_in = v.get("expires_in").and_then(Value::as_f64).filter(|s| *s > 0.0);
    Some(TokenPair {
        access: access.to_string(),
        refresh: refresh.map(str::to_string),
        expires_at: expires_in.map(|s| now + s),
    })
}

/// True when an expiring token has less than `min_valid_secs` left.
pub fn needs_refresh(expires_at: Option<f64>, now: f64, min_valid_secs: u64) -> bool {
    matches!(expires_at, Some(exp) if exp - now < min_valid_secs as f64)
}

fn expires_of(row: &Map<String, Value>) -> Option<f64> {
    row.get("github_token_expires_at").and_then(Value::as_f64).filter(|v| *v > 0.0)
}

fn str_of(row: &Map<String, Value>, k: &str) -> String {
    match row.get(k) {
        Some(Value::Null) | None => String::new(),
        Some(v) => py_str(v),
    }
}

/// Exchange a refresh token for a new pair at `url`.
pub async fn refresh_at(url: &str, client: &str, refresh_token: &str) -> Result<TokenPair, CopilotError> {
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("aidbquery/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("http client");
    let resp = http
        .post(url)
        .header("Accept", "application/json")
        .form(&[("client_id", client), ("grant_type", "refresh_token"), ("refresh_token", refresh_token)])
        .send()
        .await
        .map_err(|e| CopilotError::new("NETWORK", format!("无法连接 GitHub 续期令牌：{e}")))?;
    let body: Value = resp
        .json()
        .await
        .map_err(|e| CopilotError::new("NETWORK", format!("GitHub 续期响应无效：{e}")))?;
    if let Some(pair) = parse_token_response(&body, now_epoch()) {
        return Ok(pair);
    }
    let code = body.get("error").and_then(Value::as_str).unwrap_or("refresh_failed");
    let desc = body.get("error_description").and_then(Value::as_str).unwrap_or(code);
    Err(CopilotError::new(
        if code == "bad_refresh_token" { "LOGIN_REQUIRED" } else { "GITHUB_ERROR" },
        format!("GitHub 令牌续期失败：{desc}"),
    ))
}

/// Usable access token of a decrypted llm_config row, refreshed first when it
/// would expire within `min_valid_secs`. A rejected refresh token signs the
/// config out; network errors leave it untouched.
pub async fn access_token(cfg: &Map<String, Value>, min_valid_secs: u64) -> Result<String, CopilotError> {
    let token = str_of(cfg, "api_key");
    if token.is_empty() {
        return Err(CopilotError::new("LOGIN_REQUIRED", "not signed in"));
    }
    if !needs_refresh(expires_of(cfg), now_epoch(), min_valid_secs) {
        return Ok(token);
    }
    let Some(id) = cfg.get("id").and_then(Value::as_i64) else {
        return Ok(token);
    };

    let _guard = REFRESH_LOCK.lock().await;
    // Another request may have rotated the pair while we waited.
    let row = llm_configs::get_by_id(id)
        .await
        .map_err(|e| CopilotError::new("SDK_ERROR", e.to_string()))?
        .map(llm_configs::decrypt_api_key)
        .ok_or_else(|| CopilotError::new("LOGIN_REQUIRED", "config not found"))?;
    let current = str_of(&row, "api_key");
    if current.is_empty() {
        return Err(CopilotError::new("LOGIN_REQUIRED", "not signed in"));
    }
    if !needs_refresh(expires_of(&row), now_epoch(), min_valid_secs) {
        return Ok(current);
    }
    let refresh = str_of(&row, "github_refresh_token");
    let still_valid = expires_of(&row).is_some_and(|exp| exp > now_epoch() + 60.0);
    if refresh.is_empty() {
        // Without a refresh token keep using what is left of the current one.
        return if still_valid { Ok(current) } else { Err(CopilotError::new("LOGIN_REQUIRED", "GitHub 令牌已过期")) };
    }
    match refresh_at(&token_url(), &client_id(), &refresh).await {
        Ok(pair) => {
            llm_configs::set_copilot_tokens(id, &pair.access, pair.refresh.as_deref(), pair.expires_at, None)
                .await
                .map_err(|e| CopilotError::new("SDK_ERROR", e.to_string()))?;
            tracing::info!("copilot token refreshed for llm_config {}", id);
            Ok(pair.access)
        }
        Err(e) if e.code == "LOGIN_REQUIRED" => {
            tracing::warn!("copilot refresh token rejected for llm_config {}; signing out", id);
            let _ = llm_configs::set_copilot_tokens(id, "", None, None, Some("")).await;
            Err(e)
        }
        // Transient: the current token may still work for a short call.
        Err(e) if still_valid => {
            tracing::warn!("copilot token refresh failed for llm_config {}: {}", id, e.message);
            Ok(current)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Json;
    use serde_json::json;

    #[test]
    fn parses_expiring_and_non_expiring_tokens() {
        let pair = parse_token_response(
            &json!({"access_token": "gho_a", "refresh_token": "ghr_b", "expires_in": 28800}),
            1000.0,
        )
        .unwrap();
        assert_eq!(pair, TokenPair { access: "gho_a".into(), refresh: Some("ghr_b".into()), expires_at: Some(29800.0) });
        let plain = parse_token_response(&json!({"access_token": "gho_a", "token_type": "bearer"}), 1000.0).unwrap();
        assert_eq!((plain.refresh, plain.expires_at), (None, None));
        assert!(parse_token_response(&json!({"error": "authorization_pending"}), 0.0).is_none());
    }

    #[test]
    fn refresh_window() {
        assert!(!needs_refresh(None, 1000.0, 600));
        assert!(!needs_refresh(Some(2000.0), 1000.0, 600));
        assert!(needs_refresh(Some(1500.0), 1000.0, 600));
        assert!(needs_refresh(Some(500.0), 1000.0, 600));
    }

    async fn mock(reply: Value) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let s = seen.clone();
        let app = axum::Router::new().fallback(move |body: String| {
            let (s, reply) = (s.clone(), reply.clone());
            async move {
                s.lock().unwrap().push(body);
                Json(reply)
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/login/oauth/access_token", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (url, seen)
    }

    #[tokio::test]
    async fn refresh_rotates_pair_without_client_secret() {
        let (url, seen) = mock(json!({
            "access_token": "gho_new", "expires_in": 28800,
            "refresh_token": "ghr_new", "refresh_token_expires_in": 15897600,
        }))
        .await;
        let pair = refresh_at(&url, "cid", "ghr_old").await.unwrap();
        assert_eq!((pair.access.as_str(), pair.refresh.as_deref()), ("gho_new", Some("ghr_new")));
        assert!(pair.expires_at.unwrap() > now_epoch() + 28000.0);
        let body = seen.lock().unwrap()[0].clone();
        assert!(body.contains("grant_type=refresh_token") && body.contains("refresh_token=ghr_old"));
        assert!(!body.contains("client_secret"));
    }

    #[tokio::test]
    async fn rejected_refresh_token_requires_login() {
        let (url, _) = mock(json!({"error": "bad_refresh_token", "error_description": "expired"})).await;
        let err = refresh_at(&url, "cid", "ghr_old").await.unwrap_err();
        assert_eq!(err.code, "LOGIN_REQUIRED");
        let (url, _) = mock(json!({"error": "unsupported_grant_type"})).await;
        assert_eq!(refresh_at(&url, "cid", "x").await.unwrap_err().code, "GITHUB_ERROR");
    }

    #[tokio::test]
    async fn non_expiring_token_is_used_without_db() {
        let cfg = json!({"id": 1, "api_key": "gho_plain"}).as_object().unwrap().clone();
        assert_eq!(access_token(&cfg, SHORT_CALL_SECS).await.unwrap(), "gho_plain");
        let empty = json!({"id": 1, "api_key": ""}).as_object().unwrap().clone();
        assert_eq!(access_token(&empty, SHORT_CALL_SECS).await.unwrap_err().code, "LOGIN_REQUIRED");
    }
}
