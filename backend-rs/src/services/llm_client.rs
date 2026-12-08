//! Provider-aware construction of OpenAI-style chat/completions requests
//! (port of `app/services/llm_client.py`).
//!
//! `openai_compatible` configs keep the legacy behaviour (`{api_base}/chat/completions`
//! + static Bearer key, params untouched). `genaihub` configs get an Entra ID token,
//! gateway routing and parameter rewrites.

use std::time::Duration;

use bytes::Bytes;
use futures::{Stream, StreamExt};
use serde_json::{Map, Value};

use crate::json::{self, dumps};
use crate::services::genaihub::GenaiHubState;
use crate::services::genaihub::environments::{get_env, tls_verify};
use crate::services::genaihub::errors::{GenaihubAuthError, HubError};
use crate::util::pystr::{py_head, py_strip};
use crate::util::pyval::{py_str, py_truthy};

pub const GENAIHUB: &str = "genaihub";

pub fn is_genaihub(cfg: &Map<String, Value>) -> bool {
    let provider = match cfg.get("provider") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => "openai_compatible".to_string(),
    };
    provider == GENAIHUB
}

/// TLS verification: GenAI Hub carries a corporate token, so verify by default.
pub fn client_verify(cfg: &Map<String, Value>) -> bool {
    if is_genaihub(cfg) { tls_verify() } else { false }
}

/// An `httpx.AsyncClient(timeout=t, verify=client_verify(cfg))` equivalent
/// (per-operation connect/read timeout, no redirects).
pub fn http_client(cfg: &Map<String, Value>, timeout_s: u64) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(timeout_s))
        .read_timeout(Duration::from_secs(timeout_s))
        .redirect(reqwest::redirect::Policy::none())
        .danger_accept_invalid_certs(!client_verify(cfg))
        .build()
        .expect("http client")
}

pub fn model_of(cfg: &Map<String, Value>) -> String {
    match cfg.get("model") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    }
}

pub fn genaihub_chat_url(cfg: &Map<String, Value>) -> Result<String, HubError> {
    let env_key = cfg.get("genaihub_env").map(py_str).unwrap_or_else(|| "None".into());
    let base = get_env(&env_key).map_err(HubError::Other)?.base_url;
    let model = model_of(cfg);
    let prefix = if model.to_lowercase().starts_with("gaih-") { "/openai/v1" } else { "/onprem/v1" };
    Ok(format!("{base}{prefix}/chat/completions"))
}

fn no_temperature_builtin(model: &str) -> bool {
    model.to_lowercase().starts_with("gaih-gpt-6")
}

pub fn rewrite_genaihub_body(hub: &GenaiHubState, model: &str, body: &Value) -> Value {
    let Value::Object(src) = body else { return body.clone() };
    let mut body = src.clone();
    if let Some(value) = body.shift_remove("max_tokens") {
        if !body.contains_key("max_completion_tokens") {
            body.insert("max_completion_tokens".into(), value);
        }
    }
    let learned = hub.no_temperature.lock().unwrap().contains(model);
    if no_temperature_builtin(model) || learned {
        body.shift_remove("temperature");
    }
    Value::Object(body)
}

/// Return `(url, headers, json_body)` for a decrypted llm_config row.
pub async fn build_chat_request(
    hub: &GenaiHubState,
    cfg: &Map<String, Value>,
    body: &Value,
) -> Result<(String, Vec<(String, String)>, Value), HubError> {
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    if !is_genaihub(cfg) {
        let key = cfg.get("api_key").map(py_str).unwrap_or_default();
        headers.push(("Authorization".into(), format!("Bearer {key}")));
        let base = cfg.get("api_base").map(py_str).unwrap_or_default();
        return Ok((format!("{}/chat/completions", base.trim_end_matches('/')), headers, body.clone()));
    }
    let token = hub.tokens.get_token(cfg).await?;
    headers.push(("Authorization".into(), format!("Bearer {token}")));
    Ok((genaihub_chat_url(cfg)?, headers, rewrite_genaihub_body(hub, &model_of(cfg), body)))
}

fn learn_from_400(hub: &GenaiHubState, model: &str, text: &str) -> bool {
    let lower = text.to_lowercase();
    if lower.contains("temperature") && (lower.contains("unsupported") || lower.contains("not support")) {
        let mut set = hub.no_temperature.lock().unwrap();
        if !set.contains(model) {
            set.insert(model.to_string());
            tracing::info!("genaihub: model {} rejects temperature; dropping it", model);
            return true;
        }
    }
    false
}

/// Failure of `send_chat` (mirrors the Python exception classes the callers distinguish).
#[derive(Debug, Clone)]
pub enum ChatError {
    /// `GenaihubAuthError`.
    Auth(GenaihubAuthError),
    /// `httpx.TimeoutException`.
    Timeout(String),
    /// Any other `httpx.HTTPError`.
    Http(String),
    /// Any other exception (`ValueError` from config lookup etc.).
    Other(String),
}

impl std::fmt::Display for ChatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChatError::Auth(e) => f.write_str(&e.message),
            ChatError::Timeout(s) | ChatError::Http(s) | ChatError::Other(s) => f.write_str(s),
        }
    }
}
impl std::error::Error for ChatError {}

impl From<HubError> for ChatError {
    fn from(e: HubError) -> Self {
        match e {
            HubError::Auth(a) => ChatError::Auth(a),
            HubError::Http { message, timeout: true } => ChatError::Timeout(message),
            HubError::Http { message, .. } => ChatError::Http(message),
            HubError::Other(s) => ChatError::Other(s),
        }
    }
}

impl From<reqwest::Error> for ChatError {
    fn from(e: reqwest::Error) -> Self {
        if e.is_timeout() { ChatError::Timeout(e.to_string()) } else { ChatError::Http(e.to_string()) }
    }
}

enum Inner {
    Live(reqwest::Response),
    Read(Bytes),
}

/// A chat/completions response whose body may already have been read.
pub struct ChatResponse {
    pub status: u16,
    inner: Inner,
}

impl ChatResponse {
    /// Read the whole body (`await resp.aread()`).
    pub async fn bytes(self) -> Result<Bytes, ChatError> {
        match self.inner {
            Inner::Read(b) => Ok(b),
            Inner::Live(r) => Ok(r.bytes().await?),
        }
    }

    /// `resp.aiter_lines()`: split on `\n`, `\r\n` and `\r`.
    pub fn lines(self) -> impl Stream<Item = Result<String, reqwest::Error>> + Send {
        async_stream::stream! {
            let mut buf: Vec<u8> = Vec::new();
            match self.inner {
                Inner::Read(b) => {
                    buf.extend_from_slice(&b);
                }
                Inner::Live(r) => {
                    let mut s = r.bytes_stream();
                    while let Some(chunk) = s.next().await {
                        match chunk {
                            Ok(c) => {
                                buf.extend_from_slice(&c);
                                for line in split_complete_lines(&mut buf) {
                                    yield Ok(line);
                                }
                            }
                            Err(e) => {
                                yield Err(e);
                                return;
                            }
                        }
                    }
                }
            }
            for line in split_complete_lines(&mut buf) {
                yield Ok(line);
            }
            if !buf.is_empty() {
                let mut text = String::from_utf8_lossy(&buf).into_owned();
                if text.ends_with('\r') {
                    text.pop();
                }
                yield Ok(text);
            }
        }
    }
}

/// Drain all complete lines from `buf` (a trailing `\r` waits for a possible `\n`).
fn split_complete_lines(buf: &mut Vec<u8>) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < buf.len() {
        match buf[i] {
            b'\n' => {
                out.push(String::from_utf8_lossy(&buf[start..i]).into_owned());
                i += 1;
                start = i;
            }
            b'\r' => {
                if i + 1 >= buf.len() {
                    break;
                }
                out.push(String::from_utf8_lossy(&buf[start..i]).into_owned());
                i += if buf[i + 1] == b'\n' { 2 } else { 1 };
                start = i;
            }
            _ => i += 1,
        }
    }
    buf.drain(..start);
    out
}

/// POST a chat request. GenAI Hub only: a 401 drops the cached access token and
/// retries once; a 400 about an unsupported `temperature` retries once without it.
pub async fn send_chat(
    hub: &GenaiHubState,
    client: &reqwest::Client,
    cfg: &Map<String, Value>,
    body: &Value,
) -> Result<ChatResponse, ChatError> {
    let mut retried_auth = false;
    let mut retried_param = false;
    loop {
        let (url, headers, payload) = build_chat_request(hub, cfg, body).await?;
        let mut req = client.post(&url);
        for (k, v) in &headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = req.body(dumps(&payload, json::RESPONSE)).send().await?;
        let status = resp.status().as_u16();
        if !is_genaihub(cfg) {
            return Ok(ChatResponse { status, inner: Inner::Live(resp) });
        }
        if status == 401 && !retried_auth {
            retried_auth = true;
            drop(resp);
            hub.tokens.invalidate(cfg);
            continue;
        }
        if status == 400 && !retried_param {
            let bytes = resp.bytes().await?;
            let text = String::from_utf8_lossy(&bytes).into_owned();
            if learn_from_400(hub, &model_of(cfg), &text) {
                retried_param = true;
                continue;
            }
            return Ok(ChatResponse { status, inner: Inner::Read(bytes) });
        }
        return Ok(ChatResponse { status, inner: Inner::Live(resp) });
    }
}

/// Human-readable error for a non-200 response.
pub fn error_detail(cfg: &Map<String, Value>, status: u16, body: &[u8]) -> String {
    let detail = match serde_json::from_slice::<Value>(body) {
        Ok(data) => {
            let err = match &data {
                Value::Object(m) => m.get("error").cloned().unwrap_or(data.clone()),
                _ => data.clone(),
            };
            match &err {
                Value::Object(m) => match m.get("message") {
                    None | Some(Value::Null) => String::new(),
                    Some(v) => py_str(v),
                },
                other => py_str(other),
            }
        }
        Err(_) => String::from_utf8_lossy(body).into_owned(),
    };
    let detail = py_head(&py_strip(&detail), 500);
    if !is_genaihub(cfg) {
        return detail;
    }
    let lower = detail.to_lowercase();
    if status == 400 && lower.contains("is not supported") && lower.contains("model") {
        return format!("模型名不在 GenAI Hub 部署中（应使用 gaih-* 部署名）：{detail}");
    }
    if lower.contains("function tools") || (lower.contains("tools") && lower.contains("not supported")) {
        return format!("该模型在 chat/completions 上不支持工具调用，无法用于 AI 查询，请换用其他模型：{detail}");
    }
    if status == 410 {
        return format!("该模型已下线：{detail}");
    }
    if status == 401 {
        return format!("GenAI Hub token 无效（已自动刷新重试仍失败），请在 AI 配置页重新登录：{detail}");
    }
    detail
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn rewrite_moves_max_tokens_and_drops_temperature() {
        let hub = GenaiHubState::default();
        let body = json!({"model": "m", "max_tokens": 5, "temperature": 0.1, "stream": true});
        let out = rewrite_genaihub_body(&hub, "gaih-gpt-6-sol", &body);
        assert_eq!(dumps(&out, json::RESPONSE), r#"{"model":"m","stream":true,"max_completion_tokens":5}"#);
        let out = rewrite_genaihub_body(&hub, "gaih-gpt-5-5", &body);
        assert_eq!(dumps(&out, json::RESPONSE), r#"{"model":"m","temperature":0.1,"stream":true,"max_completion_tokens":5}"#);
        let body2 = json!({"max_tokens": 5, "max_completion_tokens": 7});
        assert_eq!(dumps(&rewrite_genaihub_body(&hub, "x", &body2), json::RESPONSE), r#"{"max_completion_tokens":7}"#);
        assert!(learn_from_400(&hub, "x", "Unsupported parameter: 'temperature'"));
        assert!(!learn_from_400(&hub, "x", "Unsupported parameter: 'temperature'"));
        assert_eq!(
            dumps(&rewrite_genaihub_body(&hub, "x", &body), json::RESPONSE),
            r#"{"model":"m","stream":true,"max_completion_tokens":5}"#
        );
    }

    #[test]
    fn urls() {
        let c = cfg(json!({"provider": "genaihub", "genaihub_env": "qa", "model": "GAIH-gpt"}));
        assert!(genaihub_chat_url(&c).unwrap().ends_with("/openai/v1/chat/completions"));
        let c = cfg(json!({"provider": "genaihub", "genaihub_env": "qa", "model": "llama"}));
        assert!(genaihub_chat_url(&c).unwrap().ends_with("/onprem/v1/chat/completions"));
        assert!(!is_genaihub(&cfg(json!({"provider": null}))));
    }

    #[test]
    fn error_details() {
        let oa = cfg(json!({"provider": "openai_compatible"}));
        let gh = cfg(json!({"provider": "genaihub"}));
        assert_eq!(error_detail(&oa, 500, br#"{"error": {"message": " boom "}}"#), "boom");
        assert_eq!(error_detail(&oa, 500, br#"{"error": "x"}"#), "x");
        assert_eq!(error_detail(&oa, 500, br#"{"detail": 1}"#), "");
        assert_eq!(error_detail(&oa, 500, br#"[1, "a"]"#), "[1, 'a']");
        assert_eq!(error_detail(&oa, 500, b"  plain text "), "plain text");
        assert_eq!(error_detail(&oa, 500, "x".repeat(600).as_bytes()).len(), 500);
        assert_eq!(
            error_detail(&gh, 400, br#"{"error":{"message":"The model 'x' is not supported"}}"#),
            "模型名不在 GenAI Hub 部署中（应使用 gaih-* 部署名）：The model 'x' is not supported"
        );
        assert!(
            error_detail(&gh, 400, br#"{"error":{"message":"function tools are disabled"}}"#)
                .starts_with("该模型在 chat/completions 上不支持工具调用")
        );
        assert_eq!(error_detail(&gh, 410, b"gone"), "该模型已下线：gone");
        assert!(error_detail(&gh, 401, b"no").starts_with("GenAI Hub token 无效"));
        assert_eq!(error_detail(&gh, 500, b"x"), "x");
    }

    #[test]
    fn line_splitting() {
        let mut b = b"a\r\nb\rc\nd\r".to_vec();
        assert_eq!(split_complete_lines(&mut b), vec!["a", "b", "c"]);
        assert_eq!(b, b"d\r");
        b.extend_from_slice(b"\ne");
        assert_eq!(split_complete_lines(&mut b), vec!["d"]);
        assert_eq!(b, b"e");
    }
}
