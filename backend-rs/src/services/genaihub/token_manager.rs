//! In-memory access tokens + persisted refresh tokens for GenAI Hub
//! (port of `genaihub/token_manager.py`).
//!
//! One login is shared by every LLM config with the same environment + account.
//! Access tokens never touch disk; refresh tokens are encrypted in SQLite.
//! The headless browser login is never triggered implicitly by a query.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use super::environments::{GenaihubEnv, get_env};
use super::errors::{GenaihubAuthError, HubError, login_required};
use super::oauth::{self, DEVICE_LOGIN_TIMEOUT_S, DeviceLoginDeps, TokenSet};
use crate::store;
use crate::util::pyval::{py_str, py_truthy};

pub const REFRESH_MARGIN_S: f64 = 300.0;

#[derive(Debug, Clone, Default)]
pub struct TokenState {
    pub token: Option<TokenSet>,
    pub last_error_code: String,
    pub last_error_message: String,
}

#[derive(Default)]
pub struct TokenManager {
    states: Mutex<HashMap<String, TokenState>>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Device-code flow dependencies (tests inject a fake browser).
    pub device_deps: Mutex<Option<DeviceLoginDeps>>,
}

pub fn cache_key(env_key: &str, username: &str) -> String {
    format!("{env_key}|{}", crate::util::pystr::py_strip(username).to_lowercase())
}

fn field(cfg: &Map<String, Value>, k: &str) -> String {
    match cfg.get(k) {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    }
}

pub fn key_of(cfg: &Map<String, Value>) -> String {
    cache_key(&field(cfg, "genaihub_env"), &field(cfg, "aad_username"))
}

/// `get_env(cfg["genaihub_env"])`.
pub fn env_of(cfg: &Map<String, Value>) -> Result<GenaihubEnv, HubError> {
    match cfg.get("genaihub_env") {
        Some(Value::String(s)) => get_env(s).map_err(HubError::Other),
        Some(v) => Err(HubError::Other(format!(
            "unknown GenAI Hub environment: {}",
            crate::util::pyval::py_repr(v)
        ))),
        None => Err(HubError::Other("'genaihub_env'".into())),
    }
}

fn store_err(e: anyhow::Error) -> HubError {
    HubError::Other(e.to_string())
}

impl TokenManager {
    fn lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks.lock().unwrap().entry(key.to_string()).or_default().clone()
    }

    fn with_state<T>(&self, key: &str, f: impl FnOnce(&mut TokenState) -> T) -> T {
        let mut states = self.states.lock().unwrap();
        f(states.entry(key.to_string()).or_default())
    }

    /// Test/maintenance hook: set the in-memory token of a key.
    pub fn set_token(&self, key: &str, token: Option<TokenSet>) {
        self.with_state(key, |st| st.token = token);
    }

    pub fn state(&self, key: &str) -> Option<TokenState> {
        self.states.lock().unwrap().get(key).cloned()
    }

    pub fn clear(&self) {
        self.states.lock().unwrap().clear();
        self.locks.lock().unwrap().clear();
    }

    fn record_error(&self, key: &str, exc: &GenaihubAuthError) {
        self.with_state(key, |st| {
            st.last_error_code = exc.code.clone();
            st.last_error_message = exc.message.clone();
        });
    }

    async fn store_token(&self, key: &str, token: &TokenSet) -> Result<(), HubError> {
        self.with_state(key, |st| {
            st.token = Some(token.clone());
            st.last_error_code.clear();
            st.last_error_message.clear();
        });
        if !token.refresh_token.is_empty() {
            store::aad_tokens::put(key, &token.refresh_token, &token.account).await.map_err(store_err)?;
        }
        Ok(())
    }

    /// Return a valid access token for a decrypted GenAI Hub config row.
    pub async fn get_token(&self, cfg: &Map<String, Value>) -> Result<String, HubError> {
        let key = key_of(cfg);
        let env = env_of(cfg)?;
        let lock = self.lock(&key);
        let _guard = lock.lock().await;

        let current = self.with_state(&key, |st| st.token.clone());
        if let Some(t) = &current {
            if t.expires_at - oauth::now() > REFRESH_MARGIN_S {
                return Ok(t.access_token.clone());
            }
        }

        let mut refresh_token = current.as_ref().map(|t| t.refresh_token.clone()).unwrap_or_default();
        if refresh_token.is_empty() {
            let cached = store::aad_tokens::get(&key).await.map_err(store_err)?;
            refresh_token = cached.map(|r| store::s(&r, "refresh_token")).unwrap_or_default();
        }
        if !refresh_token.is_empty() {
            match oauth::refresh(&env, &refresh_token).await {
                Ok(token) => {
                    self.store_token(&key, &token).await?;
                    tracing::info!("genaihub: token refreshed env={}", env.key);
                    return Ok(token.access_token);
                }
                Err(HubError::Auth(exc)) => {
                    tracing::warn!("genaihub: refresh failed env={} code={}", env.key, exc.code);
                    if exc.code == "INVALID_GRANT" || exc.code == "MFA_REQUIRED" {
                        self.with_state(&key, |st| st.token = None);
                        store::aad_tokens::delete(&key).await.map_err(store_err)?;
                    } else {
                        self.record_error(&key, &exc);
                        return Err(HubError::Auth(exc));
                    }
                }
                Err(other) => return Err(other),
            }
        }

        if cfg.get("auth_mode").and_then(Value::as_str) == Some("ropc") {
            let username = field(cfg, "aad_username");
            let password = field(cfg, "aad_password");
            let token = match oauth::ropc_login(&env, &username, &password).await {
                Ok(t) => t,
                Err(HubError::Auth(exc)) => {
                    self.record_error(&key, &exc);
                    return Err(HubError::Auth(exc));
                }
                Err(other) => return Err(other),
            };
            self.store_token(&key, &token).await?;
            return Ok(token.access_token);
        }

        let exc = login_required();
        self.record_error(&key, &exc);
        Err(HubError::Auth(exc))
    }

    /// Explicit interactive login (may start a headless browser).
    pub async fn login(
        &self,
        env_key: &str,
        auth_mode: &str,
        username: &str,
        password: &str,
        totp_secret: &str,
    ) -> Result<TokenSet, HubError> {
        let env = get_env(env_key).map_err(HubError::Other)?;
        let key = cache_key(env_key, username);
        if username.is_empty() || password.is_empty() {
            return Err(GenaihubAuthError::new("CONFIG", "请填写账号和密码").into());
        }
        let lock = self.lock(&key);
        let _guard = lock.lock().await;
        let result = match auth_mode {
            "ropc" => oauth::ropc_login(&env, username, password).await,
            "device_browser" => {
                let deps = self.device_deps.lock().unwrap().clone().unwrap_or_default();
                oauth::device_code_browser_login(&env, username, password, totp_secret, DEVICE_LOGIN_TIMEOUT_S, &deps)
                    .await
            }
            other => Err(GenaihubAuthError::new("CONFIG", format!("未知登录方式：{other}")).into()),
        };
        let token = match result {
            Ok(t) => t,
            Err(HubError::Auth(exc)) => {
                self.record_error(&key, &exc);
                return Err(HubError::Auth(exc));
            }
            Err(other) => return Err(other),
        };
        self.store_token(&key, &token).await?;
        tracing::info!("genaihub: login ok env={env_key} mode={auth_mode}");
        Ok(token)
    }

    /// Drop the cached access token (e.g. after a 401); the refresh token stays.
    pub fn invalidate(&self, cfg: &Map<String, Value>) {
        let key = key_of(cfg);
        if let Some(st) = self.states.lock().unwrap().get_mut(&key) {
            if let Some(t) = st.token.as_mut() {
                t.expires_at = 0.0;
            }
        }
    }

    pub async fn logout(&self, env_key: &str, username: &str) -> anyhow::Result<()> {
        let key = cache_key(env_key, username);
        let lock = self.lock(&key);
        let _guard = lock.lock().await;
        self.states.lock().unwrap().remove(&key);
        store::aad_tokens::delete(&key).await
    }

    pub async fn status(&self, env_key: &str, username: &str) -> anyhow::Result<Value> {
        let key = cache_key(env_key, username);
        let st = self.state(&key).unwrap_or_default();
        let cached = store::aad_tokens::get(&key).await?;
        let token = st.token.as_ref();
        let expires_at = token.map(|t| t.expires_at).filter(|e| *e > oauth::now());
        let logged_in = expires_at.map(|e| e != 0.0).unwrap_or(false)
            || token.map(|t| !t.refresh_token.is_empty()).unwrap_or(false)
            || cached.as_ref().map(|r| !r.is_empty()).unwrap_or(false);
        let token_account = token.map(|t| t.account.clone()).unwrap_or_default();
        let account = if !token_account.is_empty() {
            json!(token_account)
        } else {
            cached.as_ref().and_then(|r| r.get("account")).cloned().unwrap_or_else(|| json!(""))
        };
        let opt = |s: &str| if s.is_empty() { Value::Null } else { json!(s) };
        Ok(json!({
            "logged_in": logged_in,
            "account": account,
            "expires_at": expires_at.map(crate::json::float).unwrap_or(Value::Null),
            "last_error_code": opt(&st.last_error_code),
            "last_error_message": opt(&st.last_error_message),
        }))
    }
}
