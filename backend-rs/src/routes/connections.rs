//! Connection management routes (port of app/routers/connections.py and
//! app/routers/connection_admin.py).

use std::collections::HashMap;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, header};
use axum::response::Response;
use axum::routing::{MethodRouter, delete, get, post};
use serde_json::{Map, Value, json};

use crate::app::SharedState;
use crate::error::{ApiError, ApiResult, created, json_response, no_content, ok};
use crate::services::connection_service as svc;
use crate::store::{self, Row};
use crate::validate::{parse_body, unprocessable};

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/v1/connections", with_allow(get(list_connections).post(create_connection), "GET, HEAD"))
        .route(
            "/api/v1/connections/test",
            // Starlette falls through to `/{name}` for PUT/DELETE on `/test`.
            with_allow(post(test_temp).put(update_test).delete(delete_test), "POST"),
        )
        .route("/api/v1/connections/{name}", with_allow(delete(delete_connection).put(update_connection), "PUT"))
        .route("/api/v1/connections/{name}/test", with_allow(post(test_connection), "POST"))
}

// ─── helpers shared by the connection-scoped route files ─────────────

/// Starlette answers an unmatched method with the `Allow` header of the
/// first route whose path matched.
pub(crate) fn with_allow(mr: MethodRouter<SharedState>, allow: &'static str) -> MethodRouter<SharedState> {
    mr.fallback(move || async move {
        let mut r = json_response(405, &json!({"detail": "Method Not Allowed"}));
        r.headers_mut().insert(header::ALLOW, HeaderValue::from_static(allow));
        r
    })
}

/// Starlette query parameters (last value wins for repeated keys).
pub(crate) struct QueryParams(HashMap<String, String>);

impl QueryParams {
    pub(crate) fn parse(raw: Option<&str>) -> Self {
        let mut m = HashMap::new();
        if let Some(q) = raw {
            for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
                m.insert(k.into_owned(), v.into_owned());
            }
        }
        QueryParams(m)
    }

    pub(crate) fn get(&self, k: &str) -> Option<&str> {
        self.0.get(k).map(|s| s.as_str())
    }

    pub(crate) fn str_or(&self, k: &str, default: &str) -> String {
        self.get(k).unwrap_or(default).to_string()
    }
}

/// Values of a validated body field map, as stored by the store layer.
fn bool_int(b: bool) -> Value {
    json!(b as i64)
}

// ─── handlers ────────────────────────────────────────────────────────

async fn list_connections() -> ApiResult<Response> {
    let connections = svc::get_connection_list().await?;
    ok(json!({"connections": connections}))
}

async fn test_connection(State(st): State<SharedState>, Path(name): Path<String>) -> ApiResult<Response> {
    let r = svc::test_single_connection(&st.pools, &name).await?;
    // response_model=TestConnectionResponse (latency_ms: float).
    let latency = match r.get("latency_ms") {
        Some(Value::Number(n)) => crate::json::float(n.as_f64().unwrap_or(0.0)),
        _ => crate::json::float(0.0),
    };
    let mut m = Map::new();
    m.insert("name".into(), r.get("name").cloned().unwrap_or(Value::Null));
    m.insert("status".into(), r.get("status").cloned().unwrap_or(Value::Null));
    m.insert("message".into(), r.get("message").cloned().unwrap_or(Value::Null));
    m.insert("latency_ms".into(), latency);
    ok(Value::Object(m))
}

async fn test_temp(State(st): State<SharedState>, body: Bytes) -> ApiResult<Response> {
    let mut b = parse_body(&body)?;
    let host = b.req_str("host", None, None);
    let port = b.int_or("port", 5432, None, None);
    let database = b.req_str("database", None, None);
    let username = b.req_str("username", None, None);
    let password = b.req_str("password", None, None);
    let ssl_mode = b.str_or("ssl_mode", "prefer");
    let query_timeout = b.int_or("query_timeout", 30, None, None);
    let tunnel_mode = b.bool_or("tunnel_mode", false);
    let tunnel_path = b.str_or("tunnel_path", "/pgwss");
    let tunnel_port = b.int_or("tunnel_port", 443, Some(1), Some(65535));
    let tunnel_auth_user = b.opt_str("tunnel_auth_user");
    let tunnel_auth_password = b.opt_str("tunnel_auth_password");
    b.finish()?;
    let mut params = Row::new();
    params.insert("host".into(), json!(host));
    params.insert("port".into(), json!(port));
    params.insert("database".into(), json!(database));
    params.insert("username".into(), json!(username));
    params.insert("password".into(), json!(password));
    params.insert("ssl_mode".into(), json!(ssl_mode));
    params.insert("query_timeout".into(), json!(query_timeout));
    params.insert("tunnel_mode".into(), json!(tunnel_mode));
    params.insert("tunnel_path".into(), json!(tunnel_path));
    params.insert("tunnel_port".into(), json!(tunnel_port));
    params.insert("tunnel_auth_user".into(), json!(tunnel_auth_user));
    params.insert("tunnel_auth_password".into(), json!(tunnel_auth_password));
    params.insert("pool_min".into(), json!(1));
    params.insert("pool_max".into(), json!(2));
    let r = svc::test_temp_connection(&st.pools, params).await;
    ok(Value::Object(r))
}

async fn create_connection(State(st): State<SharedState>, body: Bytes) -> ApiResult<Response> {
    let mut b = parse_body(&body)?;
    let mut data = Row::new();
    for k in ["name", "label", "host"] {
        let v = b.req_str(k, Some(1), None);
        data.insert(k.into(), json!(v));
    }
    data.insert("port".into(), json!(b.int_or("port", 5432, None, None)));
    for k in ["database", "username", "password"] {
        let v = b.req_str(k, Some(1), None);
        data.insert(k.into(), json!(v));
    }
    data.insert("ssl_mode".into(), json!(b.str_or("ssl_mode", "prefer")));
    data.insert("pool_min".into(), json!(b.int_or("pool_min", 2, Some(1), Some(50))));
    data.insert("pool_max".into(), json!(b.int_or("pool_max", 10, Some(1), Some(100))));
    data.insert("pool_idle".into(), json!(b.int_or("pool_idle", 300, Some(10), None)));
    data.insert("query_timeout".into(), json!(b.int_or("query_timeout", 30, Some(1), Some(300))));
    data.insert("tunnel_mode".into(), bool_int(b.bool_or("tunnel_mode", false)));
    data.insert("tunnel_path".into(), json!(b.str_or("tunnel_path", "/pgwss")));
    data.insert("tunnel_port".into(), json!(b.int_or("tunnel_port", 443, Some(1), Some(65535))));
    data.insert("tunnel_auth_user".into(), json!(b.opt_str("tunnel_auth_user")));
    data.insert("tunnel_auth_password".into(), json!(b.opt_str("tunnel_auth_password")));
    b.finish()?;

    let name = store::s(&data, "name");
    if store::connections::get_by_name(&name).await?.is_some() {
        return Err(ApiError::msg(409, format!("连接 '{name}' 已存在")));
    }
    let row = store::connections::create(data).await?;
    let row = store::connections::decrypt_password(row);
    match st.pools.create_pool_from_row(&row).await {
        Ok(pool) => st.pools.insert(&name, Some(pool)).await,
        Err(e) => {
            store::connections::delete(&name).await?;
            st.tunnels.stop(&name).await;
            return Err(ApiError::msg(400, format!("无法建立连接: {}", pool_error_detail(&e, &row))));
        }
    }
    created(svc::brief(&row, "disconnected"))
}

/// Error text for create/rebuild failures; tunnelled timeouts get a staged
/// message instead of the (empty) timeout error.
fn pool_error_detail(e: &crate::pg::PgError, row: &Row) -> String {
    if e.is_timeout() && crate::pg::is_tunnel_row(row) {
        crate::pg::TUNNEL_TIMEOUT_MESSAGE.to_string()
    } else {
        e.to_string()
    }
}

async fn update_by_name(st: SharedState, name: &str, body: &[u8]) -> ApiResult<Response> {
    let mut b = parse_body(body)?;
    let mut data = Row::new();
    let mut put = |k: &str, v: Option<Value>| {
        if let Some(v) = v {
            if v != json!("") {
                data.insert(k.to_string(), v);
            }
        }
    };
    for k in ["label", "host"] {
        put(k, b.opt_str(k).map(Value::from));
    }
    put("port", b.opt_int("port", None, None).map(Value::from));
    for k in ["database", "username", "password", "ssl_mode"] {
        put(k, b.opt_str(k).map(Value::from));
    }
    put("pool_min", b.opt_int("pool_min", Some(1), Some(50)).map(Value::from));
    put("pool_max", b.opt_int("pool_max", Some(1), Some(100)).map(Value::from));
    put("pool_idle", b.opt_int("pool_idle", Some(10), None).map(Value::from));
    put("query_timeout", b.opt_int("query_timeout", Some(1), Some(300)).map(Value::from));
    put("tunnel_mode", b.opt_bool("tunnel_mode").map(bool_int));
    put("tunnel_path", b.opt_str("tunnel_path").map(Value::from));
    put("tunnel_port", b.opt_int("tunnel_port", Some(1), Some(65535)).map(Value::from));
    put("tunnel_auth_user", b.opt_str("tunnel_auth_user").map(Value::from));
    put("tunnel_auth_password", b.opt_str("tunnel_auth_password").map(Value::from));
    if !b.ok() {
        return Err(unprocessable(b.errors));
    }

    let not_found = || ApiError::msg(404, format!("连接 '{name}' 不存在"));
    if store::connections::get_by_name(name).await?.is_none() {
        return Err(not_found());
    }
    if data.is_empty() {
        return Err(ApiError::msg(400, "未提供任何更新字段"));
    }
    let Some(row) = store::connections::update(name, data).await? else {
        return Err(not_found());
    };
    let row = store::connections::decrypt_password(row);
    if let Err(e) = st.pools.rebuild(name, &row).await {
        return Err(ApiError::msg(400, format!("无法重建连接池: {}", pool_error_detail(&e, &row))));
    }
    if !store::truthy(row.get("tunnel_mode")) {
        st.tunnels.stop(name).await;
    }
    ok(svc::brief(&row, "disconnected"))
}

async fn update_connection(State(st): State<SharedState>, Path(name): Path<String>, body: Bytes) -> ApiResult<Response> {
    update_by_name(st, &name, &body).await
}

async fn update_test(State(st): State<SharedState>, body: Bytes) -> ApiResult<Response> {
    update_by_name(st, "test", &body).await
}

async fn delete_by_name(st: SharedState, name: &str) -> ApiResult<Response> {
    st.pools.destroy(name).await;
    let deleted = store::connections::delete(name).await?;
    st.tunnels.stop(name).await;
    if !deleted {
        return Err(ApiError::msg(404, format!("连接 '{name}' 不存在")));
    }
    no_content()
}

async fn delete_connection(State(st): State<SharedState>, Path(name): Path<String>) -> ApiResult<Response> {
    delete_by_name(st, &name).await
}

async fn delete_test(State(st): State<SharedState>) -> ApiResult<Response> {
    delete_by_name(st, "test").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_last_value_wins() {
        let q = QueryParams::parse(Some("schema=a&schema=b+c&x=%E4%B8%AD&empty="));
        assert_eq!(q.get("schema"), Some("b c"));
        assert_eq!(q.get("x"), Some("中"));
        assert_eq!(q.get("empty"), Some(""));
        assert_eq!(q.get("missing"), None);
    }
}
