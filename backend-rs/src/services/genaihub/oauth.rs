//! Entra ID token acquisition for GenAI Hub: ROPC, refresh, device code + browser
//! (port of `genaihub/oauth.py`).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Map, Value};
use tokio::sync::watch;

use super::environments::GenaihubEnv;
use super::errors::{GenaihubAuthError, HubError, map_aad_error};
use crate::util::pystr::py_head;
use crate::util::pyval::{py_str, py_truthy};

pub const DEVICE_LOGIN_TIMEOUT_S: i64 = 180;

#[derive(Debug, Clone, PartialEq)]
pub struct TokenSet {
    pub access_token: String,
    /// Epoch seconds (`time.time()` based).
    pub expires_at: f64,
    pub refresh_token: String,
    pub account: String,
}

impl TokenSet {
    pub fn new(access_token: &str, expires_at: f64, refresh_token: &str) -> Self {
        Self {
            access_token: access_token.into(),
            expires_at,
            refresh_token: refresh_token.into(),
            account: String::new(),
        }
    }
}

/// `time.time()`.
pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Account name from the (unverified) JWT payload.
pub fn account_from_jwt(token: &str) -> String {
    let Some(payload) = token.split('.').nth(1) else { return String::new() };
    let cleaned: String = payload.chars().filter(|c| *c != '=').collect();
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    let Ok(bytes) = engine.decode(cleaned.as_bytes()) else { return String::new() };
    let Ok(Value::Object(claims)) = serde_json::from_slice::<Value>(&bytes) else { return String::new() };
    for k in ["upn", "preferred_username", "unique_name"] {
        if let Some(v) = claims.get(k) {
            if py_truthy(v) {
                return py_str(v);
            }
        }
    }
    String::new()
}

/// Python `int(x)` for a JSON value.
pub(crate) fn py_int(v: &Value) -> Result<i64, HubError> {
    match v {
        Value::Bool(b) => Ok(*b as i64),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64))
            .ok_or_else(|| HubError::Other(format!("cannot convert float {} to integer", n))),
        Value::String(s) => crate::util::pystr::py_strip(s)
            .replace('_', "")
            .parse::<i64>()
            .map_err(|_| {
                HubError::Other(format!(
                    "invalid literal for int() with base 10: {}",
                    crate::util::pystr::py_repr_str(s)
                ))
            }),
        Value::Null => Err(HubError::Other(
            "int() argument must be a string, a bytes-like object or a real number, not 'NoneType'".into(),
        )),
        Value::Array(_) => Err(HubError::Other(
            "int() argument must be a string, a bytes-like object or a real number, not 'list'".into(),
        )),
        Value::Object(_) => Err(HubError::Other(
            "int() argument must be a string, a bytes-like object or a real number, not 'dict'".into(),
        )),
    }
}

/// `int(payload.get(k) or default)`.
fn int_or(payload: &Map<String, Value>, k: &str, default: i64) -> Result<i64, HubError> {
    match payload.get(k) {
        Some(v) if py_truthy(v) => py_int(v),
        _ => Ok(default),
    }
}

fn to_token_set(payload: &Map<String, Value>, previous_refresh: &str) -> Result<TokenSet, HubError> {
    let access = py_str(payload.get("access_token").unwrap_or(&Value::Null));
    let expires_in = int_or(payload, "expires_in", 3600)?;
    let refresh_token = match payload.get("refresh_token") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => previous_refresh.to_string(),
    };
    Ok(TokenSet {
        account: account_from_jwt(&access),
        access_token: access,
        expires_at: now() + expires_in as f64,
        refresh_token,
    })
}

fn http_client(verify: bool) -> Result<reqwest::Client, HubError> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .danger_accept_invalid_certs(!verify)
        .build()
        .map_err(|e| HubError::Other(e.to_string()))
}

fn form_body(data: &[(&str, &str)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in data {
        ser.append_pair(k, v);
    }
    ser.finish()
}

async fn post_form(url: &str, data: &[(&str, &str)]) -> Result<(u16, String), HubError> {
    let client = http_client(true)?;
    let resp = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form_body(data))
        .send()
        .await
        .map_err(|e| HubError::http(&e))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.map_err(|e| HubError::http(&e))?;
    Ok((status, text))
}

fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => if n.is_i64() || n.is_u64() { "int" } else { "float" },
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// `_post_token`: `{"_status": code, **json}` or an `invalid_response` error body.
pub async fn post_token(env: &GenaihubEnv, data: &[(&str, &str)]) -> Result<Map<String, Value>, HubError> {
    let (status, text) = post_form(&env.token_url(), data).await?;
    let mut out = Map::new();
    out.insert("_status".into(), Value::from(status));
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(m)) => {
            for (k, v) in m {
                out.insert(k, v);
            }
        }
        Ok(other) => {
            return Err(HubError::Other(format!("'{}' object is not a mapping", py_type_name(&other))));
        }
        Err(_) => {
            out.insert("error".into(), Value::from("invalid_response"));
            out.insert("error_description".into(), Value::from(py_head(&text, 300)));
        }
    }
    Ok(out)
}

pub async fn ropc_login(env: &GenaihubEnv, username: &str, password: &str) -> Result<TokenSet, HubError> {
    let scope = env.scope();
    let payload = post_token(
        env,
        &[
            ("grant_type", "password"),
            ("client_id", &env.client_id),
            ("username", username),
            ("password", password),
            ("scope", &scope),
        ],
    )
    .await?;
    if !payload.contains_key("access_token") {
        return Err(map_aad_error(&payload, "AAD_ERROR").into());
    }
    to_token_set(&payload, "")
}

pub async fn refresh(env: &GenaihubEnv, refresh_token: &str) -> Result<TokenSet, HubError> {
    let scope = env.scope();
    let payload = post_token(
        env,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", &env.client_id),
            ("refresh_token", refresh_token),
            ("scope", &scope),
        ],
    )
    .await?;
    if !payload.contains_key("access_token") {
        return Err(map_aad_error(&payload, "AAD_ERROR").into());
    }
    to_token_set(&payload, refresh_token)
}

/// Work order for the headless browser (sidecar).
#[derive(Debug, Clone)]
pub struct BrowserJob {
    pub verification_uri: String,
    pub user_code: String,
    pub username: String,
    pub password: String,
    pub totp_secret: String,
    pub timeout_s: i64,
}

pub type BrowserFuture = Pin<Box<dyn Future<Output = Result<(), GenaihubAuthError>> + Send>>;
/// Browser driver; the receiver flips to `true` once the caller has its token.
pub type BrowserFn = Arc<dyn Fn(BrowserJob, watch::Receiver<bool>) -> BrowserFuture + Send + Sync>;

/// Injectable dependencies of the device-code flow (tests replace them).
#[derive(Clone)]
pub struct DeviceLoginDeps {
    pub browser: BrowserFn,
    /// Replaces every poll sleep when set.
    pub sleep_override: Option<Duration>,
}

impl Default for DeviceLoginDeps {
    fn default() -> Self {
        Self {
            browser: Arc::new(|job, done| Box::pin(super::browser_sidecar::run(job, done))),
            sleep_override: None,
        }
    }
}

/// Start a device-code flow and let a headless browser approve it.
pub async fn device_code_browser_login(
    env: &GenaihubEnv,
    username: &str,
    password: &str,
    totp_secret: &str,
    timeout_s: i64,
    deps: &DeviceLoginDeps,
) -> Result<TokenSet, HubError> {
    let scope = env.scope();
    let (_, text) = post_form(&env.devicecode_url(), &[("client_id", &env.client_id), ("scope", &scope)]).await?;
    let dc = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(m)) => m,
        Ok(other) => {
            return Err(HubError::Other(format!(
                "'{}' object has no attribute 'get'",
                py_type_name(&other)
            )));
        }
        Err(e) => return Err(HubError::Other(e.to_string())),
    };
    if !dc.contains_key("device_code") {
        return Err(map_aad_error(&dc, "DEVICE_CODE").into());
    }
    let device_code = py_str(&dc["device_code"]);

    let (done_tx, done_rx) = watch::channel(false);
    let job = BrowserJob {
        verification_uri: py_str(dc.get("verification_uri").unwrap_or(&Value::Null)),
        user_code: py_str(dc.get("user_code").unwrap_or(&Value::Null)),
        username: username.into(),
        password: password.into(),
        totp_secret: totp_secret.into(),
        timeout_s,
    };
    let mut browser_task = tokio::spawn((deps.browser)(job, done_rx));

    let result: Result<TokenSet, HubError> = async {
        let mut interval = int_or(&dc, "interval", 5)?;
        let expires = int_or(&dc, "expires_in", timeout_s)?;
        let budget = (timeout_s.min(expires) + 10).max(0) as u64;
        let deadline = Instant::now() + Duration::from_secs(budget);
        let mut browser_finished_at: Option<Instant> = None;
        let mut browser_outcome: Option<Result<(), HubError>> = None;
        while Instant::now() < deadline {
            let pause = deps.sleep_override.unwrap_or(Duration::from_secs(interval.max(0) as u64));
            tokio::time::sleep(pause).await;
            let payload = post_token(
                env,
                &[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("client_id", &env.client_id),
                    ("device_code", &device_code),
                ],
            )
            .await?;
            if payload.contains_key("access_token") {
                let _ = done_tx.send(true);
                return to_token_set(&payload, "");
            }
            let err = payload.get("error").and_then(Value::as_str);
            if err == Some("slow_down") {
                interval += 5;
            } else if err != Some("authorization_pending") {
                return Err(map_aad_error(&payload, "DEVICE_CODE").into());
            }

            if browser_outcome.is_none() && browser_task.is_finished() {
                browser_outcome = Some(match (&mut browser_task).await {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(HubError::Auth(e)),
                    Err(e) => Err(HubError::Other(e.to_string())),
                });
            }
            if let Some(outcome) = &browser_outcome {
                if let Err(e) = outcome {
                    return Err(e.clone());
                }
                // The browser saw the success page; the token usually follows
                // within one or two polls.
                let at = *browser_finished_at.get_or_insert_with(Instant::now);
                if at.elapsed() > Duration::from_secs(30) {
                    return Err(GenaihubAuthError::new("TIMEOUT", "浏览器已完成登录，但未能取到 token").into());
                }
            }
        }
        Err(GenaihubAuthError::new("TIMEOUT", format!("Device code 登录在 {timeout_s} 秒内未完成")).into())
    }
    .await;

    let _ = done_tx.send(true);
    if !browser_task.is_finished() {
        let _ = tokio::time::timeout(Duration::from_secs(15), &mut browser_task).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jwt_account() {
        let p = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"preferred_username": "a@b.c"}"#);
        assert_eq!(account_from_jwt(&format!("h.{p}.s")), "a@b.c");
        let p = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"upn": "", "unique_name": "u"}"#);
        assert_eq!(account_from_jwt(&format!("h.{p}.s")), "u");
        assert_eq!(account_from_jwt("nodots"), "");
        assert_eq!(account_from_jwt("h.!!!.s"), "");
    }
}
