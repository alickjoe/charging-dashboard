//! SQL autocomplete (port of the logic in app/routers/custom_query.py).

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::pg::Pools;
use crate::services::db_explorer::{list_columns, list_schemas, list_tables};

pub const SQL_KEYWORDS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "JOIN", "LEFT", "RIGHT", "INNER", "OUTER", "CROSS",
    "ON", "AND", "OR", "NOT", "IN", "LIKE", "BETWEEN", "IS", "NULL", "EXISTS",
    "GROUP", "BY", "ORDER", "HAVING", "LIMIT", "OFFSET", "AS", "DISTINCT",
    "CASE", "WHEN", "THEN", "ELSE", "END", "UNION", "ALL",
    "COUNT", "SUM", "AVG", "MIN", "MAX", "COALESCE", "CAST",
    "ASC", "DESC", "TRUE", "FALSE",
    "WITH", "RECURSIVE", "OVER", "PARTITION", "ROW_NUMBER", "RANK",
    "DENSE_RANK", "LAG", "LEAD", "FIRST_VALUE", "LAST_VALUE",
    "DATE_TRUNC", "EXTRACT", "NOW", "CURRENT_DATE", "CURRENT_TIMESTAMP",
    "INTERVAL", "ILIKE", "SIMILAR", "ANY", "SOME",
];

fn alias_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)(?:FROM|JOIN)\s+((?:"[^"]+"|\w+)(?:\.(?:"[^"]+"|\w+))?)(?:\s+(?:AS\s+)?((?:"[^"]+"|\w+)))?"#,
        )
        .expect("alias regex")
    })
}

fn strip_quotes(s: &str) -> String {
    s.trim_matches('"').to_string()
}

/// `parse_aliases`: `{alias_lower: (schema, table)}`.
pub fn parse_aliases(sql: &str) -> HashMap<String, (String, String)> {
    let mut aliases = HashMap::new();
    for caps in alias_re().captures_iter(sql) {
        let table_ref = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let (schema, table) = if table_ref.contains('.') {
            let parts: Vec<&str> = table_ref.split('.').collect();
            (strip_quotes(parts[0]), strip_quotes(parts[1]))
        } else {
            ("public".to_string(), strip_quotes(table_ref))
        };
        if let Some(alias) = caps.get(2).map(|m| m.as_str()).filter(|a| !a.is_empty()) {
            aliases.insert(strip_quotes(alias).to_lowercase(), (schema.clone(), table.clone()));
        }
        aliases.insert(table.to_lowercase(), (schema.clone(), table.clone()));
        aliases.insert(format!("{schema}.{table}").to_lowercase(), (schema, table));
    }
    aliases
}

fn matches(text: &str, prefix_lower: &str) -> bool {
    text.to_lowercase().starts_with(prefix_lower)
}

fn suggestion(text: String, ty: &str) -> Value {
    json!({"text": text, "type": ty})
}

fn field(row: &crate::store::Row, k: &str) -> String {
    match row.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(v) => crate::util::pyval::py_str(v),
        None => String::new(),
    }
}

/// Suggestions list for `GET /{name}/autocomplete` (lookup failures are swallowed).
pub async fn suggestions(pools: &Pools, name: &str, prefix: &str, sql: &str) -> Vec<Value> {
    let mut out = Vec::new();
    if prefix.is_empty() {
        return out;
    }
    let parts: Vec<&str> = prefix.split('.').collect();
    let aliases = if sql.is_empty() { HashMap::new() } else { parse_aliases(sql) };
    if parts.len() == 1 {
        let word = parts[0].to_lowercase();
        if let Ok(schemas) = list_schemas(pools, name).await {
            for s in schemas {
                if matches(&s, &word) {
                    out.push(suggestion(s, "schema"));
                }
            }
        }
        for kw in SQL_KEYWORDS {
            if matches(kw, &word) {
                out.push(suggestion(kw.to_string(), "keyword"));
            }
        }
    } else if parts.len() == 2 {
        let first = parts[0];
        let partial = parts[1].to_lowercase();
        if let Some((schema, table)) = aliases.get(&first.to_lowercase()) {
            if let Ok(cols) = list_columns(pools, name, table, schema).await {
                for c in cols {
                    let cn = field(&c, "column_name");
                    if matches(&cn, &partial) {
                        out.push(suggestion(format!("{first}.{cn}"), "column"));
                    }
                }
            }
        } else if let Ok(tables) = list_tables(pools, name, first).await {
            for t in tables {
                let tn = field(&t, "table_name");
                if matches(&tn, &partial) {
                    out.push(suggestion(format!("{first}.{tn}"), "table"));
                }
            }
        }
    } else {
        let (schema, table) = (parts[0], parts[1]);
        let partial = parts[2].to_lowercase();
        if let Ok(cols) = list_columns(pools, name, table, schema).await {
            for c in cols {
                let cn = field(&c, "column_name");
                if matches(&cn, &partial) {
                    out.push(suggestion(format!("{schema}.{table}.{cn}"), "column"));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(a: &HashMap<String, (String, String)>, k: &str) -> Option<(String, String)> {
        a.get(k).cloned()
    }

    #[test]
    fn aliases() {
        let a = parse_aliases(
            r#"SELECT * FROM public.orders o JOIN "Sales"."Items" AS "It" ON 1=1 left join users u2 where x"#,
        );
        let p = |s: &str, t: &str| Some((s.to_string(), t.to_string()));
        assert_eq!(get(&a, "o"), p("public", "orders"));
        assert_eq!(get(&a, "orders"), p("public", "orders"));
        assert_eq!(get(&a, "public.orders"), p("public", "orders"));
        assert_eq!(get(&a, "it"), p("Sales", "Items"));
        assert_eq!(get(&a, "items"), p("Sales", "Items"));
        assert_eq!(get(&a, "sales.items"), p("Sales", "Items"));
        assert_eq!(get(&a, "u2"), p("public", "users"));
        assert_eq!(a.len(), 9);

        let b = parse_aliases("select * from t where a=1");
        assert_eq!(get(&b, "where"), p("public", "t"));
        let c = parse_aliases("select * from t");
        assert_eq!(c.len(), 2);
        let d = parse_aliases("SELECT * FROM a.b.c x");
        assert_eq!(get(&d, "c"), None);
        assert_eq!(get(&d, "b"), p("a", "b"));
    }

    #[test]
    fn keyword_matching() {
        let hits: Vec<&str> = SQL_KEYWORDS.iter().copied().filter(|k| matches(k, "co")).collect();
        assert_eq!(hits, vec!["COUNT", "COALESCE"]);
    }
}
