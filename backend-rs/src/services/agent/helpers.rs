//! Per-run memory, de-duplication, degeneration detection and history
//! trimming of the agent loop (port of the helpers in `llm_agent_service.py`).

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::Value;

use crate::util::pystr::{py_head, py_isspace, py_len, py_splitlines, py_strip};

static SQL_NOISE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)--[^\n]*|/\*.*?\*/").unwrap());
static WS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

const MARKUP_PATTERN: &str =
    r"</?tool[ _]?(?:invoke|calls?|call|sep|begin|end)[^>]*>|</?functions?>|<function[=\s][^>]*>?|<\|[^|]{0,40}\|>";
static TOOL_MARKUP_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("(?i){MARKUP_PATTERN}")).unwrap());
static TOOL_MARKUP_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("(?i)^(?:{MARKUP_PATTERN})")).unwrap());

pub const LEDGER_MAX_LINES: usize = 60;
pub const LEDGER_MAX_CHARS: usize = 6000;

const PROMPT_ECHO_MARKERS: [&str; 4] =
    ["## CRITICAL LANGUAGE REQUIREMENT", "# 用户问题", "You are a database analyst", "## Database:"];

/// Python `str.split()` (no separator).
pub fn py_split_ws(s: &str) -> Vec<&str> {
    s.split(py_isspace).filter(|p| !p.is_empty()).collect()
}

fn rstrip_semicolons(s: &str) -> &str {
    s.trim_end_matches(';')
}

/// Normalise a statement so cosmetically different copies compare equal.
pub fn sql_fingerprint(sql: &str) -> String {
    let text = SQL_NOISE_RE.replace_all(sql, " ");
    let text = WS_RE.replace_all(&text, " ");
    py_strip(rstrip_semicolons(py_strip(&text))).to_lowercase()
}

/// Collapse whitespace and truncate for logs / ledger lines.
pub fn clip(text: &str, limit: usize) -> String {
    let text = py_split_ws(text).join(" ");
    if py_len(&text) <= limit { text } else { format!("{}…", py_head(&text, limit - 1)) }
}

/// Very compact result preview kept in the run ledger (`str()` of each value).
pub fn rows_summary(columns: &[String], rows: &[Vec<String>], total_rows: usize) -> String {
    if rows.is_empty() {
        return "0 rows".into();
    }
    let head: Vec<String> = rows
        .iter()
        .take(2)
        .map(|row| row.iter().take(6).cloned().collect::<Vec<_>>().join(", "))
        .collect();
    let cols: Vec<&str> = columns.iter().take(8).map(String::as_str).collect();
    clip(&format!("{total_rows} rows; columns={}; head: {}", cols.join(","), head.join(" | ")), 200)
}

/// Append one actionable hint to the PostgreSQL errors that caused churn.
pub fn augment_sql_error(message: &str) -> String {
    let text = message;
    let lowered = text.to_lowercase();
    if text.contains("不允许执行多条 sql 语句") || lowered.contains("multiple statements") {
        return format!(
            "{text}\nHint: submit exactly ONE SELECT statement per query_database call; split multi-statement SQL into separate calls."
        );
    }
    if lowered.contains("jsonb_") && lowered.contains("does not exist") {
        return format!(
            "{text}\nHint: this column is `json`, not `jsonb` — cast it with (col)::jsonb or use plain json functions/operators (->, ->>, json_array_length)."
        );
    }
    if lowered.contains("operator does not exist: json") {
        return format!("{text}\nHint: this value is `json`; cast it to jsonb ((col)::jsonb) before using jsonb operators.");
    }
    if lowered.contains("does not exist") && lowered.contains("column") {
        return format!(
            "{text}\nHint: never guess column names — read information_schema.columns for that table first, then retry with an exact name."
        );
    }
    if lowered.contains("does not exist") && lowered.contains("relation") {
        return format!("{text}\nHint: the table name is wrong — confirm schema.table with information_schema.tables first.");
    }
    text.to_string()
}

#[derive(Debug, Clone)]
pub struct MemoEntry {
    pub step: i64,
    pub outcome: String,
    pub digest: String,
    pub payload: String,
}

/// Working memory of one AI query run (one agent turn).
#[derive(Debug, Default)]
pub struct RunMemo {
    pub cache: HashMap<String, MemoEntry>,
    pub ledger: Vec<String>,
    pub executed: i64,
    pub duplicate_skips: i64,
    pub converge_notice_sent: bool,
    pub dup_notice_sent: bool,
}

impl RunMemo {
    pub fn lookup(&self, fingerprint: &str) -> Option<MemoEntry> {
        self.cache.get(fingerprint).cloned()
    }

    pub fn record(&mut self, fingerprint: &str, database: &str, sql: &str, outcome: &str, digest: &str, payload: &str) {
        let step = self.ledger.len() as i64 + 1;
        self.cache.insert(
            fingerprint.to_string(),
            MemoEntry { step, outcome: outcome.into(), digest: digest.into(), payload: payload.into() },
        );
        let mut line = format!("- [{step}] {database} | {} | {outcome}", clip(sql, 170));
        if !digest.is_empty() {
            line.push_str(&format!(" | {digest}"));
        }
        self.ledger.push(line);
        if self.ledger.len() > LEDGER_MAX_LINES {
            let n = self.ledger.len() - LEDGER_MAX_LINES;
            self.ledger.drain(..n);
        }
        while self.ledger.len() > 10 && self.ledger.iter().map(|x| py_len(x)).sum::<usize>() > LEDGER_MAX_CHARS {
            self.ledger.remove(0);
        }
    }
}

/// Dynamic system-prompt suffix: budget progress + executed-statement ledger.
pub fn run_context_text(
    memo: &RunMemo,
    rounds_used: i64,
    max_rounds: i64,
    elapsed_sec: f64,
    max_query_seconds: i64,
    max_tool_calls: i64,
    force_wrap: bool,
) -> String {
    let mut parts = vec![
        "\n\n---\n\n## Run progress (refreshed every round by the runtime)".to_string(),
        format!("- Rounds used: {rounds_used} / {max_rounds}"),
        format!("- SQL statements executed: {} / {max_tool_calls}", memo.executed),
        format!("- Elapsed: {}s / {max_query_seconds}s", elapsed_sec as i64),
        "- A budget running out forces a final round with tools disabled, so answer with what you have and state clearly what is still missing."
            .to_string(),
    ];
    if force_wrap {
        parts.push(
            "- BUDGET EXHAUSTED: tools are disabled for this round. Write the conclusion now from the results already collected."
                .to_string(),
        );
    }
    if !memo.ledger.is_empty() {
        parts.push(format!(
            "\n### Statements already executed in this run (never run them again; reuse the results)\n{}",
            memo.ledger.join("\n")
        ));
    }
    parts.join("\n")
}

/// Anything with an OpenAI-style `role`.
pub trait HasRole {
    fn role(&self) -> Option<&str>;
}

impl HasRole for Value {
    fn role(&self) -> Option<&str> {
        self.get("role").and_then(Value::as_str)
    }
}

impl HasRole for Arc<Value> {
    fn role(&self) -> Option<&str> {
        self.as_ref().role()
    }
}

/// Bound the conversation window sent to the LLM (`_trim_history`).
pub fn trim_history<T: HasRole + Clone>(messages: &[T], limit: i64) -> Vec<T> {
    if limit <= 0 || messages.len() as i64 <= limit + 2 {
        return messages.to_vec();
    }
    let limit = limit as usize;
    let mut n_sys = 0;
    while n_sys < messages.len() && messages[n_sys].role() == Some("system") {
        n_sys += 1;
    }
    let system_msgs = &messages[..n_sys];
    let rest = &messages[n_sys..];
    if rest.is_empty() {
        return messages.to_vec();
    }
    let Some(last_user) = rest.iter().rposition(|m| m.role() == Some("user")) else {
        let mut out = system_msgs.to_vec();
        out.extend_from_slice(&rest[rest.len().saturating_sub(limit)..]);
        return out;
    };

    let tail = &rest[last_user + 1..];
    let budget = std::cmp::max(1, limit as i64 - 1) as usize;
    let mut start = tail.len().saturating_sub(budget);
    while start < tail.len() && tail[start].role() != Some("assistant") {
        start += 1;
    }
    if start >= tail.len() {
        start = tail.len().saturating_sub(budget);
    }
    let mut kept_tail = &tail[start..];
    while !kept_tail.is_empty() && kept_tail[0].role() == Some("tool") {
        kept_tail = &kept_tail[1..];
    }

    let mut kept: Vec<T> = vec![rest[last_user].clone()];
    kept.extend_from_slice(kept_tail);
    let room = budget as i64 + 1 - kept.len() as i64;
    if room > 0 {
        let prefix = &rest[..last_user];
        let mut pstart = prefix.len().saturating_sub(room as usize);
        while pstart < prefix.len() && prefix[pstart].role() == Some("tool") {
            pstart += 1;
        }
        let mut k = prefix[pstart..].to_vec();
        k.extend(kept);
        kept = k;
    }
    let mut out = system_msgs.to_vec();
    out.extend(kept);
    out
}

/// Trimmed request messages with the run context appended to the system prompt;
/// the question is re-inserted (by identity) when it fell out of the window.
pub fn with_run_context(
    messages: &[Arc<Value>],
    limit: i64,
    context_text: &str,
    question_message: Option<&Arc<Value>>,
) -> Vec<Value> {
    let trimmed = trim_history(messages, limit);
    let mut out: Vec<Value> = trimmed.iter().map(|m| m.as_ref().clone()).collect();
    if !out.is_empty() && out[0].role() == Some("system") && !context_text.is_empty() {
        if let Value::Object(m) = &mut out[0] {
            let content = m.get("content").and_then(Value::as_str).unwrap_or("").to_string();
            m.insert("content".into(), Value::String(content + context_text));
        }
    }
    if let Some(q) = question_message {
        if !trimmed.iter().any(|m| Arc::ptr_eq(m, q)) {
            out.insert(1.min(out.len()), q.as_ref().clone());
        }
    }
    out
}

/// Truncate older `role=tool` results to `max_chars` (the newest `keep_recent`
/// stay intact). Returns `(messages truncated, chars removed)`.
pub fn compress_old_tool_results(messages: &mut [Value], keep_recent: usize, max_chars: usize) -> (usize, usize) {
    let tool_idx: Vec<usize> =
        messages.iter().enumerate().filter(|(_, m)| m.role() == Some("tool")).map(|(i, _)| i).collect();
    let older = tool_idx.len().saturating_sub(keep_recent);
    let (mut count, mut saved) = (0, 0);
    for &i in &tool_idx[..older] {
        let Some(Value::String(content)) = messages[i].get("content") else { continue };
        let len = py_len(content);
        if len <= max_chars {
            continue;
        }
        let cut = len - max_chars;
        let text = format!(
            "{}…[truncated {cut} chars; the SQL is listed in the run ledger, re-run it if the detail is needed]",
            py_head(content, max_chars)
        );
        messages[i]["content"] = Value::String(text);
        count += 1;
        saved += cut;
    }
    (count, saved)
}

/// Drop leaked tool-call control markup from model text.
pub fn strip_tool_markup(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    py_strip(&TOOL_MARKUP_RE.replace_all(text, " ")).to_string()
}

/// Classify a no-tool-call round whose text is not a usable answer.
pub fn detect_bad_round(content: &str, question: &str) -> Option<&'static str> {
    if content.is_empty() || py_strip(content).is_empty() {
        return None;
    }
    let text = py_strip(content);

    if strip_tool_markup(text).is_empty() {
        return Some("markup_only");
    }
    if TOOL_MARKUP_PREFIX_RE.is_match(text) {
        return Some("markup_prefix");
    }

    let flat = py_split_ws(text).join(" ");
    let probe = py_head(&py_split_ws(question).join(" "), 40);
    if py_len(&probe) >= 20 && flat.contains(&probe) {
        return Some("prompt_echo");
    }
    if PROMPT_ECHO_MARKERS.iter().any(|m| text.contains(m)) {
        return Some("prompt_echo");
    }

    let lines: Vec<String> = py_splitlines(text)
        .iter()
        .map(|l| py_strip(l).to_string())
        .filter(|l| py_len(l) >= 2)
        .collect();
    if lines.len() >= 40 {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for l in &lines {
            *counts.entry(l.as_str()).or_default() += 1;
        }
        let max = counts.values().copied().max().unwrap_or(0);
        if max as f64 / lines.len() as f64 >= 0.3 {
            return Some("repetition");
        }
    }

    if py_len(text) >= 500 {
        for size in [12, 20, 30] {
            let unit = py_head(text, size);
            if !py_strip(&unit).is_empty() && text.matches(unit.as_str()).count() >= 20 {
                return Some("repetition");
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compress_tool_results() {
        let long = "字".repeat(2500);
        let mut m = vec![
            json!({"role": "system", "content": long}),
            json!({"role": "tool", "content": long}),
            json!({"role": "tool", "content": "short"}),
            json!({"role": "tool", "content": long}),
            json!({"role": "tool", "content": long}),
        ];
        assert_eq!(compress_old_tool_results(&mut m, 2, 2000), (1, 500));
        let first = m[1]["content"].as_str().unwrap();
        assert!(first.starts_with(&"字".repeat(2000)));
        assert!(first.ends_with("…[truncated 500 chars; the SQL is listed in the run ledger, re-run it if the detail is needed]"));
        assert_eq!(m[0]["content"].as_str().unwrap(), long);
        assert_eq!(m[2]["content"], "short");
        assert_eq!(m[3]["content"].as_str().unwrap(), long);
        assert_eq!(m[4]["content"].as_str().unwrap(), long);
    }

    fn msgs(roles: &[&str]) -> Vec<Value> {
        roles.iter().enumerate().map(|(i, r)| json!({"role": r, "content": i.to_string()})).collect()
    }

    fn ids(v: &[Value]) -> Vec<String> {
        v.iter().map(|m| m["content"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn trim_keeps_question_and_cuts_before_assistant() {
        let m = msgs(&["system", "user", "assistant", "user", "assistant", "tool", "assistant", "tool", "assistant", "tool"]);
        assert_eq!(trim_history(&m, 0).len(), 10);
        assert_eq!(trim_history(&m, 8).len(), 10);
        // limit 4: budget 3, tail after last user (idx 3) = [4..9], cut before assistant 8
        let out = trim_history(&m, 4);
        assert_eq!(ids(&out), vec!["0", "2", "3", "8", "9"]);
        let out = trim_history(&m, 2);
        assert_eq!(ids(&out), vec!["0", "2", "3"]);
        // room left → older history filled, skipping leading tool messages
        let m = msgs(&["system", "user", "assistant", "tool", "user", "assistant", "tool", "tool", "tool", "tool", "tool", "tool"]);
        let out = trim_history(&m, 9);
        assert_eq!(ids(&out), vec!["0", "4", "5", "6", "7", "8", "9", "10", "11"]);
        let out = trim_history(&m, 7);
        assert_eq!(ids(&out), vec!["0", "1", "2", "3", "4"]);
        // no user message
        let m = msgs(&["system", "assistant", "tool", "assistant", "tool", "assistant", "tool"]);
        assert_eq!(ids(&trim_history(&m, 2)), vec!["0", "5", "6"]);
    }

    #[test]
    fn with_run_context_reinserts_question() {
        let sys = Arc::new(json!({"role": "system", "content": "S"}));
        let q = Arc::new(json!({"role": "user", "content": "Q"}));
        let mut m = vec![sys, q.clone()];
        for i in 0..6 {
            m.push(Arc::new(json!({"role": "assistant", "content": format!("a{i}")})));
        }
        m.push(Arc::new(json!({"role": "user", "content": "[收尾]"})));
        m.push(Arc::new(json!({"role": "assistant", "content": "z"})));
        let out = with_run_context(&m, 2, "+ctx", Some(&q));
        assert_eq!(out[0]["content"], "S+ctx");
        assert_eq!(out[1]["content"], "Q");
        assert_eq!(out.len(), 4);
        // Equal-but-distinct objects do not count as the question.
        let other = Arc::new(json!({"role": "user", "content": "Q"}));
        let out = with_run_context(&m, 0, "", Some(&other));
        assert_eq!(out.len(), m.len() + 1);
    }

    #[test]
    fn fingerprint_and_clip() {
        assert_eq!(sql_fingerprint("SELECT  1 -- c\n /* x\n */ FROM t;; "), "select 1 from t");
        assert_eq!(clip("a  b\n c", 10), "a b c");
        assert_eq!(clip("abcdefghijk", 5), "abcd…");
        assert_eq!(rows_summary(&["a".into()], &[], 0), "0 rows");
        assert_eq!(
            rows_summary(&["a".into(), "b".into()], &[vec!["1".into(), "x".into()], vec!["2".into(), "None".into()]], 2),
            "2 rows; columns=a,b; head: 1, x | 2, None"
        );
    }

    #[test]
    fn memo_ledger_bounds() {
        let mut memo = RunMemo::default();
        for i in 0..70 {
            memo.record(&format!("f{i}"), "db", &format!("select {i}"), "1 rows", "", "");
        }
        assert_eq!(memo.ledger.len(), 60);
        assert_eq!(memo.lookup("f69").unwrap().step, 61);
        let mut memo = RunMemo::default();
        for i in 0..20 {
            memo.record(&format!("f{i}"), "db", &"x".repeat(300), "ok", &"d".repeat(300), "");
        }
        assert!(memo.ledger.len() == 10 || memo.ledger.iter().map(|l| py_len(l)).sum::<usize>() <= LEDGER_MAX_CHARS);
        assert!(memo.ledger.len() >= 10);
    }

    #[test]
    fn augment_hints() {
        assert!(augment_sql_error("column \"x\" does not exist").contains("never guess column names"));
        assert!(augment_sql_error("relation \"t\" does not exist").contains("the table name is wrong"));
        assert!(augment_sql_error("function jsonb_array_length(json) does not exist").contains("not `jsonb`"));
        assert!(augment_sql_error("operator does not exist: json ->> unknown").contains("cast it to jsonb"));
        assert!(augment_sql_error("cannot insert multiple statements").contains("exactly ONE SELECT"));
        assert_eq!(augment_sql_error("boom"), "boom");
    }

    #[test]
    fn bad_round_detection() {
        assert_eq!(detect_bad_round("", "q"), None);
        assert_eq!(detect_bad_round("<|tool_calls_begin|> <|tool_sep|>", "q"), Some("markup_only"));
        assert_eq!(detect_bad_round("<tool_call>{\"sql\":1} text", "q"), Some("markup_prefix"));
        assert_eq!(detect_bad_round("Normal answer: 42 sessions.", "q"), None);
        let q = "How many charging sessions happened last week in Berlin?";
        assert_eq!(detect_bad_round(&format!("So: {q}"), q), Some("prompt_echo"));
        assert_eq!(detect_bad_round("x ## Database: y", "q"), Some("prompt_echo"));
        let rep = "same line\n".repeat(40);
        assert_eq!(detect_bad_round(&rep, "q"), Some("repetition"));
        let rep = "好。执行。".repeat(120);
        assert_eq!(detect_bad_round(&rep, "q"), Some("repetition"));
        assert_eq!(strip_tool_markup("  <function=x>hi</function> "), "hi");
    }
}
