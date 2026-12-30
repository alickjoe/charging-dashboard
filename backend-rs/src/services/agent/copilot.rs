//! AI query agent on GitHub Copilot: the Copilot SDK sidecar runs the model
//! loop and calls back for `query_database`, which reuses [`run_query_tool`]
//! so validation, budgets, de-duplication and SSE events match the
//! OpenAI-style loop. Only plain user/assistant text is kept in history.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::Stream;
use serde_json::{Map, Value, json};

use super::prompts::*;
use super::{
    CONTEXT_KEPT_NOTE, RunMemo, ToolCtx, done_event, error_event, event, ms_since, run_query_tool, strip_tool_markup,
};
use crate::app::SharedState;
use crate::services::copilot::auth::access_token;
use crate::services::copilot::sidecar::{Sidecar, error_of};
use crate::util::pystr::py_strip;
use crate::util::pyval::py_str;

/// Grace period after `max_query_seconds` before the sidecar is aborted.
const HARD_STOP_GRACE: Duration = Duration::from_secs(90);

pub struct CopilotRun {
    pub state: SharedState,
    pub llm_config: Map<String, Value>,
    pub system_prompt: String,
    /// History plus the current question (system message excluded).
    pub messages: Vec<Arc<Value>>,
    pub question_text: String,
    pub lang_name: &'static str,
    pub available_names: Vec<String>,
    pub cid: String,
    pub started: Instant,
    pub max_rounds: i64,
    pub max_tool_calls: i64,
    pub max_query_seconds: i64,
    pub max_result_rows: usize,
    pub max_history_messages: i64,
}

/// Earlier turns rendered as text; Copilot sessions start fresh each query.
fn render_prompt(history: &[Arc<Value>], question_text: &str) -> String {
    let mut lines = Vec::new();
    for m in history {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        let content = m.get("content").and_then(Value::as_str).map(py_strip).unwrap_or("");
        if content.is_empty() || !(role == "user" || role == "assistant") {
            continue;
        }
        let who = if role == "user" { "User" } else { "Assistant" };
        lines.push(format!("{who}:\n{content}"));
    }
    if lines.is_empty() {
        return question_text.to_string();
    }
    format!(
        "Previous conversation (context only):\n\n{}\n\n---\nCurrent question:\n{question_text}",
        lines.join("\n\n")
    )
}

fn tool_spec() -> Value {
    tool_definition().get("function").cloned().unwrap_or(Value::Null)
}

pub fn run(r: CopilotRun) -> impl Stream<Item = Result<Value, String>> + Send + 'static {
    async_stream::stream! {
        let cid = r.cid.clone();
        let history = &r.messages[..r.messages.len().saturating_sub(1)];
        let prompt = render_prompt(history, &r.question_text);
        let budget_note = format!(
            "\n\n## Budget\nYou may run at most {} SQL statements and should finish within {} seconds. \
When a tool result says the budget is exhausted, stop calling tools and answer from the results you have.",
            r.max_tool_calls, r.max_query_seconds
        );
        let model = r.llm_config.get("model").map(py_str).unwrap_or_default();
        let mut conversation = r.messages.clone();
        // The token must outlive the whole query (SDK calls reuse it every turn).
        let min_valid = r.max_query_seconds.max(0) as u64 + HARD_STOP_GRACE.as_secs() + 600;
        let token = match access_token(&r.llm_config, min_valid).await {
            Ok(t) => t,
            Err(e) => {
                yield Ok(error_event(format!("{}{CONTEXT_KEPT_NOTE}", e.user_message())));
                yield Ok(done_event("", 0.0, &conversation, r.max_history_messages));
                return;
            }
        };

        let mut request = Map::new();
        request.insert("cmd".into(), json!("agent"));
        request.insert("token".into(), json!(token));
        request.insert("model".into(), json!(model));
        request.insert("system".into(), json!(format!("{}{budget_note}", r.system_prompt)));
        request.insert("prompt".into(), json!(prompt));
        request.insert("tool".into(), tool_spec());
        request.insert("max_turns".into(), json!(r.max_rounds.max(1)));
        request.insert("timeout_s".into(), json!(r.max_query_seconds as u64 + HARD_STOP_GRACE.as_secs()));
        tracing::info!("[cid={}] stage=copilot_start model={} history_msgs={}", cid, model, history.len());

        let llm_started = Instant::now();
        let mut sidecar = match Sidecar::start(request).await {
            Ok(s) => s,
            Err(e) => {
                yield Ok(error_event(format!("{}{CONTEXT_KEPT_NOTE}", e.user_message())));
                yield Ok(done_event("", 0.0, &conversation, r.max_history_messages));
                return;
            }
        };

        let tool_ctx = ToolCtx {
            state: &r.state,
            cid: &cid,
            available_names: &r.available_names,
            max_tool_calls: r.max_tool_calls,
            max_result_rows: r.max_result_rows,
            lang_name: r.lang_name,
        };
        let mut memo = RunMemo::default();
        let mut tool_ms = 0.0f64;
        let mut turn: i64 = 0;
        let mut wrap_up = false;
        let mut streamed = String::new();
        let hard_stop = r.started + Duration::from_secs(r.max_query_seconds.max(0) as u64) + HARD_STOP_GRACE;

        let outcome: Result<String, String> = loop {
            let ev = tokio::select! {
                ev = sidecar.next_event() => ev,
                _ = tokio::time::sleep_until(hard_stop.into()) => {
                    sidecar.abort().await;
                    let elapsed = r.started.elapsed().as_secs_f64();
                    break Err(budget_wrap_error("time", memo.executed, r.max_tool_calls, elapsed, r.max_query_seconds));
                }
            };
            let Some(ev) = ev else {
                break Err("GitHub Copilot 组件意外退出".to_string());
            };
            match ev.get("event").and_then(Value::as_str) {
                Some("delta") => {
                    if let Some(text) = ev.get("content").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                        streamed.push_str(text);
                        yield Ok(event("think", vec![("content", json!(text))]));
                    }
                }
                Some("tool_call") => {
                    turn += 1;
                    let call_id = ev.get("call_id").cloned().unwrap_or(Value::Null);
                    let args = match ev.get("arguments") {
                        Some(Value::Object(a)) => a.clone(),
                        _ => Map::new(),
                    };
                    yield Ok(event("sql", vec![("content", args.get("sql").cloned().unwrap_or_else(|| json!("")))]));
                    let elapsed = r.started.elapsed().as_secs_f64();
                    let hit = if memo.executed >= r.max_tool_calls {
                        Some("sql")
                    } else if elapsed >= r.max_query_seconds as f64 {
                        Some("time")
                    } else {
                        None
                    };
                    let mut result = if let Some(hit) = hit {
                        if !wrap_up {
                            wrap_up = true;
                            tracing::warn!(
                                "[cid={}] stage=budget_wrap turn={} reason={} executed={}/{} elapsed={:.1}s",
                                cid, turn, hit, memo.executed, r.max_tool_calls, elapsed
                            );
                            yield Ok(error_event(budget_wrap_error(hit, memo.executed, r.max_tool_calls, elapsed, r.max_query_seconds)));
                        }
                        format!("{BUDGET_SKIP_TOOL}\n{}", wrap_up_prompt(hit, memo.executed, r.max_tool_calls, elapsed, r.max_query_seconds))
                    } else {
                        let sql_start = Instant::now();
                        let outcome = run_query_tool(&tool_ctx, &mut memo, &args, turn - 1).await;
                        tool_ms += ms_since(sql_start);
                        for e in outcome.events {
                            yield Ok(e);
                        }
                        match outcome.notice {
                            Some(n) => format!("{}\n\n{n}", outcome.result),
                            None => outcome.result,
                        }
                    };
                    if !wrap_up && !memo.converge_notice_sent {
                        let used = f64::max(
                            memo.executed as f64 / r.max_tool_calls.max(1) as f64,
                            elapsed / r.max_query_seconds.max(1) as f64,
                        );
                        if used >= 0.85 {
                            memo.converge_notice_sent = true;
                            result.push_str("\n\n");
                            result.push_str(&converge_notice(memo.executed, r.max_tool_calls, elapsed, r.max_query_seconds));
                        }
                    }
                    if let Err(e) = sidecar.send(&json!({"cmd": "tool_result", "call_id": call_id, "result": result})).await {
                        break Err(e.user_message());
                    }
                }
                Some("done") => {
                    let content = ev.get("content").and_then(Value::as_str).unwrap_or("");
                    let answer = if py_strip(content).is_empty() { streamed.as_str() } else { content };
                    break Ok(py_strip(&strip_tool_markup(answer)).to_string());
                }
                Some("error") => break Err(error_of(&ev).user_message()),
                _ => {}
            }
        };
        sidecar.finish().await;

        // Model time only (like the OpenAI-style loop): excludes schema loading and SQL execution.
        let llm_time = crate::json::round2((ms_since(llm_started) - tool_ms).max(0.0));
        match outcome {
            Ok(answer) if !answer.is_empty() => {
                conversation.push(Arc::new(json!({"role": "assistant", "content": answer})));
                tracing::info!(
                    "[cid={}] stage=done copilot turns={} executed={} total_ms={:.1}",
                    cid, turn, memo.executed, ms_since(r.started)
                );
                yield Ok(done_event(&answer, llm_time, &conversation, r.max_history_messages));
            }
            Ok(_) => {
                tracing::warn!("[cid={}] stage=copilot_empty turns={}", cid, turn);
                let message = if wrap_up { WRAP_UP_EMPTY_ERROR } else { "模型没有返回结论，请重试或换一个模型。" };
                yield Ok(error_event(message));
                yield Ok(done_event("", llm_time, &conversation, r.max_history_messages));
            }
            Err(message) => {
                tracing::warn!("[cid={}] stage=copilot_error {}", cid, message);
                yield Ok(error_event(format!("{message}{CONTEXT_KEPT_NOTE}")));
                yield Ok(done_event("", llm_time, &conversation, r.max_history_messages));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_keeps_only_text_turns() {
        let history = vec![
            Arc::new(json!({"role": "user", "content": "q1"})),
            Arc::new(json!({"role": "assistant", "content": null, "tool_calls": [{"id": "x"}]})),
            Arc::new(json!({"role": "tool", "tool_call_id": "x", "content": "{rows}"})),
            Arc::new(json!({"role": "assistant", "content": " a1 "})),
        ];
        let p = render_prompt(&history, "Q2");
        assert!(p.contains("User:\nq1") && p.contains("Assistant:\na1"));
        assert!(!p.contains("{rows}"));
        assert!(p.ends_with("Current question:\nQ2"));
        assert_eq!(render_prompt(&[], "only"), "only");
    }

    #[test]
    fn tool_spec_is_the_function_schema() {
        let spec = tool_spec();
        assert_eq!(spec["name"], "query_database");
        assert_eq!(spec["parameters"]["required"], json!(["sql"]));
    }
}
