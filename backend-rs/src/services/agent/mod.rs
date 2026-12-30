//! Agent service with LLM tool-calling loop for database analysis
//! (port of `app/services/llm_agent_service.py`).
//!
//! `run_agent_stream` yields SSE event objects (`{"type": ..., ...}`); the
//! router formats them as `data: {json}\n\n`. An `Err(text)` item is an
//! unhandled exception escaping the generator (the router turns it into the
//! generic internal-error events).

pub mod copilot;
pub mod helpers;
pub mod prompts;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use futures::{Stream, StreamExt};
use serde_json::{Map, Value, json};

use crate::app::{AppState, SharedState};
use crate::json::{self as pj, dumps, float, round2};
use crate::pg::PgValue;
use crate::services::ai_query_settings::AiQuerySettings;
use crate::services::db_explorer::{list_columns, list_schemas, list_tables};
use crate::services::genaihub::rate_limiter::{QuotaCtx, WaitInfo, estimate_text_tokens};
use crate::services::llm_client::{ChatError, error_detail_q, http_client, is_genaihub, send_chat_ctx};
use crate::services::llm_service::{column_line, py_number};
use crate::services::sql_validator::validate_sql;
use crate::store;
use crate::util::pystr::{py_head, py_len, py_strip};
use crate::util::pyval::{py_repr, py_str, py_truthy};

pub use helpers::{
    RunMemo, augment_sql_error, clip, compress_old_tool_results, detect_bad_round, rows_summary, run_context_text,
    sql_fingerprint, strip_tool_markup, trim_history, with_run_context,
};

/// Appended to a fatal round error: the conversation is still saved (§4.7).
const CONTEXT_KEPT_NOTE: &str = "（上下文已保留，可继续提问接着分析）";

fn status_event(w: &WaitInfo) -> Value {
    event(
        "status",
        vec![
            ("kind", json!("rate_limit_wait")),
            ("reason", json!(w.reason)),
            ("wait_sec", json!(w.wait_sec)),
            ("attempt", json!(w.attempt)),
            ("max_attempts", json!(w.max_attempts)),
        ],
    )
}
use prompts::*;

/// One selected connection: `{"connection_name": str, "schemas": [..]}`
/// (empty `schemas` = all schemas of that connection).
#[derive(Debug, Clone)]
pub struct ConnSel {
    pub connection_name: String,
    pub schemas: Vec<String>,
}

pub struct AgentRequest {
    pub connections: Vec<ConnSel>,
    pub llm_config: Map<String, Value>,
    pub question: String,
    pub history_messages: Option<Vec<Value>>,
    pub language: String,
    pub skill_prompts: Option<Vec<String>>,
    pub correlation_id: Option<String>,
    pub settings: AiQuerySettings,
}

/// `{"type": t, **data}`.
pub fn event(t: &str, fields: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), json!(t));
    for (k, v) in fields {
        m.insert(k.into(), v);
    }
    Value::Object(m)
}

fn done_event(message: &str, total_llm_time: f64, conversation: &[Arc<Value>], limit: i64) -> Value {
    event(
        "done",
        vec![
            ("message", json!(message)),
            ("llm_time_ms", float(total_llm_time)),
            ("conversation_messages", conversation_json(conversation, limit)),
        ],
    )
}

fn conversation_json(messages: &[Arc<Value>], limit: i64) -> Value {
    Value::Array(trim_history(messages, limit).iter().map(|m| m.as_ref().clone()).collect())
}

fn error_event(message: impl Into<String>) -> Value {
    event("error", vec![("message", Value::String(message.into()))])
}

fn ms_since(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// Build a text description of the schemas for one or more connections.
pub async fn get_schema_text(state: &AppState, connections: &[ConnSel], language: &str, cid: &str) -> String {
    let anno_label = if language == "zh" { "业务说明" } else { "Business Description" };
    let mut sections = Vec::new();

    for conn_sel in connections {
        let conn_name = &conn_sel.connection_name;
        let label = match store::connections::get_by_name(conn_name).await {
            Ok(Some(row)) => row.get("label").map(py_str).unwrap_or_else(|| "None".into()),
            Ok(None) => conn_name.clone(),
            Err(_) => {
                tracing::warning_label(cid, conn_name);
                conn_name.clone()
            }
        };

        let mut schemas = match list_schemas(&state.pools, conn_name).await {
            Ok(s) => s,
            Err(_) => {
                tracing::warn!("[cid={}] list_schemas failed for {}, assuming 'public'", cid, conn_name);
                vec!["public".to_string()]
            }
        };
        if !conn_sel.schemas.is_empty() {
            schemas.retain(|s| conn_sel.schemas.contains(s));
        }

        let annotation_rows = match store::annotations::list_by_connection(conn_name).await {
            Ok(r) => r,
            Err(_) => {
                tracing::warn!("[cid={}] annotation lookup failed for {}", cid, conn_name);
                Vec::new()
            }
        };
        let mut table_annotations: HashMap<String, String> = HashMap::new();
        let mut column_annotations: HashMap<String, HashMap<String, String>> = HashMap::new();
        for a in &annotation_rows {
            let tn = a.get("table_name").map(py_str).unwrap_or_default();
            let anno = a.get("annotation").map(py_str).unwrap_or_default();
            match a.get("column_name") {
                None | Some(Value::Null) => {
                    table_annotations.insert(tn, anno);
                }
                Some(c) => {
                    column_annotations.entry(tn).or_default().insert(py_str(c), anno);
                }
            }
        }

        let mut lines = vec![format!("## Database: {conn_name}"), format!("- label: {label}")];
        for schema in schemas.iter().take(5) {
            let tables = match list_tables(&state.pools, conn_name, schema).await {
                Ok(t) => t,
                Err(_) => {
                    tracing::warn!("[cid={}] list_tables failed for {}/{}", cid, conn_name, schema);
                    continue;
                }
            };
            for table in tables.iter().take(20) {
                let table_name = table.get("table_name").map(py_str).unwrap_or_else(|| "None".into());
                let cols = match list_columns(&state.pools, conn_name, &table_name, schema).await {
                    Ok(c) => c,
                    Err(_) => {
                        tracing::warn!("[cid={}] list_columns failed for {}.{}", cid, schema, table_name);
                        continue;
                    }
                };
                let mut col_lines = Vec::new();
                for c in cols.iter().take(50) {
                    let mut col_line = column_line(c);
                    let col_name = c.get("column_name").map(py_str).unwrap_or_default();
                    if let Some(anno) = column_annotations.get(&table_name).and_then(|m| m.get(&col_name)) {
                        if !anno.is_empty() {
                            col_line.push_str(&format!("  -- {anno}"));
                        }
                    }
                    col_lines.push(col_line);
                }
                let row_est = match table.get("row_count_estimate") {
                    Some(v) => py_str(v),
                    None => "?".into(),
                };
                let mut header = format!("Table \"{schema}\".\"{table_name}\" (~{row_est} rows):");
                if let Some(anno) = table_annotations.get(&table_name) {
                    if !anno.is_empty() {
                        header.push_str(&format!(" -- {anno_label}: {anno}"));
                    }
                }
                lines.push(format!("{header}\n{}", col_lines.join("\n")));
            }
        }
        sections.push(lines.join("\n"));
    }

    if sections.is_empty() {
        return "No tables found in any schema.".into();
    }
    sections.join("\n\n")
}

mod tracing {
    pub use ::tracing::*;
    pub fn warning_label(cid: &str, conn_name: &str) {
        ::tracing::warn!("[cid={}] connection label lookup failed for {}, falling back to name", cid, conn_name);
    }
}

async fn execute_sql(state: &AppState, connection_name: &str, sql: &str) -> Result<(Vec<String>, Vec<Vec<PgValue>>), String> {
    let pool = state.pools.get_or_connect(connection_name).await?;
    let qr = pool.fetch_readonly(sql).await.map_err(|e| e.to_string())?;
    Ok((qr.columns, qr.rows))
}

fn py_int(v: Option<&Value>, default: i64) -> i64 {
    match v {
        Some(x) if py_truthy(x) => x.as_i64().or_else(|| x.as_f64().map(|f| f as i64)).unwrap_or(default),
        _ => default,
    }
}

/// One tool call being assembled from stream deltas.
struct ToolCallBuf {
    key: String,
    id: Value,
    name: String,
    arguments: String,
}

/// Agent loop with SSE streaming output.
pub fn run_agent_stream(state: SharedState, req: AgentRequest) -> impl Stream<Item = Result<Value, String>> + Send + 'static {
    async_stream::stream! {
        let AgentRequest {
            connections, llm_config, question, history_messages, language, skill_prompts, correlation_id, settings,
        } = req;
        let lang_name = if language == "zh" { "Chinese" } else { "English" };
        let cid = correlation_id.clone().filter(|c| !c.is_empty()).unwrap_or_else(|| "-".into());
        let started = Instant::now();

        let max_rounds = settings.max_rounds;
        let request_timeout_sec = settings.request_timeout_sec;
        let max_result_rows = settings.max_result_rows.max(0) as usize;
        let auto_continue_rounds = settings.auto_continue_rounds;
        let max_history_messages = settings.max_history_messages;
        let max_tool_calls = settings.max_tool_calls;
        let max_query_seconds = settings.max_query_seconds;
        let max_tokens = match settings.max_tokens {
            None => py_int(llm_config.get("max_tokens"), DEFAULT_MAX_TOKENS),
            Some(v) => v,
        };
        tracing::info!(
            "[cid={}] stage=limits max_rounds={} max_tokens={} timeout={}s max_result_rows={} auto_continue={} history={} max_tool_calls={} max_query_seconds={}",
            cid, max_rounds, max_tokens, request_timeout_sec, max_result_rows, auto_continue_rounds,
            max_history_messages, max_tool_calls, max_query_seconds
        );

        let mut available: Vec<ConnSel> = Vec::new();
        let mut unavailable_names: Vec<String> = Vec::new();
        let ready = futures::future::join_all(
            connections.iter().map(|c| state.pools.get_or_connect(&c.connection_name)),
        )
        .await;
        for (c, r) in connections.iter().zip(ready) {
            if r.is_ok() {
                available.push(c.clone());
            } else {
                unavailable_names.push(c.connection_name.clone());
            }
        }
        if available.is_empty() {
            tracing::warn!("[cid={}] stage=init no available database, duration_ms={:.1}", cid, ms_since(started));
            yield Ok(error_event(format!("所选数据库均不可用: {}", unavailable_names.join(", "))));
            yield Ok(event("done", vec![("message", json!(""))]));
            return;
        }
        if !unavailable_names.is_empty() {
            tracing::warn!("[cid={}] unavailable databases skipped: {:?}", cid, unavailable_names);
        }
        let available_names: Vec<String> = available.iter().map(|c| c.connection_name.clone()).collect();
        tracing::info!(
            "[cid={}] agent_stream start: connections={:?}, question_len={}, history_msgs={}, skills={}",
            cid, available_names, py_len(&question),
            history_messages.as_ref().map(|h| h.len()).unwrap_or(0),
            skill_prompts.as_ref().map(|s| s.len()).unwrap_or(0)
        );

        let schema_start = Instant::now();
        let mut schema_text = get_schema_text(&state, &available, &language, &cid).await;
        tracing::info!("[cid={}] stage=schema duration_ms={:.1} chars={}", cid, ms_since(schema_start), py_len(&schema_text));
        if schema_text.is_empty() || schema_text.starts_with("No tables") {
            tracing::warn!("[cid={}] stage=init no tables found, duration_ms={:.1}", cid, ms_since(started));
            yield Ok(error_event("所选数据库中没有找到任何表"));
            yield Ok(event("done", vec![("message", json!(""))]));
            return;
        }
        if !unavailable_names.is_empty() {
            let items: Vec<String> = unavailable_names.iter().map(|n| format!("- {n}")).collect();
            schema_text.push_str(&format!(
                "\n\n## Unavailable Databases\n{}\n(These databases are NOT queryable. Never use them.)",
                items.join("\n")
            ));
        }

        let max_rounds_s = max_rounds.to_string();
        let mut system_prompt = format_template(
            AGENT_SYSTEM_PROMPT,
            &[("schema_text", &schema_text), ("language", lang_name), ("max_rounds", &max_rounds_s)],
        );
        if let Some(sp) = skill_prompts.as_ref().filter(|s| !s.is_empty()) {
            tracing::info!("[cid={}] appending {} skill prompt segment(s) to system prompt", cid, sp.len());
            system_prompt.push_str(&skill_section(sp, lang_name));
        }

        let model = llm_config.get("model").cloned().unwrap_or(Value::Null);

        let mut messages: Vec<Arc<Value>> = vec![Arc::new(json!({"role": "system", "content": system_prompt}))];
        if let Some(history) = history_messages.as_ref() {
            for msg in history {
                let role = msg.get("role");
                if role == Some(&json!("system")) {
                    continue;
                }
                if role == Some(&json!("assistant")) && !msg.get("tool_calls").map(py_truthy).unwrap_or(false) {
                    if let Some(Value::String(content)) = msg.get("content") {
                        if detect_bad_round(content, &question).is_some() {
                            tracing::warn!("[cid={}] stage=history_drop_bad_assistant chars={}", cid, py_len(content));
                            continue;
                        }
                    }
                }
                messages.push(Arc::new(msg.clone()));
            }
        }
        let question_message = Arc::new(json!({"role": "user", "content": language_user_message(lang_name, &question)}));
        messages.push(question_message.clone());

        let before_trim = messages.len();
        messages = trim_history(&messages, max_history_messages);
        if messages.len() != before_trim {
            tracing::info!("[cid={}] stage=history_trim kept={}/{}", cid, messages.len(), before_trim);
        }

        if crate::services::copilot::is_copilot(&llm_config) {
            let run = copilot::CopilotRun {
                state: state.clone(),
                system_prompt,
                messages: messages.iter().filter(|m| m.get("role") != Some(&json!("system"))).cloned().collect(),
                question_text: py_str(&question_message["content"]),
                llm_config,
                lang_name,
                available_names,
                cid: cid.clone(),
                started,
                max_rounds,
                max_tool_calls,
                max_query_seconds,
                max_result_rows,
                max_history_messages,
            };
            let mut inner = Box::pin(copilot::run(run));
            while let Some(item) = inner.next().await {
                yield item;
            }
            return;
        }

        let mut answer_parts: Vec<String> = Vec::new();
        let mut continuations_used: i64 = 0;
        let mut markup_retries = 0;
        let mut total_llm_time = 0.0f64;
        let mut memo = RunMemo::default();
        let mut wrap_up_requested = false;
        let mut wrap_up_retries = 0;

        let client = http_client(&llm_config, request_timeout_sec.max(0) as u64);
        let temperature = py_number(llm_config.get("temperature").cloned().unwrap_or_else(|| float(0.1)));
        let genaihub = is_genaihub(&llm_config);
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel::<WaitInfo>();
        let mut quota_ctx = QuotaCtx::new(Some(progress_tx));

        for round in 0..max_rounds {
            let elapsed_sec = started.elapsed().as_secs_f64();

            if !wrap_up_requested {
                let budget_hit = if memo.executed >= max_tool_calls {
                    Some("sql")
                } else if elapsed_sec >= max_query_seconds as f64 {
                    Some("time")
                } else {
                    None
                };
                if let Some(hit) = budget_hit {
                    wrap_up_requested = true;
                    messages.push(Arc::new(json!({
                        "role": "user",
                        "content": wrap_up_prompt(hit, memo.executed, max_tool_calls, elapsed_sec, max_query_seconds),
                    })));
                    tracing::warn!(
                        "[cid={}] stage=budget_wrap round={} reason={} executed={}/{} elapsed={:.1}s/{}s",
                        cid, round + 1, hit, memo.executed, max_tool_calls, elapsed_sec, max_query_seconds
                    );
                    yield Ok(error_event(budget_wrap_error(hit, memo.executed, max_tool_calls, elapsed_sec, max_query_seconds)));
                } else if !memo.converge_notice_sent {
                    let used = f64::max(
                        memo.executed as f64 / max_tool_calls as f64,
                        elapsed_sec / max_query_seconds as f64,
                    );
                    if used >= 0.85 {
                        memo.converge_notice_sent = true;
                        messages.push(Arc::new(json!({
                            "role": "user",
                            "content": converge_notice(memo.executed, max_tool_calls, elapsed_sec, max_query_seconds),
                        })));
                        tracing::info!(
                            "[cid={}] stage=budget_notice round={} executed={} elapsed={:.1}s",
                            cid, round + 1, memo.executed, elapsed_sec
                        );
                    }
                }
            }

            let run_context = run_context_text(
                &memo, round + 1, max_rounds, elapsed_sec, max_query_seconds, max_tool_calls, wrap_up_requested,
            );
            let mut request_messages =
                with_run_context(&messages, max_history_messages, &run_context, Some(&question_message));
            if genaihub {
                let (trimmed, saved) = compress_old_tool_results(&mut request_messages, 2, 2000);
                if trimmed > 0 {
                    tracing::info!("[cid={}] stage=token_trim tool_msgs={} saved_chars={}", cid, trimmed, saved);
                }
            }

            let llm_start = Instant::now();
            tracing::info!(
                "[cid={}] stage=llm_call round={}/{} history_msgs={} executed={} wrap_up={}",
                cid, round + 1, max_rounds, request_messages.len(), memo.executed,
                if wrap_up_requested { "True" } else { "False" }
            );

            let body = json!({
                "model": model,
                "messages": request_messages,
                "temperature": temperature,
                "max_tokens": max_tokens,
                "stream": true,
                "tools": [tool_definition()],
                "tool_choice": if wrap_up_requested { "none" } else { "auto" },
            });
            // Forward 429/pacing waits to the client while the request is pending.
            let sent = {
                let fut = send_chat_ctx(&state.genaihub, &client, &llm_config, &body, &mut quota_ctx);
                tokio::pin!(fut);
                loop {
                    let step = tokio::select! {
                        biased;
                        Some(w) = progress_rx.recv() => Err(w),
                        r = &mut fut => Ok(r),
                    };
                    match step {
                        Ok(r) => break r,
                        Err(w) => yield Ok(status_event(&w)),
                    }
                }
            };
            while let Ok(w) = progress_rx.try_recv() {
                yield Ok(status_event(&w));
            }
            let resp = match sent {
                Ok(r) => r,
                Err(ChatError::Auth(auth_err)) => {
                    tracing::error!("[cid={}] stage=genaihub_auth code={}", cid, auth_err.code);
                    yield Ok(error_event(format!(
                        "GenAI Hub 认证失败 [{}]: {}{CONTEXT_KEPT_NOTE}",
                        auth_err.code, auth_err.message
                    )));
                    yield Ok(done_event("", total_llm_time, &messages, max_history_messages));
                    return;
                }
                Err(e) => {
                    yield Err(e.to_string());
                    return;
                }
            };

            let reservation = resp.reservation.clone();
            if resp.status != 200 {
                let status = resp.status;
                let quota = resp.quota.clone();
                let body = match resp.bytes().await {
                    Ok(b) => b,
                    Err(e) => {
                        yield Err(e.to_string());
                        return;
                    }
                };
                tracing::error!("[cid={}] stage=llm_api status={} duration_ms={:.1}", cid, status, ms_since(llm_start));
                let mut message = format!("LLM API 错误 ({status})");
                if genaihub {
                    message.push_str(&format!(": {}", error_detail_q(&llm_config, status, &body, quota.as_ref())));
                }
                message.push_str(CONTEXT_KEPT_NOTE);
                yield Ok(error_event(message));
                yield Ok(done_event("", total_llm_time, &messages, max_history_messages));
                return;
            }
            let mut usage_tokens: Option<u64> = None;

            let mut accumulated_content = String::new();
            let mut accumulated_chars = 0usize;
            let mut tool_call_buf: Vec<ToolCallBuf> = Vec::new();
            let mut finish_reason: Option<Value> = None;
            let mut timed_out = false;
            let mut degenerate_reason: Option<&'static str> = None;
            let mut watchdog_next = 2000usize;

            {
                let mut lines = Box::pin(resp.lines());
                while let Some(item) = lines.next().await {
                    let line = match item {
                        Ok(l) => l,
                        Err(e) if e.is_timeout() => {
                            timed_out = true;
                            tracing::warn!(
                                "[cid={}] stage=llm_stream interrupted reason=read_timeout round={} timeout={}s duration_ms={:.1}",
                                cid, round + 1, request_timeout_sec, ms_since(llm_start)
                            );
                            yield Ok(error_event(read_timeout_error(request_timeout_sec)));
                            break;
                        }
                        Err(e) => {
                            yield Err(e.to_string());
                            return;
                        }
                    };
                    let Some(data_str) = line.strip_prefix("data: ") else { continue };
                    if data_str == "[DONE]" {
                        break;
                    }
                    let Ok(chunk) = serde_json::from_str::<Value>(data_str) else { continue };
                    if let Some(total) = chunk.pointer("/usage/total_tokens").and_then(Value::as_u64) {
                        usage_tokens = Some(total);
                    }
                    let choice = match chunk.get("choices") {
                        Some(Value::Array(c)) if !c.is_empty() => c[0].clone(),
                        _ => continue,
                    };
                    if let Some(fr) = choice.get("finish_reason").filter(|v| py_truthy(v)) {
                        finish_reason = Some(fr.clone());
                    }
                    let delta = match choice.get("delta") {
                        Some(d @ Value::Object(_)) => d.clone(),
                        _ => json!({}),
                    };

                    if let Some(Value::String(content)) = delta.get("content") {
                        if !content.is_empty() {
                            accumulated_content.push_str(content);
                            accumulated_chars += py_len(content);
                            yield Ok(event("think", vec![("content", json!(content))]));
                            if accumulated_chars >= watchdog_next {
                                watchdog_next = accumulated_chars + 2000;
                                let reason = detect_bad_round(&accumulated_content, &question);
                                if matches!(reason, Some("prompt_echo" | "repetition" | "markup_prefix")) {
                                    degenerate_reason = reason;
                                    tracing::warn!(
                                        "[cid={}] stage=degeneration round={} reason={} chars={}",
                                        cid, round + 1, reason.unwrap_or(""), accumulated_chars
                                    );
                                    break;
                                }
                            }
                        }
                    }

                    if let Some(Value::Array(tc_deltas)) = delta.get("tool_calls") {
                        for tc in tc_deltas {
                            let Value::Object(tc) = tc else { continue };
                            let key = dumps(tc.get("index").unwrap_or(&json!(0)), pj::RESPONSE);
                            let pos = match tool_call_buf.iter().position(|b| b.key == key) {
                                Some(p) => p,
                                None => {
                                    tool_call_buf.push(ToolCallBuf {
                                        key: key.clone(),
                                        id: tc.get("id").cloned().unwrap_or_else(|| json!("")),
                                        name: String::new(),
                                        arguments: String::new(),
                                    });
                                    tool_call_buf.len() - 1
                                }
                            };
                            if let Some(id) = tc.get("id").filter(|v| py_truthy(v)) {
                                tool_call_buf[pos].id = id.clone();
                            }
                            if let Some(Value::Object(func)) = tc.get("function") {
                                if let Some(Value::String(n)) = func.get("name") {
                                    tool_call_buf[pos].name.push_str(n);
                                }
                                if let Some(Value::String(a)) = func.get("arguments") {
                                    tool_call_buf[pos].arguments.push_str(a);
                                }
                            }
                        }
                    }
                }
            }

            let llm_time = round2(ms_since(llm_start));
            total_llm_time = round2(total_llm_time + llm_time);
            if let Some(r) = &reservation {
                let actual = usage_tokens.unwrap_or_else(|| {
                    let args: String = tool_call_buf.iter().map(|b| b.arguments.as_str()).collect();
                    r.prompt + estimate_text_tokens(&accumulated_content) + estimate_text_tokens(&args)
                });
                state.genaihub.limiter.settle(r, actual);
            }

            if timed_out {
                tracing::warn!(
                    "[cid={}] stage=timeout forced done round={} partial_chars={} total_ms={:.1}",
                    cid, round + 1, accumulated_chars, ms_since(started)
                );
                yield Ok(json!({
                    "type": "done",
                    "message": "",
                    "llm_time_ms": float(total_llm_time),
                    "conversation_messages": conversation_json(&messages, max_history_messages),
                }));
                return;
            }
            if let Some(r) = degenerate_reason {
                tracing::warn!(
                    "[cid={}] stage=degeneration_stop round={} reason={} chars={}",
                    cid, round + 1, r, accumulated_chars
                );
            }

            let content_value = if accumulated_content.is_empty() { Value::Null } else { json!(accumulated_content) };
            let tool_calls_final: Vec<Value> = tool_call_buf
                .iter()
                .filter(|b| !b.name.is_empty())
                .map(|b| json!({
                    "id": b.id,
                    "type": "function",
                    "function": {"name": b.name, "arguments": b.arguments},
                }))
                .collect();
            tracing::info!(
                "[cid={}] stage=llm_done round={} duration_ms={:.1} content_chars={} tool_calls={} finish_reason={}",
                cid, round + 1, llm_time, accumulated_chars, tool_calls_final.len(),
                finish_reason.as_ref().map(py_str).unwrap_or_else(|| "None".into())
            );
            let mut assistant_msg = Map::new();
            assistant_msg.insert("role".into(), json!("assistant"));
            assistant_msg.insert("content".into(), content_value);
            if !tool_calls_final.is_empty() {
                assistant_msg.insert("tool_calls".into(), Value::Array(tool_calls_final.clone()));
            }
            messages.push(Arc::new(Value::Object(assistant_msg)));
            let finish_is_length = finish_reason.as_ref() == Some(&json!("length"));

            if wrap_up_requested && !tool_calls_final.is_empty() {
                if !py_strip(&accumulated_content).is_empty() {
                    let mut joined = answer_parts.concat();
                    joined.push_str(&strip_tool_markup(&accumulated_content));
                    let answer_text = py_strip(&joined).to_string();
                    tracing::warn!(
                        "[cid={}] stage=budget_wrap_answer round={} chars={} ignored_tool_calls={}",
                        cid, round + 1, py_len(&answer_text), tool_calls_final.len()
                    );
                    yield Ok(done_event(&answer_text, total_llm_time, &messages, max_history_messages));
                    return;
                }
                messages.pop();
                if wrap_up_retries < 1 {
                    wrap_up_retries += 1;
                    messages.push(Arc::new(json!({"role": "user", "content": WRAP_UP_RETRY})));
                    tracing::warn!("[cid={}] stage=budget_wrap_retry round={}", cid, round + 1);
                    continue;
                }
                tracing::warn!("[cid={}] stage=budget_wrap_giveup round={}", cid, round + 1);
                yield Ok(error_event(WRAP_UP_GIVEUP_ERROR));
                yield Ok(done_event("", total_llm_time, &messages, max_history_messages));
                return;
            }

            if tool_calls_final.is_empty() {
                let cleaned_content = strip_tool_markup(&accumulated_content);
                if let Some(bad_round) = detect_bad_round(&accumulated_content, &question) {
                    if messages.last().map(|m| m.get("role") == Some(&json!("assistant"))).unwrap_or(false) {
                        messages.pop();
                    }
                    if markup_retries < 1 {
                        markup_retries += 1;
                        tracing::warn!(
                            "[cid={}] stage=bad_round round={} reason={} retry={} chars={} raw={}",
                            cid, round + 1, bad_round, markup_retries, accumulated_chars,
                            py_repr(&json!(py_head(&accumulated_content, 120)))
                        );
                        messages.push(Arc::new(json!({"role": "user", "content": BAD_ROUND_RETRY})));
                        continue;
                    }
                    tracing::warn!(
                        "[cid={}] stage=bad_round_giveup round={} reason={} chars={} raw={}",
                        cid, round + 1, bad_round, accumulated_chars,
                        py_repr(&json!(py_head(&accumulated_content, 120)))
                    );
                    yield Ok(error_event(BAD_ROUND_GIVEUP_ERROR));
                    yield Ok(done_event("", total_llm_time, &messages, max_history_messages));
                    return;
                }
                if !cleaned_content.is_empty() {
                    answer_parts.push(cleaned_content);
                }
                let answer_text = answer_parts.concat();

                if finish_is_length && continuations_used < auto_continue_rounds {
                    continuations_used += 1;
                    tracing::warn!(
                        "[cid={}] stage=truncated round={} action=continue auto_continue={}/{}",
                        cid, round + 1, continuations_used, auto_continue_rounds
                    );
                    messages.push(Arc::new(json!({"role": "user", "content": CONTINUE_PROMPT})));
                    continue;
                }
                if finish_is_length {
                    tracing::warn!(
                        "[cid={}] stage=truncated round={} action=give_up auto_continue={}/{}",
                        cid, round + 1, continuations_used, auto_continue_rounds
                    );
                    yield Ok(error_event(truncated_error(continuations_used)));
                    yield Ok(done_event("", total_llm_time, &messages, max_history_messages));
                    return;
                }
                if wrap_up_requested && py_strip(&answer_text).is_empty() {
                    tracing::warn!("[cid={}] stage=budget_wrap_empty round={}", cid, round + 1);
                    yield Ok(error_event(WRAP_UP_EMPTY_ERROR));
                    yield Ok(done_event("", total_llm_time, &messages, max_history_messages));
                    return;
                }
                tracing::info!(
                    "[cid={}] stage=done rounds={} llm_time_ms={:.1} total_ms={:.1}",
                    cid, round + 1, llm_time, ms_since(started)
                );
                yield Ok(done_event(&answer_text, total_llm_time, &messages, max_history_messages));
                return;
            }

            answer_parts.clear();
            if finish_is_length {
                tracing::warn!("[cid={}] stage=truncated_with_tool_calls round={}", cid, round + 1);
            }

            for tc in &tool_calls_final {
                let func_name = tc["function"]["name"].as_str().unwrap_or("");
                if func_name != "query_database" {
                    continue;
                }
                let tc_id = tc["id"].clone();
                let args_str = tc["function"]["arguments"].as_str().unwrap_or("").to_string();
                let args: Value = match serde_json::from_str(&args_str) {
                    Ok(a) => a,
                    Err(_) => {
                        tracing::warn!("[cid={}] stage=tool_args parse failed round={}", cid, round + 1);
                        yield Ok(error_event(format!("工具参数解析失败: {args_str}")));
                        continue;
                    }
                };
                let Value::Object(args) = args else {
                    yield Err(format!("'{}' object has no attribute 'get'", py_type_name(&args)));
                    return;
                };

                yield Ok(event("sql", vec![("content", args.get("sql").cloned().unwrap_or_else(|| json!("")))]));
                let tool_ctx = ToolCtx {
                    state: &state,
                    cid: &cid,
                    available_names: &available_names,
                    max_tool_calls,
                    max_result_rows,
                    lang_name,
                };
                let outcome = run_query_tool(&tool_ctx, &mut memo, &args, round).await;
                for e in outcome.events {
                    yield Ok(e);
                }
                messages.push(tool_message(&tc_id, outcome.result));
                if let Some(notice) = outcome.notice {
                    messages.push(Arc::new(json!({"role": "user", "content": notice})));
                }
            }
        }

        tracing::warn!("[cid={}] stage=max_rounds forced done rounds={} total_ms={:.1}", cid, max_rounds, ms_since(started));
        yield Ok(error_event(max_rounds_error(max_rounds)));
        yield Ok(done_event("", total_llm_time, &messages, max_history_messages));
    }
}

/// Per-query context shared by the OpenAI-style loop and the Copilot agent.
pub(crate) struct ToolCtx<'a> {
    pub state: &'a AppState,
    pub cid: &'a str,
    pub available_names: &'a [String],
    pub max_tool_calls: i64,
    pub max_result_rows: usize,
    pub lang_name: &'a str,
}

/// Result of one `query_database` call: SSE events to emit (after the `sql`
/// event), the text returned to the model, and an optional follow-up notice.
pub(crate) struct ToolOutcome {
    pub events: Vec<Value>,
    pub result: String,
    pub notice: Option<&'static str>,
}

/// Validate, de-duplicate, budget-check and run one read-only query.
pub(crate) async fn run_query_tool(
    ctx: &ToolCtx<'_>,
    memo: &mut RunMemo,
    args: &Map<String, Value>,
    round: i64,
) -> ToolOutcome {
    let (cid, max_tool_calls, max_result_rows) = (ctx.cid, ctx.max_tool_calls, ctx.max_result_rows);
    let mut events = Vec::new();
    let sql = match args.get("sql").cloned().unwrap_or_else(|| json!("")) {
        Value::String(s) => s,
        v if !py_truthy(&v) => String::new(),
        v => py_str(&v),
    };
    let db_name = match args.get("database") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => ctx.available_names[0].clone(),
    };
    if !ctx.available_names.contains(&db_name) {
        let result = unknown_database(&db_name, ctx.available_names);
        tracing::warn!("[cid={}] stage=tool_db unknown database '{}'", cid, db_name);
        events.push(error_event(result.clone()));
        return ToolOutcome { events, result, notice: None };
    }

    if memo.executed >= max_tool_calls {
        tracing::warn!("[cid={}] stage=budget_skip round={} executed={}/{}", cid, round + 1, memo.executed, max_tool_calls);
        events.push(error_event(budget_skip_error(max_tool_calls)));
        return ToolOutcome { events, result: BUDGET_SKIP_TOOL.to_string(), notice: None };
    }

    let fingerprint = format!("{db_name}\u{0}{}", sql_fingerprint(&sql));
    let fp_nonblank = !py_strip(&fingerprint).is_empty();
    let hit = if fp_nonblank { memo.lookup(&fingerprint) } else { None };
    if let Some(hit) = hit {
        memo.duplicate_skips += 1;
        let replay = if !hit.payload.is_empty() {
            format!("\nCached result (reuse it, do not re-run):\n{}", hit.payload)
        } else if !hit.digest.is_empty() {
            format!(" Digest: {}", hit.digest)
        } else {
            String::new()
        };
        let result = duplicate_tool_result(hit.step, &hit.outcome, &replay);
        tracing::info!(
            "[cid={}] stage=duplicate_skip round={} step={} skips={}",
            cid, round + 1, hit.step, memo.duplicate_skips
        );
        events.push(error_event(duplicate_error(hit.step, &hit.outcome)));
        let mut notice = None;
        if memo.duplicate_skips >= 3 && !memo.dup_notice_sent {
            memo.dup_notice_sent = true;
            notice = Some(DUPLICATE_NOTICE);
            tracing::warn!("[cid={}] stage=duplicate_notice round={}", cid, round + 1);
        }
        return ToolOutcome { events, result, notice };
    }

    let result = match validate_sql(&sql) {
        Err(err) => {
            let result = format!("SQL validation failed: {err}");
            tracing::warn!("[cid={}] stage=sql_validate rejected round={}", cid, round + 1);
            events.push(error_event(result.clone()));
            if fp_nonblank {
                memo.record(&fingerprint, &db_name, &sql, &format!("REJECTED: {}", clip(&err, 80)), "", "");
            }
            result
        }
        Ok(validated) => {
            let sql_start = Instant::now();
            memo.executed += 1;
            match execute_sql(ctx.state, &db_name, &validated).await {
                Ok((columns, rows)) => {
                    let total = rows.len();
                    let preview = &rows[..total.min(max_result_rows)];
                    let truncated = total > preview.len();
                    let preview_json: Vec<Value> = preview
                        .iter()
                        .map(|r| Value::Array(r.iter().map(PgValue::to_py_json).collect()))
                        .collect();
                    let mut payload = Map::new();
                    payload.insert("columns".into(), json!(columns));
                    payload.insert("rows".into(), Value::Array(preview_json.clone()));
                    payload.insert("total_rows".into(), json!(total));
                    if truncated {
                        payload.insert("note".into(), json!(truncated_note(preview.len(), total)));
                    }
                    let result_preview = dumps(&Value::Object(payload), pj::SPACED_UTF8);
                    events.push(event(
                        "result",
                        vec![
                            ("columns", json!(columns)),
                            ("rows", Value::Array(preview_json)),
                            ("total_rows", json!(total)),
                        ],
                    ));
                    let result = tool_reminder(ctx.lang_name, &result_preview);
                    tracing::info!(
                        "[cid={}] stage=sql_exec db={} rows={} duration_ms={:.1} executed={}/{}",
                        cid, db_name, total, ms_since(sql_start), memo.executed, max_tool_calls
                    );
                    if fp_nonblank {
                        let str_rows: Vec<Vec<String>> = preview
                            .iter()
                            .take(2)
                            .map(|r| r.iter().take(6).map(PgValue::py_str).collect())
                            .collect();
                        let digest = rows_summary(&columns, &str_rows, total);
                        let keep = if py_len(&result_preview) <= 20000 { result_preview.as_str() } else { "" };
                        memo.record(&fingerprint, &db_name, &sql, &format!("{total} rows"), &digest, keep);
                    }
                    result
                }
                Err(e) => {
                    let result = augment_sql_error(&format!("Query execution failed: {e}"));
                    tracing::warn!(
                        "[cid={}] stage=sql_exec db={} failed duration_ms={:.1}: {}",
                        cid, db_name, ms_since(sql_start), e
                    );
                    events.push(error_event(result.clone()));
                    if fp_nonblank {
                        memo.record(&fingerprint, &db_name, &sql, &format!("FAILED: {}", clip(&e, 80)), "", "");
                    }
                    result
                }
            }
        }
    };
    ToolOutcome { events, result, notice: None }
}

fn tool_message(id: &Value, content: String) -> Arc<Value> {
    Arc::new(json!({"role": "tool", "tool_call_id": id, "content": content}))
}

fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() { "int" } else { "float" }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}
