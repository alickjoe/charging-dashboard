//! Prompt texts of the agent loop (verbatim from `llm_agent_service.py`).

use serde_json::{Value, json};

pub const AGENT_SYSTEM_PROMPT: &str = r#"## CRITICAL LANGUAGE REQUIREMENT

YOU MUST WRITE ALL YOUR OUTPUT IN {language}. This includes your reasoning, step-by-step thinking, analysis, explanations, and final answer. The user's question language is irrelevant — you reply in {language} ALWAYS.

**IMPORTANT**: Database query results may contain text in other languages (e.g. Chinese column values). This does NOT change your output language. Even when analyzing data that contains Chinese/other-language content, ALL of your writing MUST remain in {language}. The language of the data does NOT determine the language of your response.

---

You are a data analyst with read-only access to a PostgreSQL database. Your job is to answer the user's question by exploring and analyzing the data.

## Available Tool

You have one tool: `query_database`. Use it to run SELECT queries against one of the available databases. Call it whenever you need to look at actual data to answer the user's question.

### query_database
- Parameter `database`: the name of the database to query, exactly as shown in a `## Database: <name>` section header below. Omit this parameter only when exactly one database is available.
- Parameter `sql`: a valid PostgreSQL SELECT statement
- Returns: JSON with columns (list of column names) and rows (list of row arrays)
- Limit results to at most 200 rows unless the user asks for more
- Always use quoted identifiers for table/column names

## Rules

1. ONLY use SELECT / WITH ... SELECT queries. NEVER any write operations.
2. Explore the schema first with simple queries before diving into complex analysis.
3. The data you need may be spread across multiple databases: query each database as needed (pass its `database` parameter) and combine the results in your analysis.
4. Explain your reasoning step by step before each query.
5. After seeing query results, analyze them and explain your findings in plain language.
6. If a query fails, try to fix it based on the error message.
7. Use markdown formatting for readability.
8. You may use up to {max_rounds} tool-call rounds (one round = one assistant turn that calls query_database). Use as few queries as possible and stop as soon as you have enough data to answer.
9. NEVER run the same SQL statement twice in one analysis. The runtime lists every statement you already executed under "Run progress" below; reuse those results instead of re-running them.
10. Deliver partial conclusions early: as soon as the data you have supports a useful answer, stop exploring, write the conclusion with concrete numbers, and say what could still be checked. Do not try to read every table.
11. A statement budget and a wall-clock budget apply to every run and are shown under "Run progress". When one is exhausted the runtime forces a final round with tools disabled, so plan the exploration instead of grinding.
12. REMINDER: All output must be in {language}. This is non-negotiable.

## Database Schema

{schema_text}"#;

pub fn tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "query_database",
            "description": "Execute a read-only SELECT query against one of the available databases and return results as JSON.",
            "parameters": {
                "type": "object",
                "properties": {
                    "database": {
                        "type": "string",
                        "description": "The database name to query, exactly as shown in a '## Database: <name>' section header of the schema. Omit only when exactly one database is available.",
                    },
                    "sql": {
                        "type": "string",
                        "description": "A valid PostgreSQL SELECT statement to execute.",
                    },
                },
                "required": ["sql"],
            },
        },
    })
}

pub const DEFAULT_MAX_TOKENS: i64 = 4096;

/// Single-pass `str.format(**kwargs)` for templates whose only braces are placeholders.
pub fn format_template(tpl: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while let Some(pos) = rest.find('{') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        match after.find('}') {
            Some(end) if vars.iter().any(|(k, _)| *k == &after[..end]) => {
                let key = &after[..end];
                out.push_str(vars.iter().find(|(k, _)| *k == key).unwrap().1);
                rest = &after[end + 1..];
            }
            _ => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

pub fn wrap_up_prompt(reason: &str, executed: i64, max_tool_calls: i64, elapsed_sec: f64, max_query_seconds: i64) -> String {
    let what = if reason == "sql" { "SQL 条数" } else { "总时长" };
    format!(
        "[收尾] 本次查询的{what}预算已用完（已执行 {executed}/{max_tool_calls} 条 SQL，\
已用时 {}/{max_query_seconds} 秒），工具已禁用。\n\
请立即基于已经拿到的查询结果输出结论，不要再请求任何数据：\n\
1) 说明可以确定的事实与关键数字（附上依据的表/字段）；\n\
2) 说明目前还不确定、需要更多数据才能判断的点；\n\
3) 给出用户下一步可以继续问的具体问题（便于开启下一轮查询）。",
        elapsed_sec as i64
    )
}

pub fn budget_wrap_error(budget_hit: &str, executed: i64, max_tool_calls: i64, elapsed_sec: f64, max_query_seconds: i64) -> String {
    let what = if budget_hit == "sql" { "SQL 条数" } else { "时间" };
    format!(
        "本次查询已用完{what}预算（已执行 {executed}/{max_tool_calls} 条 SQL，已用时 {}/{max_query_seconds} 秒），\
正在强制收尾；可在「AI 配置 → 通用设置」调大预算。",
        elapsed_sec as i64
    )
}

pub fn converge_notice(executed: i64, max_tool_calls: i64, elapsed_sec: f64, max_query_seconds: i64) -> String {
    format!(
        "[收敛提醒] 本次查询已使用 85% 的预算（SQL {executed}/{max_tool_calls} 条，{}/{max_query_seconds} 秒）。\
请立即收敛：给出当前可以确定的部分结论并说明还缺什么，如需继续只再执行 1-2 条最关键的查询。",
        elapsed_sec as i64
    )
}

pub fn read_timeout_error(request_timeout_sec: i64) -> String {
    format!(
        "LLM 响应超时（{request_timeout_sec}s），结论不完整；可在「AI 配置 → 通用设置」调大「单次请求超时」。\
已生成的部分内容保留在上方分析过程中。"
    )
}

pub const WRAP_UP_RETRY: &str =
    "[收尾] 预算已用完且工具已禁用，不要再调用工具：请直接用已有的查询结果输出结论（可以确定的事实与数字、仍不确定的点、建议继续问的问题）。";

pub const WRAP_UP_GIVEUP_ERROR: &str =
    "本次查询的预算已用完，但模型没有返回可用的结论；已执行的查询结果保留在上方分析过程中。可调大预算后重试。";

pub const BAD_ROUND_RETRY: &str = "[纠正] 上一条回复异常（只含工具标记、回显了提示词或重复内容），已被丢弃。请不要复述问题或提示词，也不要输出任何 XML/工具标记；如需数据请调用 query_database，否则直接用中文给出最终结论。";

pub const BAD_ROUND_GIVEUP_ERROR: &str = "模型本轮输出异常（只含工具标记、回显了提示词或重复退化），本次回答已中止；请重试，或换一个模型（部分模型的工具调用标记会被服务端当成普通文本返回）。已生成内容见上方分析过程。";

pub const CONTINUE_PROMPT: &str = "[续写] 上次输出因 token 上限中断，请从断点继续，不要重复已输出内容。";

pub fn truncated_error(continuations_used: i64) -> String {
    format!(
        "输出达到 token 上限被截断（已自动续写 {continuations_used} 次），结论可能不完整；可在「AI 配置 → 通用设置」中调大「单轮输出 token 上限」。已生成内容见上方分析过程。"
    )
}

pub const WRAP_UP_EMPTY_ERROR: &str =
    "本次查询的预算已用完，但模型没有给出结论；已执行的查询结果保留在上方分析过程中。可调大预算后重试。";

pub fn unknown_database(db_name: &str, available: &[String]) -> String {
    format!(
        "Unknown database '{db_name}'. Available databases: {}. Pass the 'database' parameter matching a '## Database:' header.",
        available.join(", ")
    )
}

pub const BUDGET_SKIP_TOOL: &str = "[BUDGET] The SQL-statement budget for this query is exhausted; this statement was NOT executed. Answer from the results already collected.";

pub fn budget_skip_error(max_tool_calls: i64) -> String {
    format!("已达到本次查询的 SQL 条数上限（{max_tool_calls}），后续语句未执行，正在收尾。")
}

pub fn duplicate_tool_result(step: i64, outcome: &str, replay: &str) -> String {
    format!(
        "[ALREADY EXECUTED at step {step}] This exact SQL was already run in this query ({outcome}).{replay}\nDo NOT run it again — reuse the earlier result and move on to the conclusion."
    )
}

pub fn duplicate_error(step: i64, outcome: &str) -> String {
    format!("已跳过重复查询：该 SQL 在本次查询第 {step} 步执行过（{outcome}），直接复用已有结果。")
}

pub const DUPLICATE_NOTICE: &str = "[收敛提醒] 你已经连续执行了执行过的 SQL（已自动跳过）。不要重复查同样的数据：请直接用已有结果给出结论，或只补一条真正缺失的查询。";

pub fn truncated_note(shown: usize, total: usize) -> String {
    format!(
        "Result truncated: showing the first {shown} of {total} rows. Do NOT re-run the same query to see the rest; aggregate (count/sum/group by) or add filters instead."
    )
}

pub fn tool_reminder(lang_name: &str, result_preview: &str) -> String {
    format!(
        "[REMINDER: You MUST analyze these results and write ALL conclusions in {lang_name}. The language of data values is irrelevant.]\n\n{result_preview}"
    )
}

pub fn max_rounds_error(max_rounds: i64) -> String {
    format!(
        "已执行最大轮数（工具调用轮次上限 {max_rounds}），分析在此结束；可在「AI 配置 → 通用设置」调大「最大工具调用轮次」。已生成内容见上方分析过程。"
    )
}

pub fn language_user_message(lang_name: &str, question: &str) -> String {
    format!(
        "[⬤ Output language: {lang_name}. ALL reasoning, analysis, and conclusions MUST be in {lang_name} — regardless of the question's language or database data values. ⬤] {question}"
    )
}

pub fn skill_section(skill_prompts: &[String], lang_name: &str) -> String {
    let mut s = format!("\n\n## User-Defined Skills\n\n{}", skill_prompts.join("\n\n"));
    s.push_str(&format!(
        "\n\n---\n**REMINDER**: The CRITICAL LANGUAGE REQUIREMENT at the start of this prompt remains in effect. All your responses, reasoning, analysis, and final answers MUST be in {lang_name}. This is non-negotiable."
    ));
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_single_pass() {
        let out = format_template("a {x} b {y} {z}", &[("x", "{y}"), ("y", "2")]);
        assert_eq!(out, "a {y} b 2 {z}");
    }

    #[test]
    fn wrap_up_text() {
        let s = wrap_up_prompt("sql", 3, 10, 12.9, 60);
        assert!(s.starts_with("[收尾] 本次查询的SQL 条数预算已用完（已执行 3/10 条 SQL，已用时 12/60 秒），工具已禁用。\n请立即"));
        assert!(s.ends_with("（便于开启下一轮查询）。"));
    }
}
