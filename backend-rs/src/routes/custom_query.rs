//! Custom SQL execution, saved queries and autocomplete
//! (port of app/routers/custom_query.py).

use std::time::Instant;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::response::Response;
use axum::routing::{get, post, put};
use serde_json::{Map, Value, json};

use crate::app::SharedState;
use crate::error::{ApiError, ApiResult, created, no_content, ok};
use crate::routes::connections::{QueryParams, with_allow};
use crate::services::autocomplete;
use crate::services::sql_validator::validate_readonly_sql;
use crate::store::{self, Row};
use crate::validate::{self, parse_body, unprocessable};

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/v1/connections/{name}/query", with_allow(post(execute_query), "POST"))
        .route(
            "/api/v1/connections/{name}/queries",
            with_allow(get(list_saved_queries).post(create_saved_query), "GET, HEAD"),
        )
        .route(
            "/api/v1/connections/{name}/queries/{query_id}",
            with_allow(put(update_saved_query).delete(delete_saved_query), "PUT"),
        )
        .route("/api/v1/connections/{name}/autocomplete", with_allow(get(autocomplete_route), "GET, HEAD"))
}

async fn execute_query(State(st): State<SharedState>, Path(name): Path<String>, body: Bytes) -> ApiResult<Response> {
    let mut b = parse_body(&body)?;
    let sql = b.req_str("sql", None, None);
    b.finish()?;

    let (is_valid, result) = validate_readonly_sql(&sql);
    if !is_valid {
        return Err(ApiError::msg(400, result));
    }
    let pool = st.pools.get_or_connect(&name).await.map_err(|e| ApiError::msg(404, e))?;
    let start = Instant::now();
    let q = pool
        .fetch_readonly(&result)
        .await
        .map_err(|e| ApiError::msg(400, format!("SQL 执行失败: {e}")))?;
    let exec_ms = start.elapsed().as_secs_f64() * 1000.0;

    let columns: Vec<Value> =
        if q.rows.is_empty() { Vec::new() } else { q.columns.iter().map(|c| json!(c)).collect() };
    let mut rows = Vec::with_capacity(q.rows.len());
    for r in &q.rows {
        let vals = r.iter().map(|v| v.try_pydantic()).collect::<Result<Vec<_>, _>>().map_err(ApiError::internal)?;
        rows.push(Value::Array(vals));
    }
    let mut m = Map::new();
    m.insert("columns".into(), Value::Array(columns));
    m.insert("rows".into(), Value::Array(rows));
    m.insert("execution_time_ms".into(), crate::json::float(crate::json::round2(exec_ms)));
    ok(Value::Object(m))
}

/// `SavedQueryResponse(**row)` in model field order.
fn saved_query_response(row: &Row) -> Value {
    let mut m = Map::new();
    for k in ["id", "connection_name", "name", "sql_text", "created_at", "updated_at"] {
        m.insert(k.into(), row.get(k).cloned().unwrap_or(Value::Null));
    }
    Value::Object(m)
}

async fn list_saved_queries(Path(name): Path<String>) -> ApiResult<Response> {
    let rows = store::saved_queries::list_by_connection(&name).await?;
    ok(Value::Array(rows.iter().map(saved_query_response).collect()))
}

async fn create_saved_query(Path(name): Path<String>, body: Bytes) -> ApiResult<Response> {
    let mut b = parse_body(&body)?;
    let qname = b.req_str("name", None, None);
    let sql_text = b.req_str("sql_text", None, None);
    b.finish()?;
    match store::saved_queries::create(&name, &qname, &sql_text).await {
        Ok(row) => created(saved_query_response(&row)),
        Err(e) => Err(ApiError::msg(409, format!("创建失败: {e}"))),
    }
}

async fn update_saved_query(Path((_name, query_id)): Path<(String, String)>, body: Bytes) -> ApiResult<Response> {
    let mut errors = Vec::new();
    let id = validate::param_int("path", "query_id", Some(&query_id), None, None, None, &mut errors);
    let mut b = parse_body(&body)?;
    let qname = b.req_str("name", None, None);
    let sql_text = b.req_str("sql_text", None, None);
    errors.extend(std::mem::take(&mut b.errors));
    if !errors.is_empty() {
        return Err(unprocessable(errors));
    }
    let Some(row) = store::saved_queries::update(id, &qname, &sql_text).await? else {
        return Err(ApiError::msg(404, "查询不存在"));
    };
    ok(saved_query_response(&row))
}

async fn delete_saved_query(Path((_name, query_id)): Path<(String, String)>) -> ApiResult<Response> {
    let mut errors = Vec::new();
    let id = validate::param_int("path", "query_id", Some(&query_id), None, None, None, &mut errors);
    if !errors.is_empty() {
        return Err(unprocessable(errors));
    }
    if !store::saved_queries::delete(id).await? {
        return Err(ApiError::msg(404, "查询不存在"));
    }
    no_content()
}

async fn autocomplete_route(
    State(st): State<SharedState>,
    Path(name): Path<String>,
    RawQuery(q): RawQuery,
) -> ApiResult<Response> {
    let q = QueryParams::parse(q.as_deref());
    let prefix = q.str_or("prefix", "");
    let sql = q.str_or("sql", "");
    let suggestions = autocomplete::suggestions(&st.pools, &name, &prefix, &sql).await;
    ok(json!({"suggestions": suggestions}))
}
