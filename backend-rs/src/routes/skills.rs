//! Skill (prompt template) management (port of `app/routers/skills.py`).

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use serde_json::{Map, Value, json};

use crate::app::SharedState;
use crate::error::{ApiError, ApiResult, created, no_content, ok};
use crate::routes::llm::{body_after_path, path_int};
use crate::services::llm_client::{ChatError, error_detail_q, http_client, send_chat};
use crate::store::{Row, conversations, llm_configs, skills};
use crate::util::pystr::py_strip;
use crate::validate::{self, parse_body};

pub const ENHANCE_SYSTEM_PROMPT: &str = "You are a prompt engineering expert. Your task is to improve user-provided prompt templates to make them clearer, more specific, and more effective for an AI data analyst.

## Rules
1. Keep the original intent and domain. Do NOT change what the prompt is asking for.
2. Add specificity: clarify vague terms, add context where helpful.
3. Structure the output: use bullet points or numbered steps if the prompt involves multiple steps.
4. Keep the enhanced prompt concise — do NOT make it significantly longer than the original.
5. Output ONLY the enhanced prompt text. No explanations, no markdown fences, no commentary.
6. Write the enhanced prompt in {language}.";

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/v1/skills", get(list_skills).post(create_skill))
        .route("/api/v1/skills/{skill_id}", get(get_skill).put(update_skill).delete(delete_skill))
        // Starlette matches GET/PUT/DELETE `/enhance` against `/{skill_id}` first.
        .route(
            "/api/v1/skills/enhance",
            get(|| get_skill(Path("enhance".into())))
                .put(|b: Bytes| update_skill(Path("enhance".into()), b))
                .delete(|| delete_skill(Path("enhance".into())))
                .post(enhance_prompt),
        )
}

fn not_found(id: i64) -> ApiError {
    ApiError::msg(404, format!("Skill ID={id} 不存在"))
}

fn row_to_response(row: &Row) -> Value {
    let mut m = Map::new();
    for k in [
        "id",
        "name",
        "description",
        "system_prompt",
        "user_prompt_template",
        "source_questions",
        "created_at",
        "updated_at",
    ] {
        m.insert(k.into(), row.get(k).cloned().unwrap_or(Value::Null));
    }
    Value::Object(m)
}

async fn list_skills() -> ApiResult<Response> {
    let rows = skills::list_all().await?;
    ok(Value::Array(rows.iter().map(row_to_response).collect()))
}

async fn get_skill(Path(raw): Path<String>) -> ApiResult<Response> {
    let id = path_int("skill_id", &raw)?;
    match skills::get_by_id(id).await? {
        Some(row) => ok(row_to_response(&row)),
        None => Err(not_found(id)),
    }
}

async fn create_skill(body: Bytes) -> ApiResult<Response> {
    let mut b = parse_body(&body)?;
    let name = b.req_str("name", None, None);
    let description = b.str_or("description", "");
    let system_prompt = b.str_or("system_prompt", "");
    let user_prompt_template = b.str_or("user_prompt_template", "");
    let source_questions = b.str_or("source_questions", "[]");
    b.finish()?;
    if skills::get_by_name(&name).await?.is_some() {
        return Err(ApiError::msg(409, format!("Skill '{name}' 已存在")));
    }
    let data: Row = json!({
        "name": name,
        "description": description,
        "system_prompt": system_prompt,
        "user_prompt_template": user_prompt_template,
        "source_questions": source_questions,
    })
    .as_object()
    .cloned()
    .unwrap_or_default();
    let row = skills::create(data).await?;
    created(row_to_response(&row))
}

async fn update_skill(Path(raw): Path<String>, body: Bytes) -> ApiResult<Response> {
    let mut path_errors = Vec::new();
    let id = validate::param_int("path", "skill_id", Some(&raw), None, None, None, &mut path_errors);
    let mut b = body_after_path(&body, path_errors)?;
    let mut data = Row::new();
    for k in ["name", "description", "system_prompt", "user_prompt_template", "source_questions"] {
        if let Some(v) = b.opt_str(k) {
            data.insert(k.into(), json!(v));
        }
    }
    b.finish()?;
    if data.is_empty() {
        return Err(ApiError::msg(400, "未提供任何更新字段"));
    }
    match skills::update(id, data).await? {
        Some(row) => ok(row_to_response(&row)),
        None => Err(not_found(id)),
    }
}

async fn delete_skill(Path(raw): Path<String>) -> ApiResult<Response> {
    let id = path_int("skill_id", &raw)?;
    if !skills::delete(id).await? {
        return Err(not_found(id));
    }
    conversations::remove_skill_id_everywhere(id).await?;
    no_content()
}

// ─── Prompt Enhancement ────────────────────────────────────────────

fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_i64() || n.is_u64() => "int",
        Value::Number(_) => "float",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// `v[key]` with Python's exception text on failure.
fn py_index_key<'a>(v: &'a Value, key: &str) -> Result<&'a Value, String> {
    match v {
        Value::Object(m) => m.get(key).ok_or_else(|| format!("'{key}'")),
        Value::Array(_) => Err("list indices must be integers or slices, not str".into()),
        Value::String(_) => Err("string indices must be integers, not 'str'".into()),
        other => Err(format!("'{}' object is not subscriptable", py_type_name(other))),
    }
}

/// `v[0]` with Python's exception text on failure.
fn py_index0(v: &Value) -> Result<&Value, String> {
    match v {
        Value::Array(a) => a.first().ok_or_else(|| "list index out of range".into()),
        Value::Object(_) => Err("0".into()),
        Value::String(s) if s.is_empty() => Err("string index out of range".into()),
        // `"..."[0]["message"]` fails on the next subscript.
        Value::String(_) => Err("string indices must be integers, not 'str'".into()),
        other => Err(format!("'{}' object is not subscriptable", py_type_name(other))),
    }
}

/// `resp.json()["choices"][0]["message"]["content"].strip()`.
fn extract_content(bytes: &[u8]) -> Result<String, String> {
    let data: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let choice0 = py_index0(py_index_key(&data, "choices")?)?;
    let content = py_index_key(py_index_key(choice0, "message")?, "content")?;
    match content {
        Value::String(s) => Ok(py_strip(s).to_string()),
        other => Err(format!("'{}' object has no attribute 'strip'", py_type_name(other))),
    }
}

async fn enhance_prompt(State(state): State<SharedState>, body: Bytes) -> ApiResult<Response> {
    let mut b = parse_body(&body)?;
    let raw_prompt = b.req_str("raw_prompt", None, None);
    let language = b.str_or("language", "zh");
    b.finish()?;

    let llm_row = match llm_configs::get_default().await? {
        Some(r) => r,
        None => match llm_configs::list_all().await?.into_iter().next() {
            Some(r) => r,
            None => return Err(ApiError::msg(400, "没有可用的 LLM 配置，请先配置一个 LLM")),
        },
    };
    let llm_row = llm_configs::decrypt_api_key(llm_row);
    let model = llm_row.get("model").cloned().unwrap_or(Value::Null);
    let lang_name = if language == "zh" { "Chinese" } else { "English" };
    let system_prompt = ENHANCE_SYSTEM_PROMPT.replace("{language}", lang_name);

    let client = http_client(&llm_row, 120);
    let req = json!({
        "model": model,
        "messages": [
            {"role": "system", "content": system_prompt},
            {"role": "user", "content": format!("Enhance the following prompt:\n\n{raw_prompt}")},
        ],
        "temperature": 0.3,
        "max_tokens": 2048,
    });
    let result = async {
        let resp = send_chat(&state.genaihub, &client, &llm_row, &req).await?;
        let status = resp.status;
        let quota = resp.quota.clone();
        Ok::<_, ChatError>((status, quota, resp.bytes().await?))
    }
    .await;
    match result {
        Ok((status, quota, bytes)) => {
            if status != 200 {
                return Err(ApiError::msg(
                    502,
                    format!("LLM API 调用失败: {}", error_detail_q(&llm_row, status, &bytes, quota.as_ref())),
                ));
            }
            match extract_content(&bytes) {
                Ok(content) => ok(json!({"enhanced_prompt": content})),
                Err(e) => Err(ApiError::msg(502, format!("增强请求失败: {e}"))),
            }
        }
        Err(ChatError::Auth(e)) => Err(ApiError::msg(502, format!("GenAI Hub 认证失败 [{}]: {}", e.code, e.message))),
        Err(ChatError::Timeout(_)) => Err(ApiError::msg(504, "LLM API 请求超时")),
        Err(e) => Err(ApiError::msg(502, format!("增强请求失败: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body as HttpBody;
    use tower::ServiceExt;

    #[test]
    fn extract_content_errors() {
        assert_eq!(extract_content(br#"{"choices": [{"message": {"content": " hi \n"}}]}"#).unwrap(), "hi");
        assert_eq!(extract_content(br#"{"x": 1}"#).unwrap_err(), "'choices'");
        assert_eq!(extract_content(br#"{"choices": []}"#).unwrap_err(), "list index out of range");
        assert_eq!(
            extract_content(br#"{"choices": [{"message": {"content": null}}]}"#).unwrap_err(),
            "'NoneType' object has no attribute 'strip'"
        );
    }

    #[tokio::test]
    async fn enhance_matches_skill_id_route_for_get_put_delete() {
        for method in ["GET", "PUT", "DELETE"] {
            let app = crate::app::router(crate::app::AppState::new());
            let req = http::Request::builder()
                .method(method)
                .uri("/api/v1/skills/enhance")
                .header("content-type", "application/json")
                .body(HttpBody::from("{}"))
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            assert_eq!(resp.status(), 422, "{method}");
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v["detail"][0]["type"], "int_parsing");
            assert_eq!(v["detail"][0]["loc"], json!(["path", "skill_id"]));
        }
    }
}
