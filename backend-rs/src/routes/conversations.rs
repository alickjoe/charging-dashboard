//! Conversation management (port of `app/routers/conversations.py`).

use axum::Router;
use axum::body::Bytes;
use axum::extract::Path;
use axum::response::Response;
use axum::routing::{get, put};
use serde_json::{Map, Value, json};

use crate::app::SharedState;
use crate::error::{ApiError, ApiResult, created, no_content, ok};
use crate::store::{self, Row, conversations as cs};
use crate::validate::{self, parse_body, unprocessable};

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/v1/conversations", get(list_conversations).post(create_conversation))
        .route(
            "/api/v1/conversations/user-questions",
            get(list_user_questions).delete(delete_uq_as_id),
        )
        .route("/api/v1/conversations/{conversation_id}", get(get_conversation).delete(delete_conversation))
        .route("/api/v1/conversations/{conversation_id}/skill-ids", put(update_conversation_skills))
}

/// `_skill_list`: list passes through; raw JSON string → ints only (no bools).
fn skill_list(v: Option<&Value>) -> Value {
    match v {
        Some(Value::Array(a)) => Value::Array(a.clone()),
        Some(Value::String(s)) if !s.is_empty() => match serde_json::from_str::<Value>(s) {
            Ok(Value::Array(items)) => Value::Array(
                items
                    .into_iter()
                    .filter(|x| matches!(x, Value::Number(n) if n.as_i64().is_some() && !n.to_string().contains(['.', 'e', 'E'])))
                    .collect(),
            ),
            _ => json!([]),
        },
        _ => json!([]),
    }
}

fn schema_list(v: Option<&Value>) -> Value {
    match v {
        Some(Value::Array(a)) => Value::Array(a.clone()),
        other => cs::parse_connection_schemas(other),
    }
}

fn row_to_response(row: &Row) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), row.get("id").cloned().unwrap_or(Value::Null));
    m.insert("title".into(), row.get("title").cloned().unwrap_or(Value::Null));
    m.insert("connection_name".into(), row.get("connection_name").cloned().unwrap_or(Value::Null));
    m.insert("llm_config_id".into(), row.get("llm_config_id").cloned().unwrap_or(Value::Null));
    m.insert("connection_schemas".into(), schema_list(row.get("connection_schemas")));
    m.insert("message_count".into(), row.get("message_count").cloned().unwrap_or(json!(0)));
    m.insert("skill_ids".into(), skill_list(row.get("skill_ids")));
    let bound = row.get("bound_skill_ids").or_else(|| row.get("skill_ids"));
    m.insert("bound_skill_ids".into(), skill_list(bound));
    m.insert("created_at".into(), row.get("created_at").cloned().unwrap_or(Value::Null));
    m.insert("updated_at".into(), row.get("updated_at").cloned().unwrap_or(Value::Null));
    Value::Object(m)
}

fn message_response(row: &Value) -> Value {
    let get = |k: &str| row.get(k).cloned().unwrap_or(Value::Null);
    let mut m = Map::new();
    for k in ["id", "conversation_id", "role", "question", "answer_blocks", "llm_time_ms", "raw_messages"] {
        m.insert(k.into(), get(k));
    }
    m.insert("skill_ids".into(), row.get("skill_ids").cloned().unwrap_or(json!("[]")));
    m.insert("created_at".into(), get("created_at"));
    Value::Object(m)
}

fn detail_response(row: &Row) -> Value {
    let get = |k: &str| row.get(k).cloned().unwrap_or(Value::Null);
    let mut m = Map::new();
    for k in ["id", "title", "connection_name", "llm_config_id"] {
        m.insert(k.into(), get(k));
    }
    m.insert("connection_schemas".into(), schema_list(row.get("connection_schemas")));
    m.insert("skill_ids".into(), row.get("skill_ids").cloned().unwrap_or(json!([])));
    m.insert("bound_skill_ids".into(), row.get("bound_skill_ids").cloned().unwrap_or(json!([])));
    m.insert("created_at".into(), get("created_at"));
    m.insert("updated_at".into(), get("updated_at"));
    let msgs = match row.get("messages") {
        Some(Value::Array(a)) => a.iter().map(message_response).collect(),
        _ => vec![],
    };
    m.insert("messages".into(), Value::Array(msgs));
    Value::Object(m)
}

fn path_id(raw: &str) -> ApiResult<i64> {
    let mut errors = Vec::new();
    let id = validate::param_int("path", "conversation_id", Some(raw), None, None, None, &mut errors);
    if errors.is_empty() { Ok(id) } else { Err(unprocessable(errors)) }
}

fn not_found(id: i64) -> ApiError {
    ApiError::msg(404, format!("会话 ID={id} 不存在"))
}

async fn list_conversations() -> ApiResult<Response> {
    let rows = cs::list_all().await?;
    ok(Value::Array(rows.iter().map(row_to_response).collect()))
}

async fn list_user_questions() -> ApiResult<Response> {
    let rows = cs::get_all_user_questions().await?;
    ok(Value::Array(rows.into_iter().map(Value::Object).collect()))
}

async fn get_conversation(Path(raw): Path<String>) -> ApiResult<Response> {
    let id = path_id(&raw)?;
    match cs::get_by_id(id).await? {
        Some(row) => ok(detail_response(&row)),
        None => Err(not_found(id)),
    }
}

async fn create_conversation(body: Bytes) -> ApiResult<Response> {
    let mut b = parse_body(&body)?;
    let connection_name = b.req_str("connection_name", None, None);
    let llm_config_id = b.req_int("llm_config_id");
    let title = b.str_or("title", "");
    b.finish()?;
    let mut row = cs::create(&connection_name, llm_config_id, &title, "[]".into(), "[]".into()).await?;
    row.insert("message_count".into(), json!(0));
    created(row_to_response(&row))
}

async fn update_skills(raw: &str, body: &[u8]) -> ApiResult<Response> {
    let mut errors = Vec::new();
    let id = validate::param_int("path", "conversation_id", Some(raw), None, None, None, &mut errors);
    let mut b = parse_body(body)?;
    let skill_ids = b.opt_int_list("skill_ids").unwrap_or_default();
    errors.extend(std::mem::take(&mut b.errors));
    if !errors.is_empty() {
        return Err(unprocessable(errors));
    }
    if cs::get_by_id(id).await?.is_none() {
        return Err(not_found(id));
    }
    let mut unique: Vec<i64> = Vec::new();
    for sid in skill_ids {
        if !unique.contains(&sid) {
            unique.push(sid);
        }
    }
    if !unique.is_empty() {
        let found: Vec<i64> = store::skills::get_by_ids(unique.clone()).await?.iter().map(|r| store::i(r, "id")).collect();
        let unknown: Vec<i64> = unique.iter().copied().filter(|s| !found.contains(s)).collect();
        if !unknown.is_empty() {
            let list = unknown.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(", ");
            return Err(ApiError::msg(400, format!("未知技能 ID: [{list}]")));
        }
    }
    if cs::update_skill_ids(id, store::ids_json(&unique)).await?.is_none() {
        return Err(not_found(id));
    }
    ok(json!({"id": id, "bound_skill_ids": unique}))
}

async fn update_conversation_skills(Path(raw): Path<String>, body: Bytes) -> ApiResult<Response> {
    update_skills(&raw, &body).await
}

async fn delete_by_raw(raw: &str) -> ApiResult<Response> {
    let id = path_id(raw)?;
    if !cs::delete(id).await? {
        return Err(not_found(id));
    }
    no_content()
}

async fn delete_conversation(Path(raw): Path<String>) -> ApiResult<Response> {
    delete_by_raw(&raw).await
}

/// Starlette matches `DELETE /user-questions` against `/{conversation_id}` → 422.
async fn delete_uq_as_id() -> ApiResult<Response> {
    delete_by_raw("user-questions").await
}
