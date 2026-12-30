//! Provider-aware construction of OpenAI-style chat/completions requests
//! (port of `app/services/llm_client.py`).
//!
//! `openai_compatible` configs keep the legacy behaviour (`{api_base}/chat/completions`
//! + static Bearer key, params untouched). `genaihub` configs get an Entra ID token,
//! gateway routing and parameter rewrites.

use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::{Stream, StreamExt};
use serde_json::{Map, Value};

use crate::json::{self, dumps};
use crate::services::copilot;
use crate::services::genaihub::GenaiHubState;
use crate::services::genaihub::environments::{get_env, tls_verify};
use crate::services::genaihub::errors::{GenaihubAuthError, HubError};
use crate::services::genaihub::rate_limiter::{
    MAX_RETRIES, MAX_SINGLE_WAIT_SEC, QuotaCtx, QuotaFailure, Reservation, WaitInfo, backoff_secs, estimate_tokens,
    is_monthly_exhausted, ratelimit_remaining, request_id, tier_limits, wait_from_body, wait_from_headers,
};
use crate::services::genaihub::token_manager::key_of;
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
    /// Set when a GenAI Hub 429 was returned after retries were exhausted or refused.
    pub quota: Option<QuotaFailure>,
    /// Pacing record of a successful GenAI Hub call, to be settled with the real usage.
    pub reservation: Option<Reservation>,
}

impl ChatResponse {
    fn live(status: u16, resp: reqwest::Response) -> Self {
        Self { status, inner: Inner::Live(resp), quota: None, reservation: None }
    }

    fn read(status: u16, bytes: Bytes, quota: Option<QuotaFailure>) -> Self {
        Self { status, inner: Inner::Read(bytes), quota, reservation: None }
    }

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

/// POST a chat request with a fresh per-call wait budget and no progress reporting.
pub async fn send_chat(
    hub: &GenaiHubState,
    client: &reqwest::Client,
    cfg: &Map<String, Value>,
    body: &Value,
) -> Result<ChatResponse, ChatError> {
    send_chat_ctx(hub, client, cfg, body, &mut QuotaCtx::default()).await
}

/// Hold the request until the tier's sliding window has room, within the query's wait budget.
async fn pace(hub: &GenaiHubState, key: &str, rpm: u64, tpm: u64, tokens: u64, ctx: &mut QuotaCtx) -> Reservation {
    loop {
        match hub.limiter.try_acquire(key, rpm, tpm, tokens, Instant::now()) {
            Ok(r) => return r,
            Err(wait) => {
                let secs = wait.as_secs_f64() + 0.05;
                if secs > ctx.remaining_sec {
                    tracing::info!("genaihub stage=pacing_skip wait_ms={} budget_ms={}", (secs * 1000.0) as u64, (ctx.remaining_sec * 1000.0) as u64);
                    return hub.limiter.force(key, tokens, Instant::now());
                }
                tracing::info!("genaihub stage=pacing wait_ms={} est_tokens={}", (secs * 1000.0) as u64, tokens);
                let info = WaitInfo { attempt: 0, max_attempts: MAX_RETRIES, wait_sec: secs.ceil() as u64, reason: "pacing" };
                ctx.wait(secs, info).await;
            }
        }
    }
}

fn completion_reserve(payload: &Value) -> u64 {
    ["max_completion_tokens", "max_tokens"]
        .iter()
        .find_map(|k| payload.get(*k).and_then(Value::as_u64))
        .unwrap_or(0)
}

/// Split OpenAI-style `messages` into the Copilot `(system, prompt)` pair.
fn copilot_prompt(body: &Value) -> (String, String) {
    let mut system = Vec::new();
    let mut turns: Vec<(String, String)> = Vec::new();
    for m in body.get("messages").and_then(Value::as_array).into_iter().flatten() {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        let content = m.get("content").and_then(Value::as_str).unwrap_or("").to_string();
        if role == "system" {
            system.push(content);
        } else {
            turns.push((role.to_string(), content));
        }
    }
    let prompt = match turns.as_slice() {
        [(_, only)] => only.clone(),
        _ => turns
            .iter()
            .map(|(r, c)| format!("{}:\n{c}", if r == "assistant" { "Assistant" } else { "User" }))
            .collect::<Vec<_>>()
            .join("\n\n"),
    };
    (system.join("\n\n"), prompt)
}

/// Non-streaming Copilot call answered with an OpenAI-shaped body so every
/// `send_chat` caller works unchanged.
async fn copilot_chat(cfg: &Map<String, Value>, body: &Value) -> ChatResponse {
    let (system, prompt) = copilot_prompt(body);
    let result = match copilot::auth::access_token(cfg, copilot::auth::SHORT_CALL_SECS).await {
        Ok(token) => copilot::sidecar::complete(&token, &model_of(cfg), &system, &prompt, 180).await,
        Err(e) => Err(e),
    };
    let (status, payload) = match result {
        Ok((content, usage)) => (
            200,
            serde_json::json!({
                "choices": [{"index": 0, "message": {"role": "assistant", "content": content}, "finish_reason": "stop"}],
                "usage": usage,
            }),
        ),
        Err(e) => {
            let status = match e.code.as_str() {
                "LOGIN_REQUIRED" | "AUTHENTICATION" => 401,
                "AUTHORIZATION" | "POLICY" => 403,
                "TIMEOUT" => 504,
                _ => e.status.filter(|s| *s >= 400).unwrap_or(502),
            };
            (status, serde_json::json!({"error": {"message": e.user_message(), "code": e.code}}))
        }
    };
    ChatResponse::read(status, Bytes::from(dumps(&payload, json::RESPONSE)), None)
}

/// POST a chat request. GenAI Hub only: a 401 drops the cached access token and
/// retries once; a 400 about an unsupported `temperature` retries once without it;
/// requests are paced by the configured quota tier and a 429 is retried after the
/// gateway's suggested wait (§4.1–§4.2 of docs/specs/genaihub-quota-429.en.md).
/// GitHub Copilot configs go through the Copilot SDK sidecar instead.
pub async fn send_chat_ctx(
    hub: &GenaiHubState,
    client: &reqwest::Client,
    cfg: &Map<String, Value>,
    body: &Value,
    ctx: &mut QuotaCtx,
) -> Result<ChatResponse, ChatError> {
    if copilot::is_copilot(cfg) {
        return Ok(copilot_chat(cfg, body).await);
    }
    let genaihub = is_genaihub(cfg);
    let limits = if genaihub { tier_limits(cfg) } else { None };
    let quota_key = key_of(cfg);
    let mut retried_auth = false;
    let mut retried_param = false;
    let mut retries_429 = 0u32;
    loop {
        let (url, headers, payload) = build_chat_request(hub, cfg, body).await?;
        let payload_text = dumps(&payload, json::RESPONSE);
        let reservation = match limits {
            Some((_, rpm, tpm)) => {
                let reserve = completion_reserve(&payload);
                let est = estimate_tokens(&payload_text, reserve);
                let mut r = pace(hub, &quota_key, rpm, tpm, est, ctx).await;
                r.prompt = est.saturating_sub(reserve.min(1024));
                Some(r)
            }
            None => None,
        };
        let mut req = client.post(&url);
        for (k, v) in &headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = req.body(payload_text).send().await?;
        let status = resp.status().as_u16();
        if !genaihub {
            return Ok(ChatResponse::live(status, resp));
        }
        if status != 200 {
            // A rejected request did not consume tokens.
            if let Some(r) = &reservation {
                hub.limiter.settle(r, 0);
            }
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
            return Ok(ChatResponse::read(status, bytes, None));
        }
        if status == 429 {
            let request_id = request_id(resp.headers());
            let remaining = ratelimit_remaining(resp.headers());
            let from_header = wait_from_headers(resp.headers());
            let bytes = resp.bytes().await?;
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let monthly = is_monthly_exhausted(&text);
            let (parsed, source) = match (from_header, wait_from_body(&text)) {
                (Some((s, _)), _) => (s, "header"),
                (None, Some(s)) => (s, "body"),
                (None, None) => (backoff_secs(retries_429 + 1), "backoff"),
            };
            let jitter: f64 = rand::random::<f64>() * ctx.sleep_scale.min(1.0);
            let wait = (parsed + jitter).clamp(1.0, MAX_SINGLE_WAIT_SEC);
            let retry = retries_429 < MAX_RETRIES && !monthly && parsed <= MAX_SINGLE_WAIT_SEC && wait <= ctx.remaining_sec;
            tracing::warn!(
                "genaihub stage=llm_429 attempt={} wait_ms={} source={} retry={} monthly={} request_id={} ratelimit_remaining=[{}]",
                retries_429 + 1,
                (wait * 1000.0) as u64,
                source,
                retry,
                monthly,
                request_id.as_deref().unwrap_or("-"),
                remaining
            );
            if !retry {
                let failure = QuotaFailure { retries: retries_429, waited_sec: ctx.waited_sec, request_id, monthly };
                return Ok(ChatResponse::read(status, bytes, Some(failure)));
            }
            retries_429 += 1;
            let info = WaitInfo { attempt: retries_429, max_attempts: MAX_RETRIES, wait_sec: wait.ceil() as u64, reason: "429" };
            ctx.wait(wait, info).await;
            continue;
        }
        let mut out = ChatResponse::live(status, resp);
        if status == 200 {
            out.reservation = reservation;
        }
        return Ok(out);
    }
}

/// Friendly GenAI Hub 429 message (§4.5).
fn quota_message(cfg: &Map<String, Value>, detail: &str, quota: Option<&QuotaFailure>) -> String {
    let mut s = match tier_limits(cfg) {
        Some((name, _, tpm)) => format!("GenAI Hub 配额限流（429，当前配置 tier：{name}，{} token/分钟）。", group_thousands(tpm)),
        None => "GenAI Hub 配额限流（429，未启用客户端限速）。".to_string(),
    };
    if let Some(q) = quota.filter(|q| q.retries > 0) {
        s += &format!("已重试 {} 次、共等待 {} 秒仍失败。", q.retries, q.waited_sec.round() as u64);
    }
    if quota.is_some_and(|q| q.monthly) || is_monthly_exhausted(detail) {
        s += "本月 token 额度可能已用尽，等待无法恢复：请在 Backstage 查看用量，申请更高 tier 或配额评审。";
    } else {
        s += "建议：稍后再试；减少所选数据库或表以缩小 schema；在 Backstage 查看 tier，申请更高 tier 或配额评审。";
    }
    s += &format!("网关原文：{detail}");
    if let Some(id) = quota.and_then(|q| q.request_id.as_deref()) {
        s += &format!("（request-id: {id}）");
    }
    s
}

fn group_thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Human-readable error for a non-200 response.
pub fn error_detail(cfg: &Map<String, Value>, status: u16, body: &[u8]) -> String {
    error_detail_q(cfg, status, body, None)
}

/// [`error_detail`] with the 429 retry outcome of [`send_chat_ctx`].
pub fn error_detail_q(cfg: &Map<String, Value>, status: u16, body: &[u8], quota: Option<&QuotaFailure>) -> String {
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
    if status == 429 {
        return quota_message(cfg, &detail, quota);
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
    fn copilot_prompt_splits_system_and_turns() {
        let single = json!({"messages": [{"role": "system", "content": "S"}, {"role": "user", "content": "Hi"}]});
        assert_eq!(copilot_prompt(&single), ("S".to_string(), "Hi".to_string()));
        let multi = json!({"messages": [
            {"role": "user", "content": "q1"},
            {"role": "assistant", "content": "a1"},
            {"role": "user", "content": "q2"},
        ]});
        assert_eq!(copilot_prompt(&multi).1, "User:\nq1\n\nAssistant:\na1\n\nUser:\nq2");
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
    fn quota_error_detail() {
        let mut gh = Map::new();
        gh.insert("provider".into(), Value::String("genaihub".into()));
        let body = br#"{"error":{"message":"Token limit is exceeded. Try again in 33 seconds."}}"#;
        let q = QuotaFailure { retries: 3, waited_sec: 41.6, request_id: Some("rid-1".into()), monthly: false };
        let msg = error_detail_q(&gh, 429, body, Some(&q));
        assert!(msg.starts_with("GenAI Hub 配额限流（429，当前配置 tier：DEFAULT，25,000 token/分钟）。已重试 3 次、共等待 42 秒仍失败。建议"), "{msg}");
        assert!(msg.ends_with("网关原文：Token limit is exceeded. Try again in 33 seconds.（request-id: rid-1）"), "{msg}");
        let monthly = error_detail(&gh, 429, br#"{"error":{"message":"Monthly quota exhausted"}}"#);
        assert!(monthly.contains("本月 token 额度"), "{monthly}");
        gh.insert("genaihub_tier".into(), Value::String("OFF".into()));
        assert!(error_detail(&gh, 429, b"x").contains("未启用客户端限速"));
        let mut oa = Map::new();
        oa.insert("provider".into(), Value::String("openai_compatible".into()));
        assert_eq!(error_detail(&oa, 429, b"slow down"), "slow down");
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
