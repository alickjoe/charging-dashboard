//! LLM configuration CRUD, AI-query settings, GenAI Hub and `/test` routes
//! (port of `app/routers/llm.py`; the nl-query endpoints live in `nl_query.rs`).

use std::time::Instant;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post, put};
use serde_json::{Map, Value, json};

use crate::app::SharedState;
use crate::error::{ApiError, ApiResult, created, no_content, ok};
use crate::json::{float, round2};
use crate::services::ai_query_settings;
use crate::services::copilot::auth::{SHORT_CALL_SECS, TokenPair};
use crate::services::copilot::{self, CopilotError};
use crate::services::genaihub::catalog;
use crate::services::genaihub::environments::{get_env, list_envs};
use crate::services::genaihub::rate_limiter;
use crate::services::genaihub::errors::{GenaihubAuthError, HubError};
use crate::services::genaihub::token_manager::cache_key;
use crate::services::llm_client::{ChatError, error_detail_q, http_client, is_genaihub, send_chat};
use crate::store::{self, Row, llm_configs};
use crate::util::pystr::{py_head, py_strip};
use crate::util::pyval::{py_str, py_truthy};
use crate::validate::{self, Body, Bound, make_err, parse_body, unprocessable};

const PROVIDERS: [&str; 3] = ["openai_compatible", "genaihub", copilot::PROVIDER];
const ENVS: [&str; 2] = ["qa", "prd"];
const AUTH_MODES: [&str; 2] = ["ropc", "device_browser"];

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/v1/ai-query-settings", get(get_ai_query_settings).put(put_ai_query_settings))
        .route("/api/v1/llm-configs", get(list_llm_configs).post(create_llm_config))
        .route("/api/v1/llm-configs/{config_id}", put(update_llm_config).delete(delete_llm_config))
        .route("/api/v1/genaihub/environments", get(genaihub_environments))
        .route("/api/v1/genaihub/login", post(genaihub_login))
        .route("/api/v1/llm-configs/{config_id}/genaihub/status", get(genaihub_status))
        .route("/api/v1/llm-configs/{config_id}/genaihub/models", get(genaihub_models))
        .route("/api/v1/llm-configs/{config_id}/genaihub/logout", post(genaihub_logout))
        .route("/api/v1/github-copilot/info", get(copilot_info))
        .route("/api/v1/github-copilot/login", post(copilot_login))
        .route("/api/v1/github-copilot/login/{login_id}", get(copilot_login_status).delete(copilot_login_cancel))
        .route("/api/v1/llm-configs/{config_id}/github-copilot/models", get(copilot_models))
        .route("/api/v1/llm-configs/{config_id}/github-copilot/logout", post(copilot_logout))
        .route("/api/v1/llm-configs/{config_id}/test", post(test_llm_config))
}

// ─── shared helpers (also used by nl_query.rs / skills.rs) ──────────

/// Validate an int path parameter.
pub(crate) fn path_int(name: &str, raw: &str) -> ApiResult<i64> {
    let mut errors = Vec::new();
    let id = validate::param_int("path", name, Some(raw), None, None, None, &mut errors);
    if errors.is_empty() { Ok(id) } else { Err(unprocessable(errors)) }
}

/// Parse a JSON body after path parameters were validated: FastAPI reports
/// path errors first, then body errors, in one 422 (a JSON decode error alone).
pub(crate) fn body_after_path(bytes: &[u8], path_errors: Vec<Value>) -> ApiResult<Body> {
    if path_errors.is_empty() {
        return parse_body(bytes);
    }
    let mut errors = path_errors;
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        errors.push(make_err("missing", vec![json!("body")], "Field required".into(), &Value::Null, None));
        return Err(unprocessable(errors));
    }
    match serde_json::from_slice::<Value>(bytes) {
        Err(_) => parse_body(bytes),
        Ok(Value::Object(_)) => {
            let mut b = parse_body(bytes)?;
            b.errors = errors;
            Ok(b)
        }
        Ok(other) => {
            errors.push(make_err(
                "model_attributes_type",
                vec![json!("body")],
                "Input should be a valid dictionary or object to extract fields from".into(),
                &other,
                None,
            ));
            Err(unprocessable(errors))
        }
    }
}

/// Pydantic `model_validator` failure (`ValueError`) → 422.
pub(crate) fn model_value_error(b: &Body, text: &str) -> ApiError {
    unprocessable(vec![make_err(
        "value_error",
        vec![json!("body")],
        format!("Value error, {text}"),
        b.whole(),
        Some(json!({"error": {}})),
    )])
}

fn config_not_found(id: i64) -> ApiError {
    ApiError::msg(404, format!("LLM 配置 ID={id} 不存在"))
}

fn get_opt(row: &Row, k: &str) -> Value {
    row.get(k).cloned().unwrap_or(Value::Null)
}

fn provider_of(row: &Row) -> String {
    match row.get("provider") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => "openai_compatible".into(),
    }
}

fn as_float(v: &Value) -> Value {
    match v {
        Value::Number(n) => n.as_f64().map(float).unwrap_or(Value::Null),
        other => other.clone(),
    }
}

fn row_to_response(row: &Row) -> Value {
    let provider = provider_of(row);
    let genaihub = provider == "genaihub";
    let masked = if genaihub || provider == copilot::PROVIDER {
        String::new()
    } else {
        llm_configs::mask_api_key(&store::s(row, "api_key"))
    };
    let mut m = Map::new();
    m.insert("id".into(), get_opt(row, "id"));
    m.insert("name".into(), get_opt(row, "name"));
    m.insert("api_base".into(), get_opt(row, "api_base"));
    m.insert("api_key_masked".into(), json!(masked));
    m.insert("model".into(), get_opt(row, "model"));
    m.insert("temperature".into(), as_float(&get_opt(row, "temperature")));
    m.insert("max_tokens".into(), get_opt(row, "max_tokens"));
    m.insert("is_default".into(), json!(store::truthy(row.get("is_default"))));
    m.insert("created_at".into(), get_opt(row, "created_at"));
    m.insert("updated_at".into(), get_opt(row, "updated_at"));
    m.insert("provider".into(), json!(provider_of(row)));
    m.insert("genaihub_env".into(), get_opt(row, "genaihub_env"));
    m.insert("auth_mode".into(), get_opt(row, "auth_mode"));
    m.insert("aad_username".into(), get_opt(row, "aad_username"));
    m.insert("has_totp_secret".into(), json!(store::truthy(row.get("aad_totp_secret"))));
    m.insert("genaihub_tier".into(), if genaihub { json!(rate_limiter::tier_name(row)) } else { Value::Null });
    let github_login = or_empty(row, "github_login");
    m.insert("github_login".into(), if github_login.is_empty() { Value::Null } else { json!(github_login) });
    Value::Object(m)
}

/// `row.get(k) or ""` as a string.
fn or_empty(row: &Row, k: &str) -> String {
    match row.get(k) {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    }
}

/// Drop a cached GenAI Hub login once no config references it any more.
async fn cleanup_token_cache(state: &SharedState, env_key: &str, username: &str) -> ApiResult<()> {
    if env_key.is_empty() || username.is_empty() {
        return Ok(());
    }
    let key = cache_key(env_key, username);
    for r in llm_configs::list_all().await? {
        if r.get("provider") == Some(&json!("genaihub"))
            && cache_key(&or_empty(&r, "genaihub_env"), &or_empty(&r, "aad_username")) == key
        {
            return Ok(());
        }
    }
    state.genaihub.tokens.logout(env_key, username).await?;
    Ok(())
}

fn validate_genaihub_model(model: &str) -> ApiResult<()> {
    match catalog::validate_model_name(model) {
        Some(err) => Err(ApiError::msg(400, err)),
        None => Ok(()),
    }
}

fn auth_http_error(exc: &GenaihubAuthError) -> ApiError {
    ApiError::new(400, json!({"code": exc.code, "message": exc.message}))
}

async fn genaihub_row(config_id: i64) -> ApiResult<Row> {
    let Some(row) = llm_configs::get_by_id(config_id).await? else {
        return Err(config_not_found(config_id));
    };
    if row.get("provider") != Some(&json!("genaihub")) {
        return Err(ApiError::msg(400, "该配置不是 GenAI Hub 提供商"));
    }
    Ok(llm_configs::decrypt_api_key(row))
}

/// `str(row[k])` for a key that must exist (`None` → "None").
fn key_str(row: &Row, k: &str) -> String {
    row.get(k).map(py_str).unwrap_or_else(|| "None".into())
}

// ─── AI query settings ─────────────────────────────────────────────

fn settings_response(values: &ai_query_settings::AiQuerySettings) -> Value {
    json!({"values": values.to_json(), "defaults": ai_query_settings::defaults_json()})
}

async fn get_ai_query_settings() -> ApiResult<Response> {
    let values = ai_query_settings::load().await?;
    ok(settings_response(&values))
}

const SETTINGS_FIELDS: [(&str, i64, i64); 8] = [
    ("max_rounds", 1, 2000),
    ("max_tokens", 1, 32768),
    ("request_timeout_sec", 10, 1800),
    ("max_result_rows", 10, 1000),
    ("auto_continue_rounds", 0, 5),
    ("max_history_messages", 0, 200),
    ("max_tool_calls", 10, 3000),
    ("max_query_seconds", 60, 7200),
];

async fn put_ai_query_settings(body: Bytes) -> ApiResult<Response> {
    let mut b = parse_body(&body)?;
    let mut patch = Vec::new();
    for (name, ge, le) in SETTINGS_FIELDS {
        let present = b.has(name);
        let v = b.opt_int(name, Some(ge), Some(le));
        if present {
            patch.push((name.to_string(), v));
        }
    }
    b.finish()?;
    let values = ai_query_settings::save(patch).await?;
    ok(settings_response(&values))
}

// ─── LLM config CRUD ───────────────────────────────────────────────

async fn list_llm_configs() -> ApiResult<Response> {
    let rows = llm_configs::list_all().await?;
    ok(Value::Array(rows.iter().map(row_to_response).collect()))
}

fn opt_json(v: Option<String>) -> Value {
    v.map(Value::String).unwrap_or(Value::Null)
}

/// `(tokens, github login)` from a finished device-flow login.
fn copilot_login_token(state: &SharedState, login_id: Option<&str>) -> ApiResult<(TokenPair, String)> {
    let id = login_id.unwrap_or("").trim();
    if id.is_empty() {
        return Err(ApiError::msg(400, "请先登录 GitHub Copilot"));
    }
    state
        .copilot
        .logins
        .token(id)
        .ok_or_else(|| ApiError::msg(400, "GitHub 登录已过期或未完成，请重新登录"))
}

async fn create_llm_config(State(state): State<SharedState>, body: Bytes) -> ApiResult<Response> {
    let mut b = parse_body(&body)?;
    let name = b.req_str("name", None, None);
    let api_base = b.str_or("api_base", "");
    let api_key = b.str_or("api_key", "");
    let model = b.str_or("model", "gpt-4o");
    let temperature = b.float_or("temperature", 0.1, Some(Bound::I(0)), Some(Bound::I(2)));
    let max_tokens = b.int_or("max_tokens", 4096, Some(1), Some(32768));
    let is_default = b.bool_or("is_default", false);
    let provider = b.literal_or("provider", "openai_compatible", &PROVIDERS);
    let genaihub_env = b.opt_literal("genaihub_env", &ENVS);
    let auth_mode = b.opt_literal("auth_mode", &AUTH_MODES);
    let aad_username = b.opt_str("aad_username");
    let aad_password = b.opt_str("aad_password");
    let aad_totp_secret = b.opt_str("aad_totp_secret");
    let genaihub_tier = b.opt_literal("genaihub_tier", &rate_limiter::TIER_VALUES);
    let copilot_login_id = b.opt_str("copilot_login_id");
    if !b.ok() {
        return Err(unprocessable(std::mem::take(&mut b.errors)));
    }
    let mut copilot_account: Option<(TokenPair, String)> = None;
    if provider == copilot::PROVIDER {
        if py_strip(&model).is_empty() {
            return Err(ApiError::msg(400, "请选择 GitHub Copilot 模型"));
        }
        copilot_account = Some(copilot_login_token(&state, copilot_login_id.as_deref())?);
    } else if provider == "genaihub" {
        let mut missing = Vec::new();
        let fields = [
            ("genaihub_env", &genaihub_env),
            ("auth_mode", &auth_mode),
            ("aad_username", &aad_username),
            ("aad_password", &aad_password),
        ];
        for (f, v) in fields {
            if v.as_deref().unwrap_or("").is_empty() {
                missing.push(f);
            }
        }
        if !missing.is_empty() {
            return Err(model_value_error(&b, &format!("GenAI Hub 配置缺少字段: {}", missing.join(", "))));
        }
    } else if api_base.is_empty() || api_key.is_empty() {
        return Err(model_value_error(&b, "OpenAI 兼容配置需要填写 api_base 和 api_key"));
    }

    for r in llm_configs::list_all().await? {
        if r.get("name") == Some(&json!(name)) {
            return Err(ApiError::msg(409, format!("LLM 配置 '{name}' 已存在")));
        }
    }

    let mut data = Map::new();
    data.insert("name".into(), json!(name));
    data.insert("api_base".into(), json!(api_base));
    data.insert("api_key".into(), json!(api_key));
    data.insert("model".into(), json!(model));
    data.insert("temperature".into(), float(temperature));
    data.insert("max_tokens".into(), json!(max_tokens));
    data.insert("is_default".into(), json!(is_default));
    data.insert("provider".into(), json!(provider));
    data.insert("genaihub_env".into(), opt_json(genaihub_env.clone()));
    data.insert("auth_mode".into(), opt_json(auth_mode));
    data.insert("aad_username".into(), opt_json(aad_username.clone()));
    data.insert("aad_password".into(), opt_json(aad_password));
    data.insert("aad_totp_secret".into(), opt_json(aad_totp_secret));
    data.insert("genaihub_tier".into(), json!(genaihub_tier.unwrap_or_else(|| rate_limiter::DEFAULT_TIER.into())));
    if provider == "genaihub" {
        validate_genaihub_model(&model)?;
        let env = get_env(genaihub_env.as_deref().unwrap_or("")).map_err(ApiError::internal)?;
        data.insert("api_base".into(), json!(env.base_url));
        data.insert("api_key".into(), json!(""));
        data.insert("aad_username".into(), json!(py_strip(aad_username.as_deref().unwrap_or(""))));
    } else {
        for f in ["genaihub_env", "auth_mode", "aad_username", "aad_password", "aad_totp_secret", "genaihub_tier"] {
            data.insert(f.into(), Value::Null);
        }
    }
    if let Some((tokens, login)) = &copilot_account {
        data.insert("api_base".into(), json!(""));
        data.insert("api_key".into(), json!(tokens.access));
        data.insert("model".into(), json!(py_strip(&model)));
        data.insert("github_login".into(), json!(login));
    }
    let row = llm_configs::create(data).await?;
    if let Some((tokens, login)) = &copilot_account {
        let id = row.get("id").and_then(Value::as_i64).unwrap_or_default();
        llm_configs::set_copilot_tokens(id, &tokens.access, tokens.refresh.as_deref(), tokens.expires_at, Some(login))
            .await?;
    }
    if let Some(id) = copilot_login_id.as_deref().filter(|_| provider == copilot::PROVIDER) {
        state.copilot.logins.cancel(id.trim());
    }
    created(row_to_response(&row))
}

async fn update_llm_config(
    State(state): State<SharedState>,
    Path(raw): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let mut path_errors = Vec::new();
    let config_id = validate::param_int("path", "config_id", Some(&raw), None, None, None, &mut path_errors);
    let mut b = body_after_path(&body, path_errors)?;
    let mut data = Map::new();
    let mut put = |k: &str, v: Option<Value>| {
        if let Some(v) = v {
            data.insert(k.into(), v);
        }
    };
    put("name", b.opt_str("name").map(Value::String));
    put("api_base", b.opt_str("api_base").map(Value::String));
    put("api_key", b.opt_str("api_key").map(Value::String));
    put("model", b.opt_str("model").map(Value::String));
    put("temperature", b.opt_float("temperature", Some(Bound::I(0)), Some(Bound::I(2))).map(float));
    put("max_tokens", b.opt_int("max_tokens", Some(1), Some(32768)).map(|v| json!(v)));
    put("is_default", b.opt_bool("is_default").map(Value::Bool));
    put("provider", b.opt_literal("provider", &PROVIDERS).map(Value::String));
    put("genaihub_env", b.opt_literal("genaihub_env", &ENVS).map(Value::String));
    put("auth_mode", b.opt_literal("auth_mode", &AUTH_MODES).map(Value::String));
    put("aad_username", b.opt_str("aad_username").map(Value::String));
    put("aad_password", b.opt_str("aad_password").map(Value::String));
    put("aad_totp_secret", b.opt_str("aad_totp_secret").map(Value::String));
    put("genaihub_tier", b.opt_literal("genaihub_tier", &rate_limiter::TIER_VALUES).map(Value::String));
    let copilot_login_id = b.opt_str("copilot_login_id");
    let clear_totp = b.bool_or("clear_totp_secret", false);
    if clear_totp {
        put("clear_totp_secret", Some(Value::Bool(true)));
    }
    b.finish()?;
    if data.is_empty() && copilot_login_id.is_none() {
        return Err(ApiError::msg(400, "未提供任何更新字段"));
    }

    let Some(existing) = llm_configs::get_by_id(config_id).await? else {
        return Err(config_not_found(config_id));
    };
    let mut merged = existing.clone();
    for (k, v) in &data {
        merged.insert(k.clone(), v.clone());
    }
    let existing_genaihub = existing.get("provider") == Some(&json!("genaihub"));
    let existing_copilot = copilot::is_copilot(&existing);
    let mut new_tokens: Option<TokenPair> = None;
    if copilot::is_copilot(&merged) {
        if copilot_login_id.is_some() || !existing_copilot {
            let (tokens, login) = copilot_login_token(&state, copilot_login_id.as_deref())?;
            data.insert("api_key".into(), json!(tokens.access));
            data.insert("github_login".into(), json!(login));
            new_tokens = Some(tokens);
        }
        if !store::truthy(merged.get("model")) {
            return Err(ApiError::msg(400, "请选择 GitHub Copilot 模型"));
        }
        data.insert("api_base".into(), json!(""));
        for f in ["genaihub_env", "auth_mode", "aad_username", "genaihub_tier"] {
            data.insert(f.into(), json!(""));
        }
    } else if merged.get("provider") == Some(&json!("genaihub")) {
        let mut missing: Vec<&str> = ["genaihub_env", "auth_mode", "aad_username"]
            .into_iter()
            .filter(|f| !store::truthy(merged.get(*f)))
            .collect();
        if !store::truthy(existing.get("aad_password")) && !store::truthy(data.get("aad_password")) {
            missing.push("aad_password");
        }
        if !missing.is_empty() {
            return Err(ApiError::msg(400, format!("GenAI Hub 配置缺少字段: {}", missing.join(", "))));
        }
        let model = match merged.get("model") {
            Some(v) if py_truthy(v) => py_str(v),
            _ => String::new(),
        };
        validate_genaihub_model(&model)?;
        let env = get_env(&key_str(&merged, "genaihub_env")).map_err(ApiError::internal)?;
        data.insert("api_base".into(), json!(env.base_url));
        if !existing_genaihub {
            data.insert("api_key".into(), json!(""));
        }
        if let Some(Value::String(u)) = data.get("aad_username") {
            let u = py_strip(u).to_string();
            data.insert("aad_username".into(), json!(u));
        }
    } else if (existing_genaihub || existing_copilot)
        && (!store::truthy(merged.get("api_base")) || !store::truthy(data.get("api_key")))
    {
        return Err(ApiError::msg(400, "切换为 OpenAI 兼容需要填写 api_base 和 api_key"));
    }
    if existing_copilot && !copilot::is_copilot(&merged) {
        data.insert("github_login".into(), json!(""));
    }

    let Some(row) = llm_configs::update(config_id, data).await? else {
        return Err(config_not_found(config_id));
    };
    if let Some(tokens) = &new_tokens {
        llm_configs::set_copilot_tokens(config_id, &tokens.access, tokens.refresh.as_deref(), tokens.expires_at, None)
            .await?;
    } else if existing_copilot && !copilot::is_copilot(&row) {
        llm_configs::clear_copilot_refresh(config_id).await?;
    }
    if let Some(id) = copilot_login_id.as_deref().filter(|_| copilot::is_copilot(&row)) {
        state.copilot.logins.cancel(id.trim());
    }
    if existing_genaihub
        && (row.get("provider") != Some(&json!("genaihub"))
            || get_opt(&row, "genaihub_env") != get_opt(&existing, "genaihub_env")
            || or_empty(&row, "aad_username").to_lowercase() != or_empty(&existing, "aad_username").to_lowercase())
    {
        cleanup_token_cache(&state, &or_empty(&existing, "genaihub_env"), &or_empty(&existing, "aad_username"))
            .await?;
    }
    ok(row_to_response(&row))
}

async fn delete_llm_config(State(state): State<SharedState>, Path(raw): Path<String>) -> ApiResult<Response> {
    let config_id = path_int("config_id", &raw)?;
    let existing = llm_configs::get_by_id(config_id).await?;
    if !llm_configs::delete(config_id).await? {
        return Err(config_not_found(config_id));
    }
    if let Some(existing) = existing {
        if existing.get("provider") == Some(&json!("genaihub")) {
            cleanup_token_cache(&state, &or_empty(&existing, "genaihub_env"), &or_empty(&existing, "aad_username"))
                .await?;
        }
    }
    no_content()
}

// ─── GenAI Hub (Entra ID) ──────────────────────────────────────────

async fn genaihub_environments() -> ApiResult<Response> {
    ok(list_envs())
}

async fn genaihub_login(State(state): State<SharedState>, body: Bytes) -> ApiResult<Response> {
    let mut b = parse_body(&body)?;
    let env = b.req_literal("env", &ENVS);
    let auth_mode = b.req_literal("auth_mode", &AUTH_MODES);
    let username = b.str_or("username", "");
    let password = b.str_or("password", "");
    let totp_secret = b.str_or("totp_secret", "");
    let config_id = b.opt_int("config_id", None, None);
    b.finish()?;

    let (mut username, mut password, mut totp) = (py_strip(&username).to_string(), password, totp_secret);
    if let Some(cid) = config_id {
        let saved = genaihub_row(cid).await?;
        if username.is_empty() {
            username = or_empty(&saved, "aad_username");
        }
        if password.is_empty() {
            password = or_empty(&saved, "aad_password");
        }
        if totp.is_empty() {
            totp = or_empty(&saved, "aad_totp_secret");
        }
    }
    let token = match state.genaihub.tokens.login(&env, &auth_mode, &username, &password, &totp).await {
        Ok(t) => t,
        Err(HubError::Auth(exc)) => return Err(auth_http_error(&exc)),
        Err(other) => return Err(ApiError::internal(other)),
    };
    let (models, models_error) = match state.genaihub.catalog.list_models(&env, &token.access_token, false).await {
        Ok(m) => (m, Value::Null),
        Err(exc) => (Vec::new(), json!(format!("模型目录获取失败: {}", py_head(&exc.to_string(), 300)))),
    };
    let account = if token.account.is_empty() { username } else { token.account.clone() };
    ok(json!({
        "account": account,
        "expires_at": float(token.expires_at),
        "models": models,
        "models_error": models_error,
    }))
}

async fn genaihub_status(State(state): State<SharedState>, Path(raw): Path<String>) -> ApiResult<Response> {
    let config_id = path_int("config_id", &raw)?;
    let row = genaihub_row(config_id).await?;
    let status = state
        .genaihub
        .tokens
        .status(&key_str(&row, "genaihub_env"), &or_empty(&row, "aad_username"))
        .await?;
    ok(status)
}

async fn genaihub_models(State(state): State<SharedState>, Path(raw): Path<String>) -> ApiResult<Response> {
    let config_id = path_int("config_id", &raw)?;
    let row = genaihub_row(config_id).await?;
    let result = async {
        let token = state.genaihub.tokens.get_token(&row).await?;
        state.genaihub.catalog.list_models(&key_str(&row, "genaihub_env"), &token, true).await
    }
    .await;
    match result {
        Ok(models) => ok(Value::Array(models)),
        Err(HubError::Auth(exc)) => Err(auth_http_error(&exc)),
        Err(HubError::Http { message, .. }) => {
            Err(ApiError::msg(502, format!("模型目录获取失败: {}", py_head(&message, 300))))
        }
        Err(other) => Err(ApiError::internal(other)),
    }
}

async fn genaihub_logout(State(state): State<SharedState>, Path(raw): Path<String>) -> ApiResult<Response> {
    let config_id = path_int("config_id", &raw)?;
    let row = genaihub_row(config_id).await?;
    state
        .genaihub
        .tokens
        .logout(&key_str(&row, "genaihub_env"), &or_empty(&row, "aad_username"))
        .await?;
    no_content()
}

// ─── GitHub Copilot (device flow + Copilot SDK sidecar) ────────────

fn copilot_http_error(e: &CopilotError) -> ApiError {
    let status = if e.code == "NETWORK" || e.code == "TIMEOUT" { 502 } else { 400 };
    ApiError::new(status, e.to_json())
}

async fn copilot_row(config_id: i64) -> ApiResult<Row> {
    let Some(row) = llm_configs::get_by_id(config_id).await? else {
        return Err(config_not_found(config_id));
    };
    if !copilot::is_copilot(&row) {
        return Err(ApiError::msg(400, "该配置不是 GitHub Copilot 提供商"));
    }
    Ok(llm_configs::decrypt_api_key(row))
}

async fn copilot_info() -> ApiResult<Response> {
    ok(json!({"available": copilot::sidecar::script_path().is_file()}))
}

async fn copilot_login(State(state): State<SharedState>) -> ApiResult<Response> {
    match copilot::device::start(state).await {
        Ok(v) => ok(v),
        Err(e) => Err(copilot_http_error(&e)),
    }
}

async fn copilot_login_status(State(state): State<SharedState>, Path(login_id): Path<String>) -> ApiResult<Response> {
    match state.copilot.logins.status(&login_id) {
        Some(v) => ok(v),
        None => Err(ApiError::msg(404, "登录会话不存在或已过期，请重新登录")),
    }
}

async fn copilot_login_cancel(State(state): State<SharedState>, Path(login_id): Path<String>) -> ApiResult<Response> {
    state.copilot.logins.cancel(&login_id);
    no_content()
}

async fn copilot_models(Path(raw): Path<String>) -> ApiResult<Response> {
    let config_id = path_int("config_id", &raw)?;
    let row = copilot_row(config_id).await?;
    let result = async {
        let token = copilot::auth::access_token(&row, SHORT_CALL_SECS).await?;
        copilot::sidecar::list_models(&token).await
    }
    .await;
    match result {
        Ok((_, models)) => ok(Value::Array(models)),
        Err(e) => Err(copilot_http_error(&e)),
    }
}

async fn copilot_logout(Path(raw): Path<String>) -> ApiResult<Response> {
    let config_id = path_int("config_id", &raw)?;
    copilot_row(config_id).await?;
    llm_configs::set_copilot_tokens(config_id, "", None, None, Some("")).await?;
    no_content()
}

// ─── /test ─────────────────────────────────────────────────────────

fn test_response(status: &str, message: String, latency_ms: Value) -> ApiResult<Response> {
    ok(json!({"status": status, "message": message, "latency_ms": latency_ms}))
}

async fn test_llm_config(State(state): State<SharedState>, Path(raw): Path<String>) -> ApiResult<Response> {
    let config_id = path_int("config_id", &raw)?;
    let Some(row) = llm_configs::get_by_id(config_id).await? else {
        return Err(config_not_found(config_id));
    };
    let row = llm_configs::decrypt_api_key(row);
    let model = get_opt(&row, "model");
    let model_s = py_str(&model);
    let genaihub = is_genaihub(&row);

    let start = Instant::now();
    let result = async {
        let client = http_client(&row, if genaihub { 60 } else { 15 });
        let body = json!({
            "model": model,
            "messages": [{"role": "user", "content": "Hi"}],
            "max_tokens": if genaihub { 16 } else { 5 },
        });
        let resp = send_chat(&state.genaihub, &client, &row, &body).await?;
        let status = resp.status;
        let quota = resp.quota.clone();
        let bytes = resp.bytes().await?;
        Ok::<_, ChatError>((status, quota, bytes))
    }
    .await;
    match result {
        Ok((status, quota, bytes)) => {
            let latency = round2(start.elapsed().as_secs_f64() * 1000.0);
            if status == 200 {
                let mut message = format!("连接成功 (模型: {model_s})");
                if genaihub && !catalog::supports_tools(&model_s) {
                    message.push_str("；注意：该模型在 chat/completions 上不支持工具调用，不能用于 AI 查询");
                }
                test_response("ok", message, float(latency))
            } else {
                let detail = error_detail_q(&row, status, &bytes, quota.as_ref());
                test_response("error", format!("API 返回错误 ({status}): {detail}"), float(latency))
            }
        }
        Err(ChatError::Auth(e)) => {
            test_response("error", format!("GenAI Hub 认证失败 [{}]: {}", e.code, e.message), json!(0))
        }
        Err(ChatError::Timeout(_)) => test_response("error", "连接超时".into(), json!(0)),
        Err(e) => test_response("error", format!("连接失败: {e}"), json!(0)),
    }
}
