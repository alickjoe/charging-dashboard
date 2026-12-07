//! SQL read-only safety validator (port of `app/services/sql_validator.py`).

use std::sync::LazyLock;

use regex::Regex;

use crate::util::pystr::py_strip;

static FORBIDDEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bINSERT\b|\bUPDATE\b|\bDELETE\b|\bDROP\b|\bALTER\b|\bTRUNCATE\b|\bCREATE\b|\bREPLACE\b|\bGRANT\b|\bREVOKE\b|\bCOPY\b|\bVACUUM\b|\bEXECUTE\b|\bCALL\b|\bDO\b",
    )
    .unwrap()
});
static LINE_COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"--[^\n]*").unwrap());
static BLOCK_COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)/\*.*?\*/").unwrap());
static SQ_STRING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"'[^']*'").unwrap());
static DQ_STRING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""[^"]*""#).unwrap());

fn remove_comments(sql: &str) -> String {
    let s = LINE_COMMENT.replace_all(sql, "");
    BLOCK_COMMENT.replace_all(&s, "").into_owned()
}

fn has_multiple_statements(sql: &str) -> bool {
    let s = SQ_STRING.replace_all(sql, "");
    let s = DQ_STRING.replace_all(&s, "");
    s.split(';').filter(|p| !py_strip(p).is_empty()).count() > 1
}

/// `validate_readonly_sql(sql)`: `Ok(sanitized_sql)` or `Err(error_message)`.
pub fn validate_sql(sql: &str) -> Result<String, String> {
    if py_strip(sql).is_empty() {
        return Err("SQL 为空".into());
    }
    let removed = remove_comments(sql);
    let sanitized = py_strip(&removed).to_string();
    if FORBIDDEN_RE.is_match(&sanitized) {
        return Err("SQL 包含禁止的写操作关键字".into());
    }
    if has_multiple_statements(&sanitized) {
        return Err("不允许执行多条 SQL 语句".into());
    }
    let upper = sanitized.to_uppercase();
    let upper = upper.trim_start_matches(crate::util::pystr::py_isspace);
    if !(upper.starts_with("SELECT") || upper.starts_with("WITH")) {
        return Err("只允许 SELECT 或 WITH ... SELECT 查询".into());
    }
    Ok(sanitized)
}

/// Python-compatible tuple form `(is_valid, sanitized_or_error)`.
pub fn validate_readonly_sql(sql: &str) -> (bool, String) {
    match validate_sql(sql) {
        Ok(s) => (true, s),
        Err(e) => (false, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validator_cases() {
        assert_eq!(validate_sql("").unwrap_err(), "SQL 为空");
        assert_eq!(validate_sql("  \n ").unwrap_err(), "SQL 为空");
        assert_eq!(validate_sql(" select 1; ").unwrap(), "select 1;");
        assert_eq!(validate_sql("-- hi\nSELECT 1 /* x\n y */").unwrap(), "SELECT 1");
        assert_eq!(validate_sql("SELECT * FROM t; DROP TABLE t").unwrap_err(), "SQL 包含禁止的写操作关键字");
        assert_eq!(validate_sql("select updated_at from t").unwrap(), "select updated_at from t");
        assert_eq!(validate_sql("select 1 as do").unwrap_err(), "SQL 包含禁止的写操作关键字");
        assert_eq!(validate_sql("select 1; select 2").unwrap_err(), "不允许执行多条 SQL 语句");
        assert_eq!(validate_sql("select ';' ; ").unwrap(), "select ';' ;");
        assert_eq!(validate_sql("explain select 1").unwrap_err(), "只允许 SELECT 或 WITH ... SELECT 查询");
        assert_eq!(validate_sql("with x as (select 1) select * from x").unwrap(), "with x as (select 1) select * from x");
        assert_eq!(validate_sql("-- only comment").unwrap_err(), "只允许 SELECT 或 WITH ... SELECT 查询");
        // `\b` is Unicode-aware like Python's `re`.
        assert_eq!(validate_sql("select 1 as é_delete").unwrap(), "select 1 as é_delete");
        assert_eq!(validate_sql("select 'a-- b' from t").unwrap(), "select 'a");
    }
}
