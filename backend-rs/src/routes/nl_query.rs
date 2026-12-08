//! Natural-language query endpoints (port of the nl-query parts of
//! `app/routers/llm.py`): single-shot `/nl-query` and the SSE agent stream.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body as HttpBody, Bytes};
use axum::extract::State;
use axum::http::{HeaderValue, header};
use axum::response::Response;
use axum::routing::post;
use futures::StreamExt;
use serde_json::{Value, json};

use crate::app::SharedState;
use crate::error::{ApiError, ApiResult, ok};
use crate::json::{SPACED_ASCII, SPACED_UTF8, dumps};
use crate::services::agent::{AgentRequest, ConnSel, run_agent_stream};
use crate::services::ai_query_settings;
use crate::services::llm_service::{NlError, execute_nl_query};
use crate::store::{conversations, llm_configs, skills};
use crate::util::pystr::{py_head, py_rstrip, py_strip};
use crate::util::pyval::{py_str, py_truthy};
use crate::validate::{make_err, parse_body};

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/v1/nl-query", post(nl_query))
        .route("/api/v1/nl-query-stream", post(nl_query_stream))
}

/// Validated `NLQueryRequest`.
struct NlRequest {
    connection_name: Option<String>,
    connection_schemas: Option<Vec<ConnSel>>,
    llm_config_id: i64,
    question: String,
    conversation_id: Option<i64>,
    language: String,
    skill_ids: Option<Vec<i64>>,
}

fn loc(parts: &[Value]) -> Vec<Value> {
    let mut v = vec![json!("body"), json!("connection_schemas")];
    v.extend_from_slice(parts);
    v
}

/// `Optional[list[ConnectionSchemaSelection]]`.
fn parse_connection_schemas(b: &mut crate::validate::Body) -> Option<Vec<ConnSel>> {
    let raw = b.raw("connection_schemas").cloned();
    let items = match raw {
        None | Some(Value::Null) => return None,
        Some(Value::Array(items)) => items,
        Some(other) => {
            b.push_raw(make_err("list_type", loc(&[]), "Input should be a valid list".into(), &other, None));
            return None;
        }
    };
    let mut out = Vec::new();
    let mut failed = false;
    for (i, item) in items.iter().enumerate() {
        let Value::Object(m) = item else {
            b.push_raw(make_err(
                "model_type",
                loc(&[json!(i)]),
                "Input should be a valid dictionary or instance of ConnectionSchemaSelection".into(),
                item,
                Some(json!({"class_name": "ConnectionSchemaSelection"})),
            ));
            failed = true;
            continue;
        };
        let name = match m.get("connection_name") {
            None => {
                b.push_raw(make_err("missing", loc(&[json!(i), json!("connection_name")]), "Field required".into(), item, None));
                None
            }
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => {
                b.push_raw(make_err(
                    "string_type",
                    loc(&[json!(i), json!("connection_name")]),
                    "Input should be a valid string".into(),
                    other,
                    None,
                ));
                None
            }
        };
        let mut schemas = Vec::new();
        let mut schemas_ok = true;
        match m.get("schemas") {
            None => {}
            Some(Value::Array(list)) => {
                for (j, s) in list.iter().enumerate() {
                    match s {
                        Value::String(s) => schemas.push(s.clone()),
                        other => {
                            b.push_raw(make_err(
                                "string_type",
                                loc(&[json!(i), json!("schemas"), json!(j)]),
                                "Input should be a valid string".into(),
                                other,
                                None,
                            ));
                            schemas_ok = false;
                        }
                    }
                }
            }
            Some(other) => {
                b.push_raw(make_err(
                    "list_type",
                    loc(&[json!(i), json!("schemas")]),
                    "Input should be a valid list".into(),
                    other,
                    None,
                ));
                schemas_ok = false;
            }
        }
        match name {
            Some(connection_name) if schemas_ok => out.push(ConnSel { connection_name, schemas }),
            _ => failed = true,
        }
    }
    if failed { None } else { Some(out) }
}

fn parse_request(bytes: &[u8]) -> ApiResult<NlRequest> {
    let mut b = parse_body(bytes)?;
    let connection_name = b.opt_str("connection_name");
    let connection_schemas = parse_connection_schemas(&mut b);
    let llm_config_id = b.req_int("llm_config_id");
    let question = b.req_str("question", Some(1), Some(2000));
    let conversation_id = b.opt_int("conversation_id", None, None);
    let language = b.str_or("language", "en");
    let skill_ids = b.opt_int_list("skill_ids");
    b.finish()?;
    Ok(NlRequest { connection_name, connection_schemas, llm_config_id, question, conversation_id, language, skill_ids })
}

/// Effective connection selections (`_resolve_connections`).
fn resolve_connections(req: &NlRequest) -> ApiResult<Vec<ConnSel>> {
    if let Some(cs) = &req.connection_schemas {
        if !cs.is_empty() {
            return Ok(cs.clone());
        }
    }
    if let Some(name) = &req.connection_name {
        if !name.is_empty() {
            return Ok(vec![ConnSel { connection_name: name.clone(), schemas: Vec::new() }]);
        }
    }
    Err(ApiError::msg(400, "请至少选择一个数据库连接"))
}

async fn load_llm_row(id: i64) -> ApiResult<crate::store::Row> {
    match llm_configs::get_by_id(id).await? {
        Some(row) => Ok(llm_configs::decrypt_api_key(row)),
        None => Err(ApiError::msg(404, format!("LLM 配置 ID={id} 不存在"))),
    }
}

async fn nl_query(State(state): State<SharedState>, body: Bytes) -> ApiResult<Response> {
    let req = parse_request(&body)?;
    let llm_row = load_llm_row(req.llm_config_id).await?;
    let connections = resolve_connections(&req)?;
    match execute_nl_query(&state, &connections[0].connection_name, &llm_row, &req.question).await {
        Ok(result) => ok(result),
        Err(NlError::Value(e)) => Err(ApiError::msg(400, e)),
        Err(NlError::Runtime(e)) => Err(ApiError::msg(502, e)),
        Err(NlError::Internal(e)) => Err(ApiError::internal(e)),
    }
}

// ─── SSE agent stream ──────────────────────────────────────────────

fn sse(v: &Value) -> Bytes {
    Bytes::from(format!("data: {}\n\n", dumps(v, SPACED_UTF8)))
}

/// Everything needed to persist one exchange.
struct Exchange {
    conversation_id: i64,
    question: String,
    skill_ids_json: String,
    /// Prior history plus this question: saved when the run ends without its own
    /// conversation snapshot, so the next question keeps the context (§4.7).
    partial_raw: String,
}

async fn persist_exchange(
    ex: &Exchange,
    blocks: Vec<Value>,
    final_llm_time: Option<f64>,
    final_messages: Option<Value>,
    partial: bool,
    note: Option<&str>,
) -> anyhow::Result<()> {
    let raw_msgs_json = match final_messages {
        Some(v) if !partial && py_truthy(&v) => dumps(&v, SPACED_UTF8),
        _ => ex.partial_raw.clone(),
    };
    let mut blocks = blocks;
    if let Some(note) = note {
        blocks.push(json!({"type": "error", "content": note}));
    }
    let blocks_json = dumps(&Value::Array(blocks), SPACED_UTF8);
    let cid = ex.conversation_id;

    if let Some(conv) = conversations::get_by_id(cid).await? {
        if !conv.get("title").map(py_truthy).unwrap_or(false) {
            conversations::update_title(cid, &py_head(&ex.question, 30)).await?;
        }
    }
    conversations::add_message(cid, "user", &ex.question, "[]".into(), None, raw_msgs_json.clone(), ex.skill_ids_json.clone())
        .await?;
    conversations::add_message(
        cid,
        "assistant",
        "",
        blocks_json,
        if partial { None } else { final_llm_time },
        raw_msgs_json,
        ex.skill_ids_json.clone(),
    )
    .await?;
    conversations::update_skill_ids(cid, ex.skill_ids_json.clone()).await?;
    Ok(())
}

/// Saves the partial exchange in the background when the client disconnects
/// mid-stream (the stream future is dropped while armed).
struct DisconnectGuard {
    state: SharedState,
    exchange: Arc<Exchange>,
    blocks: Arc<Mutex<Vec<Value>>>,
    armed: bool,
}

impl Drop for DisconnectGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let cid = self.exchange.conversation_id;
        tracing::warn!("stage=agent_stream client disconnected (conversation {cid})");
        let ex = self.exchange.clone();
        let blocks = self.blocks.lock().unwrap().clone();
        let n = blocks.len();
        let fut = async move {
            let note = "⚠️ 连接中断，以上为部分结果；可继续提问接着分析。";
            match persist_exchange(&ex, blocks, None, None, true, Some(note)).await {
                Ok(()) => tracing::info!("stage=partial_persist saved {n} block(s) after abnormal stream end"),
                Err(e) => tracing::error!("stage=partial_persist failed: {e}"),
            }
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            self.state.spawn_background(fut);
        }
    }
}

async fn nl_query_stream(State(state): State<SharedState>, body: Bytes) -> ApiResult<Response> {
    let req = parse_request(&body)?;
    let correlation_id: String = uuid::Uuid::new_v4().simple().to_string().chars().take(12).collect();
    tracing::info!(
        "[cid={correlation_id}] nl_query_stream entry: llm_config_id={}, question_len={}, conversation_id={:?}",
        req.llm_config_id,
        req.question.chars().count(),
        req.conversation_id
    );

    let llm_row = load_llm_row(req.llm_config_id).await?;
    let connections = resolve_connections(&req)?;

    let mut history_messages: Vec<Value> = Vec::new();
    let mut conv = None;
    if let Some(id) = req.conversation_id.filter(|id| *id != 0) {
        let Some(c) = conversations::get_by_id(id).await? else {
            return Err(ApiError::msg(404, format!("会话 ID={id} 不存在")));
        };
        conv = Some(c);
        if let Value::Array(a) = conversations::get_latest_raw_messages(id).await? {
            history_messages = a;
        }
    }

    let mut effective_skill_ids: Vec<i64> = Vec::new();
    if let Some(ids) = &req.skill_ids {
        for sid in ids {
            if !effective_skill_ids.contains(sid) {
                effective_skill_ids.push(*sid);
            }
        }
    } else if let Some(c) = &conv {
        if let Some(Value::Array(a)) = c.get("bound_skill_ids") {
            effective_skill_ids = a.iter().filter_map(Value::as_i64).collect();
        }
    }

    let mut skill_prompts: Option<Vec<String>> = None;
    if !effective_skill_ids.is_empty() {
        let rows = skills::get_by_ids(effective_skill_ids.clone()).await?;
        let mut parts = Vec::new();
        for s in &rows {
            let sp = py_strip(&crate::store::s(s, "system_prompt")).to_string();
            let ut = py_strip(&crate::store::s(s, "user_prompt_template")).to_string();
            if !sp.is_empty() {
                parts.push(sp);
            }
            if !ut.is_empty() {
                parts.push(ut);
            }
        }
        if parts.is_empty() {
            tracing::warn!(
                "[cid={correlation_id}]   No prompt content found in selected skills (both system_prompt and user_prompt_template are empty)!"
            );
        } else {
            skill_prompts = Some(parts);
        }
    }

    let skill_ids_json = dumps(&json!(effective_skill_ids), SPACED_ASCII);
    let conversation_id = match req.conversation_id {
        Some(id) => id,
        None => {
            let conns: Vec<Value> = connections
                .iter()
                .map(|c| json!({"connection_name": c.connection_name, "schemas": c.schemas}))
                .collect();
            let row = conversations::create(
                &connections[0].connection_name,
                req.llm_config_id,
                "",
                dumps(&Value::Array(conns), SPACED_UTF8),
                skill_ids_json.clone(),
            )
            .await?;
            crate::store::i(&row, "id")
        }
    };

    let mut partial_history = history_messages.clone();
    partial_history.push(json!({"role": "user", "content": req.question}));
    let partial_raw = dumps(&Value::Array(partial_history), SPACED_UTF8);
    let exchange = Arc::new(Exchange { conversation_id, question: req.question.clone(), skill_ids_json, partial_raw });
    let history_messages = if history_messages.is_empty() { None } else { Some(history_messages) };
    let (question, language) = (req.question.clone(), req.language.clone());

    let stream = async_stream::stream! {
        let cid = correlation_id;
        let settings = match ai_query_settings::load().await {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("[cid={cid}] loading AI query settings failed: {e}");
                yield Err(std::io::Error::other(e.to_string()));
                return;
            }
        };
        let agent_req = AgentRequest {
            connections,
            llm_config: llm_row,
            question,
            history_messages,
            language,
            skill_prompts,
            correlation_id: Some(cid.clone()),
            settings,
        };
        let blocks: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let mut guard = DisconnectGuard { state: state.clone(), exchange: exchange.clone(), blocks: blocks.clone(), armed: true };
        let mut final_llm_time: Option<f64> = None;
        let mut final_messages: Option<Value> = None;
        let mut done_frame: Option<Bytes> = None;

        yield Ok(sse(&json!({"type": "conversation", "conversation_id": conversation_id})));

        let mut agent = Box::pin(run_agent_stream(state.clone(), agent_req));
        let mut failure: Option<String> = None;
        while let Some(item) = agent.next().await {
            let mut event = match item {
                Ok(v) => v,
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            };
            let etype = event.get("type").map(py_str).unwrap_or_default();
            if etype == "done" {
                final_llm_time = event.get("llm_time_ms").and_then(Value::as_f64);
                final_messages = event.get("conversation_messages").cloned();
                let done_msg = match event.get("message") {
                    Some(v) if py_truthy(v) => py_strip(&py_str(v)).to_string(),
                    _ => String::new(),
                };
                {
                    let mut collected = blocks.lock().unwrap();
                    if !done_msg.is_empty() {
                        let last_is_think = collected.last().map(|b| b.get("type") == Some(&json!("think"))).unwrap_or(false);
                        if last_is_think {
                            let last = collected.last().unwrap();
                            let last_content = match last.get("content") {
                                Some(v) if py_truthy(v) => py_str(v),
                                _ => String::new(),
                            };
                            let last_content = py_rstrip(&last_content).to_string();
                            if last_content.ends_with(done_msg.as_str()) {
                                let trimmed = py_rstrip(&last_content[..last_content.len() - done_msg.len()]).to_string();
                                if trimmed.is_empty() {
                                    collected.pop();
                                } else if let Some(Value::Object(m)) = collected.last_mut() {
                                    m.insert("content".into(), json!(trimmed));
                                }
                            }
                        }
                        collected.push(json!({"type": "summary", "content": done_msg}));
                    }
                }
                if let Value::Object(m) = &mut event {
                    m.insert("conversation_id".into(), json!(conversation_id));
                }
                done_frame = Some(sse(&event));
                break;
            }
            if matches!(etype.as_str(), "think" | "sql" | "result" | "error") {
                let mut collected = blocks.lock().unwrap();
                let merge = etype == "think"
                    && collected.last().map(|b| b.get("type") == Some(&json!("think"))).unwrap_or(false);
                if merge {
                    let add = event.get("content").map(py_str).unwrap_or_default();
                    if let Some(Value::Object(m)) = collected.last_mut() {
                        let prev = m.get("content").map(py_str).unwrap_or_default();
                        m.insert("content".into(), json!(format!("{prev}{add}")));
                    }
                } else {
                    collected.push(event.clone());
                }
            }
            yield Ok(sse(&event));
        }
        drop(agent);
        guard.armed = false;

        if let Some(e) = failure {
            tracing::error!("[cid={cid}] stage=agent_stream unexpected failure: {e}");
            let snapshot = blocks.lock().unwrap().clone();
            if let Err(pe) = persist_exchange(&exchange, snapshot, None, None, true, Some("查询过程中发生内部错误，以上为部分结果")).await {
                tracing::error!("[cid={cid}] stage=persist partial (internal error) failed: {pe}");
            }
            yield Ok(sse(&json!({"type": "error", "message": "查询过程中发生内部错误，请稍后重试", "correlation_id": cid})));
            yield Ok(sse(&json!({"type": "done", "message": ""})));
            return;
        }

        let snapshot = blocks.lock().unwrap().clone();
        if let Err(e) = persist_exchange(&exchange, snapshot, final_llm_time, final_messages, false, None).await {
            tracing::error!("[cid={cid}] stage=persist failed: {e}");
            yield Ok(sse(&json!({"type": "error", "message": "查询结果保存失败，请检查服务日志", "correlation_id": cid})));
            return;
        }
        if let Some(frame) = done_frame {
            yield Ok(frame);
        }
    };

    let mut resp = Response::new(HttpBody::from_stream(stream));
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream; charset=utf-8"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    Ok(resp)
}
