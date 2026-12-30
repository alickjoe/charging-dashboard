//! GitHub OAuth device flow (RFC 8628) for the Copilot provider.
//!
//! `start` asks GitHub for a user code and polls for the token in the
//! background; the UI polls [`LoginStore::status`]. A finished login keeps its
//! token in memory only until it is saved into an llm_config (the login is
//! then consumed) or its 30-minute TTL passes.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::auth::{TokenPair, now_epoch, parse_token_response};
use super::{CopilotError, client_id, sidecar};
use crate::app::SharedState;

const DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
const TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const USER_URL: &str = "https://api.github.com/user";
const SCOPE: &str = "read:user";
const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// Pending and finished logins are forgotten after this long.
const LOGIN_TTL: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    Pending,
    LoadingModels,
    Ready,
    Failed,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Phase::Pending => "pending",
            Phase::LoadingModels => "loading_models",
            Phase::Ready => "ready",
            Phase::Failed => "failed",
        }
    }
}

struct Login {
    created: Instant,
    expires_at: Instant,
    phase: Phase,
    user_code: String,
    verification_uri: String,
    token: Option<TokenPair>,
    login: String,
    models: Vec<Value>,
    models_error: Option<String>,
    error: Option<CopilotError>,
}

#[derive(Default)]
pub struct LoginStore {
    inner: Mutex<HashMap<String, Login>>,
}

impl LoginStore {
    fn purge(map: &mut HashMap<String, Login>) {
        map.retain(|_, l| l.created.elapsed() < LOGIN_TTL);
    }

    fn update(&self, id: &str, f: impl FnOnce(&mut Login)) -> bool {
        let mut map = self.inner.lock().unwrap();
        match map.get_mut(id) {
            Some(l) => {
                f(l);
                true
            }
            None => false,
        }
    }

    fn fail(&self, id: &str, err: CopilotError) {
        tracing::warn!("copilot login {} failed: [{}] {}", id, err.code, err.message);
        self.update(id, |l| {
            l.phase = Phase::Failed;
            l.error = Some(err);
        });
    }

    fn alive(&self, id: &str) -> bool {
        self.inner.lock().unwrap().contains_key(id)
    }

    /// UI view of a login; never includes the token.
    pub fn status(&self, id: &str) -> Option<Value> {
        let mut map = self.inner.lock().unwrap();
        Self::purge(&mut map);
        let l = map.get(id)?;
        let expires_in = l.expires_at.saturating_duration_since(Instant::now()).as_secs();
        Some(json!({
            "status": l.phase.as_str(),
            "user_code": l.user_code,
            "verification_uri": l.verification_uri,
            "expires_in": expires_in,
            "login": l.login,
            "models": l.models,
            "models_error": l.models_error,
            "error": l.error.as_ref().map(CopilotError::to_json),
        }))
    }

    /// `(tokens, github login)` of a finished, unexpired login. Call
    /// [`LoginStore::cancel`] once it is saved so the login can't be redeemed again.
    pub fn token(&self, id: &str) -> Option<(TokenPair, String)> {
        let mut map = self.inner.lock().unwrap();
        Self::purge(&mut map);
        let l = map.get(id)?;
        if l.phase != Phase::Ready {
            return None;
        }
        Some((l.token.clone()?, l.login.clone()))
    }

    /// Forget a login (stops its background poll and drops its token).
    pub fn cancel(&self, id: &str) {
        self.inner.lock().unwrap().remove(id);
    }
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("aidbquery/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("http client")
}

fn network_error(e: reqwest::Error) -> CopilotError {
    CopilotError::new("NETWORK", format!("无法连接 GitHub：{e}"))
}

async fn post_form(client: &reqwest::Client, url: &str, form: &[(&str, &str)]) -> Result<Value, CopilotError> {
    let resp = client
        .post(url)
        .header("Accept", "application/json")
        .form(form)
        .send()
        .await
        .map_err(network_error)?;
    let status = resp.status();
    let text = resp.text().await.map_err(network_error)?;
    match serde_json::from_str::<Value>(&text) {
        Ok(v @ Value::Object(_)) => Ok(v),
        _ => Err(CopilotError::new(
            "GITHUB_ERROR",
            format!("GitHub 返回 HTTP {}：{}", status.as_u16(), crate::util::pystr::py_head(&text, 200)),
        )),
    }
}

/// Map a device-flow `error` field to a user-facing failure.
pub fn oauth_error(code: &str, description: &str) -> CopilotError {
    let message = match code {
        "expired_token" => "验证码已过期，请重新登录".to_string(),
        "access_denied" => "已在 GitHub 拒绝授权".to_string(),
        "device_flow_disabled" => "该 GitHub OAuth App 未启用 Device Flow".to_string(),
        "incorrect_client_credentials" => "GitHub OAuth App Client ID 无效".to_string(),
        _ if description.is_empty() => code.to_string(),
        _ => description.to_string(),
    };
    CopilotError::new(&code.to_uppercase(), message)
}

async fn github_login(client: &reqwest::Client, token: &str) -> Result<String, CopilotError> {
    let resp = client
        .get(USER_URL)
        .header("Accept", "application/vnd.github+json")
        .bearer_auth(token)
        .send()
        .await
        .map_err(network_error)?;
    if !resp.status().is_success() {
        return Err(CopilotError::new("GITHUB_ERROR", format!("读取 GitHub 用户失败：HTTP {}", resp.status().as_u16())));
    }
    let user: Value = resp.json().await.map_err(network_error)?;
    Ok(user.get("login").and_then(Value::as_str).unwrap_or("").to_string())
}

/// Request a device code and start polling in the background.
pub async fn start(state: SharedState) -> Result<Value, CopilotError> {
    let client = http();
    let id = client_id();
    let resp = post_form(&client, DEVICE_CODE_URL, &[("client_id", &id), ("scope", SCOPE)]).await?;
    if let Some(err) = resp.get("error").and_then(Value::as_str) {
        let desc = resp.get("error_description").and_then(Value::as_str).unwrap_or("");
        return Err(oauth_error(err, desc));
    }
    let s = |k: &str| resp.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let (device_code, user_code, verification_uri) = (s("device_code"), s("user_code"), s("verification_uri"));
    if device_code.is_empty() || user_code.is_empty() {
        return Err(CopilotError::new("GITHUB_ERROR", "GitHub 未返回设备验证码"));
    }
    let expires_in = resp.get("expires_in").and_then(Value::as_u64).unwrap_or(900);
    let interval = resp.get("interval").and_then(Value::as_u64).unwrap_or(5).max(1);
    let login_id = uuid::Uuid::new_v4().simple().to_string();
    let now = Instant::now();
    {
        let mut map = state.copilot.logins.inner.lock().unwrap();
        LoginStore::purge(&mut map);
        map.insert(
            login_id.clone(),
            Login {
                created: now,
                expires_at: now + Duration::from_secs(expires_in),
                phase: Phase::Pending,
                user_code: user_code.clone(),
                verification_uri: verification_uri.clone(),
                token: None,
                login: String::new(),
                models: Vec::new(),
                models_error: None,
                error: None,
            },
        );
    }
    tracing::info!("copilot login {} started (expires_in={}s interval={}s)", login_id, expires_in, interval);
    let bg_id = login_id.clone();
    tokio::spawn(async move { poll(state, bg_id, device_code, interval, expires_in).await });
    Ok(json!({
        "login_id": login_id,
        "user_code": user_code,
        "verification_uri": verification_uri,
        "expires_in": expires_in,
        "interval": interval,
    }))
}

async fn poll(state: SharedState, id: String, device_code: String, mut interval: u64, expires_in: u64) {
    let client = http();
    let deadline = Instant::now() + Duration::from_secs(expires_in);
    let cid = client_id();
    let logins = &state.copilot.logins;
    let token = loop {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        if !logins.alive(&id) {
            return;
        }
        if Instant::now() >= deadline {
            logins.fail(&id, oauth_error("expired_token", ""));
            return;
        }
        let form = [("client_id", cid.as_str()), ("device_code", device_code.as_str()), ("grant_type", GRANT_TYPE)];
        let resp = match post_form(&client, TOKEN_URL, &form).await {
            Ok(r) => r,
            // Transient network trouble: keep polling until the code expires.
            Err(e) if e.code == "NETWORK" => continue,
            Err(e) => {
                logins.fail(&id, e);
                return;
            }
        };
        if let Some(pair) = parse_token_response(&resp, now_epoch()) {
            break pair;
        }
        match resp.get("error").and_then(Value::as_str).unwrap_or("") {
            "authorization_pending" => {}
            "slow_down" => interval = resp.get("interval").and_then(Value::as_u64).unwrap_or(interval + 5),
            err => {
                let desc = resp.get("error_description").and_then(Value::as_str).unwrap_or("");
                logins.fail(&id, oauth_error(err, desc));
                return;
            }
        }
    };

    let login = match github_login(&client, &token.access).await {
        Ok(l) => l,
        Err(e) => {
            logins.fail(&id, e);
            return;
        }
    };
    tracing::info!(
        "copilot login {} authorized as {} (expiring={})",
        id,
        login,
        token.expires_at.is_some()
    );
    let access = token.access.clone();
    let alive = logins.update(&id, |l| {
        l.phase = Phase::LoadingModels;
        l.login = login.clone();
        l.token = Some(token);
    });
    if !alive {
        return;
    }
    let (models, models_error) = match sidecar::list_models(&access).await {
        Ok((_, m)) => (m, None),
        Err(e) => (Vec::new(), Some(e.user_message())),
    };
    logins.update(&id, |l| {
        l.phase = Phase::Ready;
        l.models = models;
        l.models_error = models_error;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_errors_are_actionable() {
        assert_eq!(oauth_error("access_denied", "").code, "ACCESS_DENIED");
        assert!(oauth_error("expired_token", "x").message.contains("过期"));
        assert_eq!(oauth_error("weird", "described").message, "described");
        assert_eq!(oauth_error("weird", "").message, "weird");
    }

    #[test]
    fn status_never_exposes_token() {
        let store = LoginStore::default();
        let now = Instant::now();
        store.inner.lock().unwrap().insert(
            "a".into(),
            Login {
                created: now,
                expires_at: now + Duration::from_secs(60),
                phase: Phase::Ready,
                user_code: "ABCD-1234".into(),
                verification_uri: "https://github.com/login/device".into(),
                token: Some(TokenPair { access: "gho_secret".into(), refresh: None, expires_at: None }),
                login: "octo".into(),
                models: vec![],
                models_error: None,
                error: None,
            },
        );
        let view = store.status("a").unwrap();
        assert!(!view.to_string().contains("gho_secret"));
        assert_eq!(view["status"], "ready");
        assert_eq!(store.token("a").map(|(t, l)| (t.access, l)), Some(("gho_secret".into(), "octo".into())));
        store.cancel("a");
        assert!(store.status("a").is_none());
    }

    #[test]
    fn expired_logins_cannot_be_redeemed() {
        let Some(old) = Instant::now().checked_sub(LOGIN_TTL + Duration::from_secs(1)) else { return };
        let store = LoginStore::default();
        store.inner.lock().unwrap().insert(
            "old".into(),
            Login {
                created: old,
                expires_at: old,
                phase: Phase::Ready,
                user_code: String::new(),
                verification_uri: String::new(),
                token: Some(TokenPair { access: "gho_secret".into(), refresh: None, expires_at: None }),
                login: "octo".into(),
                models: vec![],
                models_error: None,
                error: None,
            },
        );
        assert!(store.token("old").is_none());
        assert!(store.status("old").is_none());
    }
}
