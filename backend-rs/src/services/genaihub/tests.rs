//! Port of `backend/tests/test_genaihub.py` (respx replaced by a local axum mock).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use base64::Engine;
use serde_json::{Map, Value, json};

use super::GenaiHubState;
use super::environments::{GenaihubEnv, TEST_AUTHORITY, get_env};
use super::errors::{GenaihubAuthError, HubError};
use super::oauth::{self, DeviceLoginDeps, TokenSet};
use super::rate_limiter::{QuotaCtx, WaitInfo};
use super::token_manager::cache_key;
use crate::services::llm_client;
use crate::store;

struct Call {
    path: String,
    headers: HeaderMap,
    body: Vec<u8>,
}

#[derive(Default)]
struct Mock {
    /// path → responses; the last one repeats.
    script: Mutex<HashMap<String, VecDeque<(u16, Value)>>>,
    calls: Mutex<Vec<Call>>,
}

impl Mock {
    fn on(&self, path: &str, responses: Vec<(u16, Value)>) {
        self.script.lock().unwrap().insert(path.to_string(), responses.into());
    }
    fn calls_to(&self, path: &str) -> Vec<(HeaderMap, Vec<u8>)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.path == path)
            .map(|c| (c.headers.clone(), c.body.clone()))
            .collect()
    }
}

/// Serialises the tests: they share env vars, the authority override and the DB.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Ctx {
    mock: Arc<Mock>,
    env: GenaihubEnv,
    _guard: tokio::sync::MutexGuard<'static, ()>,
}

impl Ctx {
    fn token_path(&self) -> String {
        url::Url::parse(&self.env.token_url()).unwrap().path().to_string()
    }
    fn devicecode_path(&self) -> String {
        url::Url::parse(&self.env.devicecode_url()).unwrap().path().to_string()
    }
}

impl Drop for Ctx {
    fn drop(&mut self) {
        *TEST_AUTHORITY.lock().unwrap() = None;
    }
}

const CHAT: &str = "/openai/v1/chat/completions";

async fn setup() -> Ctx {
    let guard = SERIAL.lock().await;
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join("test-data-genaihub");
        let _ = std::fs::remove_dir_all(&dir);
        // SAFETY: test-only, set once before any DB access.
        unsafe { std::env::set_var("DATA_DIR", &dir) };
    });
    store::init_db().await.unwrap();

    let mock = Arc::new(Mock::default());
    let m = mock.clone();
    let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let m = m.clone();
        async move {
            let (parts, body) = req.into_parts();
            let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let path = parts.uri.path().to_string();
            m.calls.lock().unwrap().push(Call { path: path.clone(), headers: parts.headers, body: bytes.to_vec() });
            let resp = {
                let mut s = m.script.lock().unwrap();
                match s.get_mut(&path) {
                    Some(q) if q.len() > 1 => q.pop_front(),
                    Some(q) => q.front().cloned(),
                    None => None,
                }
            };
            match resp {
                Some((st, v)) => (StatusCode::from_u16(st).unwrap(), axum::Json(v)).into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    // SAFETY: test-only; tests touching this var are serialised by SERIAL.
    unsafe { std::env::set_var("AIDBQUERY_GENAIHUB_QA_BASE_URL", &base) };
    *TEST_AUTHORITY.lock().unwrap() = Some(base);
    store::aad_tokens::delete(&cache_key("qa", "user@volvo.com")).await.unwrap();
    Ctx { mock, env: get_env("qa").unwrap(), _guard: guard }
}

fn jwt(upn: &str) -> String {
    let payload =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(crate::json::dumps(&json!({"upn": upn}), crate::json::SPACED_UTF8));
    format!("h.{payload}.s")
}

fn token_payload(rt: &str) -> Value {
    json!({"access_token": jwt("user@volvo.com"), "refresh_token": rt, "expires_in": 3600})
}

fn cfg(model: &str, mode: &str) -> Map<String, Value> {
    json!({
        "provider": "genaihub", "genaihub_env": "qa", "auth_mode": mode,
        "aad_username": "User@volvo.com", "aad_password": "pw", "model": model,
    })
    .as_object()
    .unwrap()
    .clone()
}

fn key() -> String {
    cache_key("qa", "user@volvo.com")
}

fn hub_with(token: TokenSet) -> GenaiHubState {
    let hub = GenaiHubState::default();
    hub.tokens.set_token(&key(), Some(token));
    hub
}

// ── llm_client ───────────────────────────────────────────────────────

#[tokio::test]
async fn openai_compatible_request_unchanged() {
    let hub = GenaiHubState::default();
    let c = json!({"provider": "openai_compatible", "api_base": "https://x/v1/", "api_key": "sk-1", "model": "m"});
    let body = json!({"model": "m", "max_tokens": 5, "temperature": 0.1});
    let (url, headers, payload) = llm_client::build_chat_request(&hub, c.as_object().unwrap(), &body).await.unwrap();
    assert_eq!(url, "https://x/v1/chat/completions");
    assert!(headers.contains(&("Authorization".into(), "Bearer sk-1".into())));
    assert_eq!(payload, body);
}

#[tokio::test]
async fn genaihub_routing_and_param_rewrite() {
    let ctx = setup().await;
    for (model, path) in [("gaih-gpt-5-1", CHAT), ("granite-4.0-h-small", "/onprem/v1/chat/completions")] {
        let hub = hub_with(TokenSet::new("tok", oauth::now() + 3600.0, ""));
        let (url, headers, payload) = llm_client::build_chat_request(
            &hub,
            &cfg(model, "ropc"),
            &json!({"model": model, "max_tokens": 64, "temperature": 0.1}),
        )
        .await
        .unwrap();
        assert_eq!(url, format!("{}{path}", ctx.env.base_url));
        assert!(headers.contains(&("Authorization".into(), "Bearer tok".into())));
        assert_eq!(payload, json!({"model": model, "max_completion_tokens": 64, "temperature": 0.1}));
    }
}

#[tokio::test]
async fn gpt6_drops_temperature() {
    let _ctx = setup().await;
    let hub = hub_with(TokenSet::new("tok", oauth::now() + 3600.0, ""));
    let (_, _, payload) =
        llm_client::build_chat_request(&hub, &cfg("gaih-gpt-6-sol", "ropc"), &json!({"max_tokens": 1, "temperature": 0.1}))
            .await
            .unwrap();
    assert!(payload.get("temperature").is_none());
}

#[tokio::test]
async fn send_chat_retries_after_401_and_temperature_400() {
    let ctx = setup().await;
    let hub = hub_with(TokenSet::new("old", oauth::now() + 3600.0, "rt-0"));
    ctx.mock.on(&ctx.token_path(), vec![(200, token_payload("rt-2"))]);
    ctx.mock.on(
        CHAT,
        vec![
            (401, json!({"error": {"message": "bad token"}})),
            (400, json!({"error": {"message": "Unsupported value: 'temperature' does not support 0.1"}})),
            (200, json!({"choices": [{"message": {"content": "OK"}}]})),
        ],
    );
    let client = reqwest::Client::new();
    let resp = llm_client::send_chat(&hub, &client, &cfg("gaih-gpt-5-9", "ropc"), &json!({"temperature": 0.1, "max_tokens": 5}))
        .await
        .unwrap();
    assert_eq!(resp.status, 200);
    let calls = ctx.mock.calls_to(CHAT);
    assert_eq!(calls.len(), 3);
    let (headers, body) = calls.last().unwrap();
    let last: Value = serde_json::from_slice(body).unwrap();
    assert!(last.get("temperature").is_none());
    assert_ne!(headers["authorization"], "Bearer old");
}

fn rate_limited() -> (u16, Value) {
    (429, json!({"error": {"message": "Token limit is exceeded. Try again in 2 seconds."}}))
}

fn test_quota_ctx() -> (QuotaCtx, tokio::sync::mpsc::UnboundedReceiver<WaitInfo>) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut q = QuotaCtx::new(Some(tx));
    q.sleep_scale = 0.0;
    (q, rx)
}

#[tokio::test]
async fn send_chat_retries_429_then_succeeds() {
    let ctx = setup().await;
    let hub = hub_with(TokenSet::new("tok", oauth::now() + 3600.0, ""));
    ctx.mock.on(CHAT, vec![rate_limited(), rate_limited(), (200, json!({"choices": []}))]);
    let (mut q, mut rx) = test_quota_ctx();
    let resp = llm_client::send_chat_ctx(&hub, &reqwest::Client::new(), &cfg("gaih-gpt-5-1", "ropc"), &json!({}), &mut q)
        .await
        .unwrap();
    assert_eq!(resp.status, 200);
    assert!(resp.reservation.is_some());
    assert_eq!(ctx.mock.calls_to(CHAT).len(), 3);
    let waits: Vec<WaitInfo> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert_eq!(waits.iter().map(|w| (w.attempt, w.reason, w.wait_sec)).collect::<Vec<_>>(), [(1, "429", 2), (2, "429", 2)]);
    assert_eq!(q.remaining_sec, 56.0);
}

#[tokio::test]
async fn send_chat_gives_up_after_three_429_retries() {
    let ctx = setup().await;
    let hub = hub_with(TokenSet::new("tok", oauth::now() + 3600.0, ""));
    ctx.mock.on(CHAT, vec![rate_limited()]);
    let (mut q, _rx) = test_quota_ctx();
    let c = cfg("gaih-gpt-5-1", "ropc");
    let resp = llm_client::send_chat_ctx(&hub, &reqwest::Client::new(), &c, &json!({}), &mut q).await.unwrap();
    assert_eq!(resp.status, 429);
    assert_eq!(ctx.mock.calls_to(CHAT).len(), 4);
    let quota = resp.quota.clone().unwrap();
    assert_eq!((quota.retries, quota.waited_sec, quota.monthly), (3, 6.0, false));
    let body = resp.bytes().await.unwrap();
    assert!(llm_client::error_detail_q(&c, 429, &body, Some(&quota)).contains("已重试 3 次、共等待 6 秒仍失败"));
}

#[tokio::test]
async fn send_chat_429_respects_budget_and_monthly_quota() {
    let ctx = setup().await;
    let hub = hub_with(TokenSet::new("tok", oauth::now() + 3600.0, ""));
    let c = cfg("gaih-gpt-5-1", "ropc");
    // Remaining budget is smaller than the suggested wait: fail at once.
    ctx.mock.on(CHAT, vec![rate_limited()]);
    let (mut q, _rx) = test_quota_ctx();
    q.remaining_sec = 1.5;
    let resp = llm_client::send_chat_ctx(&hub, &reqwest::Client::new(), &c, &json!({}), &mut q).await.unwrap();
    assert_eq!((resp.status, resp.quota.unwrap().retries), (429, 0));
    assert_eq!(ctx.mock.calls_to(CHAT).len(), 1);
    // Monthly allowance exhausted: waiting cannot help.
    ctx.mock.on(CHAT, vec![(429, json!({"error": {"message": "Monthly token quota exceeded. Try again in 2 seconds."}}))]);
    let (mut q, _rx) = test_quota_ctx();
    let resp = llm_client::send_chat_ctx(&hub, &reqwest::Client::new(), &c, &json!({}), &mut q).await.unwrap();
    assert!(resp.quota.unwrap().monthly);
    assert_eq!(ctx.mock.calls_to(CHAT).len(), 2);
}

#[tokio::test]
async fn openai_compatible_429_is_not_retried() {
    let ctx = setup().await;
    let hub = GenaiHubState::default();
    ctx.mock.on("/v1/chat/completions", vec![rate_limited()]);
    let base = get_env("qa").unwrap().base_url;
    let c = json!({"provider": "openai_compatible", "api_base": format!("{base}/v1"), "api_key": "k", "model": "m"});
    let (mut q, _rx) = test_quota_ctx();
    let resp = llm_client::send_chat_ctx(&hub, &reqwest::Client::new(), c.as_object().unwrap(), &json!({}), &mut q)
        .await
        .unwrap();
    assert_eq!(resp.status, 429);
    assert!(resp.quota.is_none());
    assert_eq!(ctx.mock.calls_to("/v1/chat/completions").len(), 1);
}

#[tokio::test]
async fn pacing_waits_when_tier_window_is_full() {
    let ctx = setup().await;
    let hub = hub_with(TokenSet::new("tok", oauth::now() + 3600.0, ""));
    ctx.mock.on(CHAT, vec![(200, json!({"choices": []}))]);
    let mut c = cfg("gaih-gpt-5-1", "ropc");
    // Fill the DEFAULT window (90% of 25k TPM) for this identity.
    let thirty_s_ago = std::time::Instant::now() - Duration::from_secs(30);
    hub.limiter.force(&super::token_manager::key_of(&c), 22_500, thirty_s_ago);
    let (mut q, mut rx) = test_quota_ctx();
    let resp = llm_client::send_chat_ctx(&hub, &reqwest::Client::new(), &c, &json!({}), &mut q).await.unwrap();
    assert_eq!(resp.status, 200);
    let first = rx.try_recv().unwrap();
    assert_eq!((first.reason, first.attempt), ("pacing", 0));
    assert!((30..=31).contains(&first.wait_sec));
    // Sleeps are not real here, so the window never drains: once the remaining
    // budget is too small the request is sent anyway.
    assert!(rx.try_recv().is_err());
    assert!(q.remaining_sec < 30.0);
    // OFF disables pacing entirely.
    c.insert("genaihub_tier".into(), json!("OFF"));
    let (mut q, mut rx) = test_quota_ctx();
    llm_client::send_chat_ctx(&hub, &reqwest::Client::new(), &c, &json!({}), &mut q).await.unwrap();
    assert!(rx.try_recv().is_err());
    assert_eq!(q.remaining_sec, 60.0);
}

// ── token_manager ────────────────────────────────────────────────────

#[tokio::test]
async fn get_token_reuses_then_refreshes_near_expiry() {
    let ctx = setup().await;
    let hub = hub_with(TokenSet::new("fresh", oauth::now() + 3600.0, "rt"));
    assert_eq!(hub.tokens.get_token(&cfg("gaih-gpt-5-1", "ropc")).await.unwrap(), "fresh");

    hub.tokens.set_token(&key(), Some(TokenSet::new("stale", oauth::now() + 60.0, "rt")));
    ctx.mock.on(&ctx.token_path(), vec![(200, token_payload("rt-new"))]);
    assert_ne!(hub.tokens.get_token(&cfg("gaih-gpt-5-1", "ropc")).await.unwrap(), "stale");
    let calls = ctx.mock.calls_to(&ctx.token_path());
    assert!(String::from_utf8_lossy(&calls[0].1).contains("grant_type=refresh_token"));
    let cached = store::aad_tokens::get(&key()).await.unwrap().unwrap();
    assert_eq!(store::s(&cached, "refresh_token"), "rt-new");
}

#[tokio::test]
async fn invalid_grant_falls_back_to_ropc_but_browser_mode_requires_login() {
    let ctx = setup().await;
    let invalid = json!({"error": "invalid_grant", "error_description": "AADSTS70043: expired"});
    ctx.mock.on(&ctx.token_path(), vec![(400, invalid.clone()), (200, token_payload("rt-1")), (400, invalid)]);
    let hub = hub_with(TokenSet::new("x", 0.0, "rt-old"));
    assert!(!hub.tokens.get_token(&cfg("gaih-gpt-5-1", "ropc")).await.unwrap().is_empty());

    hub.tokens.set_token(&key(), Some(TokenSet::new("x", 0.0, "rt-old")));
    match hub.tokens.get_token(&cfg("gaih-gpt-5-1", "device_browser")).await {
        Err(HubError::Auth(e)) => assert_eq!(e.code, "LOGIN_REQUIRED"),
        other => panic!("unexpected {other:?}"),
    }
    assert!(store::aad_tokens::get(&key()).await.unwrap().is_none());
}

#[tokio::test]
async fn concurrent_get_token_refreshes_once() {
    let ctx = setup().await;
    let hub = hub_with(TokenSet::new("x", 0.0, "rt"));
    ctx.mock.on(&ctx.token_path(), vec![(200, token_payload("rt"))]);
    let c = cfg("gaih-gpt-5-1", "ropc");
    let tokens = futures::future::join_all((0..10).map(|_| hub.tokens.get_token(&c))).await;
    let set: std::collections::HashSet<String> = tokens.into_iter().map(Result::unwrap).collect();
    assert_eq!(set.len(), 1);
    assert_eq!(ctx.mock.calls_to(&ctx.token_path()).len(), 1);
}

// ── device code polling ──────────────────────────────────────────────

fn deps(f: impl Fn(oauth::BrowserJob, tokio::sync::watch::Receiver<bool>) -> oauth::BrowserFuture + Send + Sync + 'static) -> DeviceLoginDeps {
    DeviceLoginDeps { browser: Arc::new(f), sleep_override: Some(Duration::from_millis(20)) }
}

#[tokio::test]
async fn device_code_polling() {
    let ctx = setup().await;
    ctx.mock.on(
        &ctx.devicecode_path(),
        vec![(200, json!({"device_code": "dc", "user_code": "UC", "verification_uri": "https://login.microsoft.com/device", "interval": 0, "expires_in": 60}))],
    );
    ctx.mock.on(
        &ctx.token_path(),
        vec![
            (400, json!({"error": "authorization_pending"})),
            (400, json!({"error": "slow_down"})),
            (200, token_payload("rt-1")),
        ],
    );
    let seen = Arc::new(Mutex::new(String::new()));
    let s = seen.clone();
    let d = deps(move |job, mut done| {
        *s.lock().unwrap() = job.user_code.clone();
        Box::pin(async move {
            let _ = done.wait_for(|v| *v).await;
            Ok(())
        })
    });
    let ts = oauth::device_code_browser_login(&ctx.env, "u", "p", "", 30, &d).await.unwrap();
    assert_eq!(ts.account, "user@volvo.com");
    assert_eq!(*seen.lock().unwrap(), "UC");
}

#[tokio::test]
async fn device_code_browser_error_propagates() {
    let ctx = setup().await;
    ctx.mock.on(
        &ctx.devicecode_path(),
        vec![(200, json!({"device_code": "dc", "user_code": "UC", "verification_uri": "u", "interval": 0, "expires_in": 60}))],
    );
    ctx.mock.on(&ctx.token_path(), vec![(400, json!({"error": "authorization_pending"}))]);
    let d = deps(|_, _| Box::pin(async { Err(GenaihubAuthError::new("TOTP_MISSING", "no totp")) }));
    match oauth::device_code_browser_login(&ctx.env, "u", "p", "", 30, &d).await {
        Err(HubError::Auth(e)) => assert_eq!(e.code, "TOTP_MISSING"),
        other => panic!("unexpected {other:?}"),
    }
}

// ── GitHub Copilot token refresh (shares the serialised test DB) ─────

async fn copilot_config(name: &str, access: &str, refresh: &str, expires_in: f64) -> i64 {
    use crate::services::copilot::auth::now_epoch;
    let mut data = Map::new();
    for (k, v) in [
        ("name", json!(name)), ("api_base", json!("")), ("api_key", json!(access)), ("model", json!("m")),
        ("temperature", json!(0.1)), ("max_tokens", json!(4096)), ("is_default", json!(false)),
        ("provider", json!("github_copilot")),
    ] {
        data.insert(k.into(), v);
    }
    for r in store::llm_configs::list_all().await.unwrap() {
        if r.get("name") == Some(&json!(name)) {
            store::llm_configs::delete(r["id"].as_i64().unwrap()).await.unwrap();
        }
    }
    let id = store::llm_configs::create(data).await.unwrap()["id"].as_i64().unwrap();
    store::llm_configs::set_copilot_tokens(id, access, Some(refresh), Some(now_epoch() + expires_in), Some("octo"))
        .await
        .unwrap();
    id
}

async fn copilot_row(id: i64) -> Map<String, Value> {
    store::llm_configs::decrypt_api_key(store::llm_configs::get_by_id(id).await.unwrap().unwrap())
}

#[tokio::test]
async fn copilot_refresh_rotates_once_and_persists() {
    use crate::services::copilot::auth::{TEST_TOKEN_URL, access_token, now_epoch};
    let ctx = setup().await;
    let base = TEST_AUTHORITY.lock().unwrap().clone().unwrap();
    *TEST_TOKEN_URL.lock().unwrap() = Some(format!("{base}/gh/access_token"));
    ctx.mock.on(
        "/gh/access_token",
        vec![(200, json!({"access_token": "gho_new", "expires_in": 28800, "refresh_token": "ghr_new"}))],
    );
    let id = copilot_config("copilot-refresh", "gho_old", "ghr_old", 120.0).await;
    let row = copilot_row(id).await;

    // Two concurrent callers: one refresh, both get the new token.
    let (a, b) = tokio::join!(access_token(&row, 600), access_token(&row, 600));
    assert_eq!((a.unwrap(), b.unwrap()), ("gho_new".to_string(), "gho_new".to_string()));
    let calls = ctx.mock.calls_to("/gh/access_token");
    assert_eq!(calls.len(), 1);
    assert!(String::from_utf8_lossy(&calls[0].1).contains("refresh_token=ghr_old"));

    let saved = copilot_row(id).await;
    assert_eq!(saved["api_key"], json!("gho_new"));
    assert_eq!(saved["github_refresh_token"], json!("ghr_new"));
    assert!(saved["github_token_expires_at"].as_f64().unwrap() > now_epoch() + 28000.0);
    // The stored refresh token is encrypted at rest.
    let raw = store::llm_configs::get_by_id(id).await.unwrap().unwrap();
    assert_ne!(raw["github_refresh_token"], json!("ghr_new"));

    // Fresh tokens are used without another refresh.
    assert_eq!(access_token(&saved, 600).await.unwrap(), "gho_new");
    assert_eq!(ctx.mock.calls_to("/gh/access_token").len(), 1);
    *TEST_TOKEN_URL.lock().unwrap() = None;
}

#[tokio::test]
async fn copilot_rejected_refresh_signs_out() {
    use crate::services::copilot::auth::{TEST_TOKEN_URL, access_token};
    let ctx = setup().await;
    let base = TEST_AUTHORITY.lock().unwrap().clone().unwrap();
    *TEST_TOKEN_URL.lock().unwrap() = Some(format!("{base}/gh/access_token"));
    ctx.mock.on("/gh/access_token", vec![(200, json!({"error": "bad_refresh_token"}))]);
    let id = copilot_config("copilot-bad-refresh", "gho_old", "ghr_dead", -10.0).await;

    let err = access_token(&copilot_row(id).await, 600).await.unwrap_err();
    assert_eq!(err.code, "LOGIN_REQUIRED");
    let saved = copilot_row(id).await;
    assert_eq!(saved["api_key"], json!(""));
    assert_eq!(saved["github_login"], json!(""));
    assert_eq!(saved["github_refresh_token"], Value::Null);
    *TEST_TOKEN_URL.lock().unwrap() = None;
}