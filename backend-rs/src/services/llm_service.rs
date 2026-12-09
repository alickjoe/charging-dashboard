//! Single-turn natural-language query (port of `app/services/llm_service.py`).

use std::sync::LazyLock;
use std::time::Instant;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::app::AppState;
use crate::json::{float, round2};
use crate::pg::Pools;
use crate::services::db_explorer::{list_columns, list_schemas, list_tables};
use crate::services::llm_client::{ChatError, error_detail_q, http_client, send_chat};
use crate::services::sql_validator::validate_sql;
use crate::util::pystr::py_strip;
use crate::util::pyval::{py_str, py_truthy};

pub const SYSTEM_PROMPT_TEMPLATE: &str = r#"You are a PostgreSQL query generator. Given the database schema below, generate a valid, optimized PostgreSQL SELECT query that answers the user's question.

## Database Schema

{schema_text}

## Rules (MUST follow)

1. ONLY generate SELECT statements. NEVER INSERT/UPDATE/DELETE/DROP/ALTER/TRUNCATE/CREATE.
2. Always use double-quoted identifiers for table and column names (e.g., "charging_sessions"."energy_kwh").
3. Use appropriate JOIN syntax when referencing relationships between tables.
4. For time-based grouping, use date_trunc('day', "column") or date_trunc('hour', "column").
5. Return ONLY the SQL query. No markdown fences (```), no explanations, no comments before or after the SQL.
6. Always end with a single semicolon.
7. If the question cannot be answered with the given schema, return: -- CANNOT_ANSWER: <reason>
8. Limit results to at most 500 rows unless the user specifies otherwise.
9. Always fully qualify column names with table aliases when using JOINs.

Now generate a SQL query for the following question:"#;

/// Python exception classes the router distinguishes.
#[derive(Debug)]
pub enum NlError {
    /// `ValueError` → 400.
    Value(String),
    /// `RuntimeError` → 502.
    Runtime(String),
    /// Anything else → 500.
    Internal(String),
}

static FENCE_OPEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^```(?:sql)?\s*\n?").unwrap());
static FENCE_CLOSE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)\n```\s*$").unwrap());
static SELECT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)(SELECT|WITH)\s.+").unwrap());

/// Extract SQL from LLM response, removing markdown fences if present.
pub fn extract_sql(text: &str) -> String {
    let text = FENCE_OPEN.replace_all(py_strip(text), "").into_owned();
    let text = FENCE_CLOSE.replace_all(py_strip(&text), "").into_owned();
    let mut text = py_strip(&text).to_string();
    if text.starts_with("-- CANNOT_ANSWER") {
        return text;
    }
    if let Some(m) = SELECT_RE.find(&text) {
        text = py_strip(m.as_str()).to_string();
        if text.ends_with(';') {
            text = py_strip(&text[..text.len() - 1]).to_string();
        }
    }
    text
}

fn s(v: Option<&Value>) -> String {
    v.map(py_str).unwrap_or_else(|| "None".into())
}

/// Format one column line as `    "{col}" {type} {NULL|NOT NULL}{ PRIMARY KEY}`.
pub fn column_line(c: &Map<String, Value>) -> String {
    let nullable = if c.get("is_nullable") == Some(&json!("YES")) { "NULL" } else { "NOT NULL" };
    let pk = if c.get("is_primary_key").map(py_truthy).unwrap_or(false) { " PRIMARY KEY" } else { "" };
    format!("    \"{}\" {} {}{}", s(c.get("column_name")), s(c.get("data_type")), nullable, pk)
}

async fn get_schema_text(pools: &Pools, connection_name: &str) -> String {
    let schemas = match list_schemas(pools, connection_name).await {
        Ok(s) => s,
        Err(_) => vec!["public".to_string()],
    };
    let mut lines = Vec::new();
    for schema in schemas.iter().take(5) {
        let Ok(tables) = list_tables(pools, connection_name, schema).await else { continue };
        for table in tables.iter().take(20) {
            let table_name = s(table.get("table_name"));
            let Ok(cols) = list_columns(pools, connection_name, &table_name, schema).await else { continue };
            let col_lines: Vec<String> = cols.iter().take(50).map(column_line).collect();
            let row_est = match table.get("row_count_estimate") {
                Some(v) => py_str(v),
                None => "?".into(),
            };
            lines.push(format!("Table \"{schema}\".\"{table_name}\" (~{row_est} rows):\n{}", col_lines.join("\n")));
        }
    }
    if lines.is_empty() {
        return "No tables found in any schema.".into();
    }
    lines.join("\n\n")
}

fn py_get(cfg: &Map<String, Value>, k: &str, default: Value) -> Value {
    cfg.get(k).cloned().unwrap_or(default)
}

/// A config's `temperature` as Python would serialise it (float repr).
pub fn py_number(v: Value) -> Value {
    match &v {
        Value::Number(n) if n.to_string().contains(['.', 'e', 'E']) => n.as_f64().map(float).unwrap_or(v),
        _ => v,
    }
}

/// Execute a natural language query against a database; returns the
/// `NLQueryResponse` JSON object.
pub async fn execute_nl_query(
    state: &AppState,
    connection_name: &str,
    llm_config: &Map<String, Value>,
    question: &str,
) -> Result<Value, NlError> {
    let pool = state.pools.get_or_connect(connection_name).await.map_err(NlError::Value)?;

    let schema_text = get_schema_text(&state.pools, connection_name).await;
    if schema_text.is_empty() || schema_text.starts_with("No tables") {
        return Err(NlError::Value("目标数据库中没有找到任何表".into()));
    }
    let system_prompt = SYSTEM_PROMPT_TEMPLATE.replace("{schema_text}", &schema_text);

    let llm_start = Instant::now();
    let client = http_client(llm_config, 90);
    let body = json!({
        "model": llm_config.get("model").cloned().unwrap_or(Value::Null),
        "messages": [
            {"role": "system", "content": system_prompt},
            {"role": "user", "content": question},
        ],
        "temperature": py_number(py_get(llm_config, "temperature", float(0.1))),
        "max_tokens": py_get(llm_config, "max_tokens", json!(4096)),
    });
    let resp = match send_chat(&state.genaihub, &client, llm_config, &body).await {
        Ok(r) => r,
        Err(ChatError::Auth(e)) => {
            return Err(NlError::Runtime(format!("GenAI Hub 认证失败 [{}]: {}", e.code, e.message)));
        }
        Err(ChatError::Other(e)) => return Err(NlError::Value(e)),
        Err(e) => return Err(NlError::Internal(e.to_string())),
    };
    let status = resp.status;
    let quota = resp.quota.clone();
    let bytes = resp.bytes().await.map_err(|e| NlError::Internal(e.to_string()))?;
    let llm_time = llm_start.elapsed().as_secs_f64() * 1000.0;

    if status != 200 {
        return Err(NlError::Runtime(format!("LLM API 调用失败 ({status}): {}", error_detail_q(llm_config, status, &bytes, quota.as_ref()))));
    }

    // json.JSONDecodeError is a ValueError; missing keys are KeyError/TypeError (500).
    let data: Value = serde_json::from_slice(&bytes).map_err(|e| NlError::Value(e.to_string()))?;
    let content = data
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .ok_or_else(|| NlError::Internal("unexpected LLM response".into()))?;
    let sql = extract_sql(content);

    if sql.starts_with("-- CANNOT_ANSWER") {
        let reason = py_strip(&sql.replace("-- CANNOT_ANSWER:", "")).to_string();
        return Ok(json!({
            "sql": sql,
            "columns": [],
            "rows": [],
            "execution_time_ms": float(0.0),
            "llm_call_time_ms": float(round2(llm_time)),
            "cannot_answer": reason,
        }));
    }

    let result = validate_sql(&sql).map_err(|e| NlError::Value(format!("LLM 生成的 SQL 不安全: {e}")))?;

    let sql_start = Instant::now();
    let qr = pool
        .fetch_readonly(&result)
        .await
        .map_err(|e| NlError::Runtime(format!("SQL 执行失败: {e}")))?;
    let exec_time = sql_start.elapsed().as_secs_f64() * 1000.0;

    let rows: Vec<Value> = qr
        .rows
        .iter()
        .map(|r| Value::Array(r.iter().map(|v| v.to_pydantic()).collect()))
        .collect();
    Ok(json!({
        "sql": result,
        "columns": qr.columns,
        "rows": rows,
        "execution_time_ms": float(round2(exec_time)),
        "llm_call_time_ms": float(round2(llm_time)),
        "cannot_answer": null,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_sql() {
        assert_eq!(extract_sql("```sql\nSELECT 1;\n```"), "SELECT 1");
        assert_eq!(extract_sql("Here you go:\nselect a from t ;"), "select a from t");
        assert_eq!(extract_sql("-- CANNOT_ANSWER: no table"), "-- CANNOT_ANSWER: no table");
        assert_eq!(extract_sql("WITH x AS (SELECT 1) SELECT * FROM x"), "WITH x AS (SELECT 1) SELECT * FROM x");
        assert_eq!(extract_sql("nothing"), "nothing");
    }

    #[test]
    fn column_lines() {
        let c = json!({"column_name": "id", "data_type": "integer", "is_nullable": "NO", "is_primary_key": true});
        assert_eq!(column_line(c.as_object().unwrap()), "    \"id\" integer NOT NULL PRIMARY KEY");
    }
}
