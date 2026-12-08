//! Chart data aggregation (port of app/services/chart_service.py).

use serde_json::{Value, json};

use crate::pg::{PgError, PgParam, PgValue, Pools};
use crate::services::db_explorer::{DbError, get_pool, valid_columns};

pub struct ChartArgs {
    pub table_name: String,
    pub schema: String,
    pub x_column: String,
    pub y_column: String,
    pub aggregation: String,
    pub group_by: String,
    pub time_from: Option<String>,
    pub time_to: Option<String>,
    pub limit: i64,
}

const ALLOWED_AGGREGATIONS: &[&str] = &["sum", "avg", "count", "none"];

fn trunc_unit(group_by: &str) -> Option<Option<&'static str>> {
    match group_by {
        "date_trunc_day" => Some(Some("day")),
        "date_trunc_hour" => Some(Some("hour")),
        "date_trunc_month" => Some(Some("month")),
        "none" => Some(None),
        _ => None,
    }
}

/// Builds `(sql, params, agg_label)`; assumes inputs were validated.
pub fn chart_sql(a: &ChartArgs) -> (String, Vec<String>, String) {
    let x = &a.x_column;
    let y = &a.y_column;
    let agg_expr = match a.aggregation.as_str() {
        "count" => format!("COUNT(\"{y}\")"),
        "avg" => format!("AVG(\"{y}\")"),
        "sum" => format!("SUM(\"{y}\")"),
        _ => format!("\"{y}\""),
    };
    let agg_label = format!("{y} ({})", a.aggregation.to_uppercase());
    let (select_x, group_clause, order_clause) = match trunc_unit(&a.group_by).flatten() {
        Some(unit) => {
            let g = format!("date_trunc('{unit}', \"{x}\")");
            (format!("{g} AS x_val"), format!("GROUP BY {g}"), format!("ORDER BY {g}"))
        }
        None => (format!("\"{x}\" AS x_val"), format!("GROUP BY \"{x}\""), format!("ORDER BY \"{x}\"")),
    };
    let mut wheres = Vec::new();
    let mut params = Vec::new();
    if let Some(f) = a.time_from.as_deref().filter(|s| !s.is_empty()) {
        wheres.push(format!("\"{x}\" >= ${}::timestamptz", params.len() + 1));
        params.push(f.to_string());
    }
    if let Some(t) = a.time_to.as_deref().filter(|s| !s.is_empty()) {
        wheres.push(format!("\"{x}\" <= ${}::timestamptz", params.len() + 1));
        params.push(t.to_string());
    }
    let where_clause = if wheres.is_empty() { String::new() } else { format!("WHERE {}", wheres.join(" AND ")) };
    let qualified = format!("\"{}\".\"{}\"", a.schema, a.table_name);
    let sql = format!(
        "\n            SELECT {select_x}, {agg_expr} AS y_val\n            FROM {qualified}\n            {where_clause}\n            {group_clause}\n            {order_clause}\n            LIMIT {}\n        ",
        a.limit
    );
    (sql, params, agg_label)
}

/// `fetch_chart_data`. `DbError::Value` → HTTP 400, `DbError::Pg` → 500.
pub async fn fetch_chart_data(pools: &Pools, name: &str, a: &ChartArgs) -> Result<Value, DbError> {
    let pool = get_pool(pools, name).await?;
    if !ALLOWED_AGGREGATIONS.contains(&a.aggregation.as_str()) {
        return Err(DbError::Value(format!("Invalid aggregation: {}", a.aggregation)));
    }
    if trunc_unit(&a.group_by).is_none() {
        return Err(DbError::Value(format!("Invalid group_by: {}", a.group_by)));
    }
    let cols = valid_columns(&pool, &a.schema, &a.table_name).await?;
    if cols.is_empty() {
        return Err(DbError::Value(format!("Table '{}.{}' not found", a.schema, a.table_name)));
    }
    for c in [&a.x_column, &a.y_column] {
        if !cols.contains(c) {
            return Err(DbError::Value(format!("Column '{c}' not found in table '{}'", a.table_name)));
        }
    }
    let (sql, params, agg_label) = chart_sql(a);
    let params: Vec<PgParam> = params.into_iter().map(PgParam::Text).collect();
    let q = pool.fetch(&sql, &params).await?;
    let xi = q.columns.iter().position(|c| c == "x_val");
    let yi = q.columns.iter().position(|c| c == "y_val");
    let mut labels = Vec::with_capacity(q.rows.len());
    let mut data = Vec::with_capacity(q.rows.len());
    for r in &q.rows {
        let xv = xi.and_then(|i| r.get(i)).unwrap_or(&PgValue::Null);
        labels.push(Value::String(xv.py_str()));
    }
    for r in &q.rows {
        let yv = yi.and_then(|i| r.get(i)).unwrap_or(&PgValue::Null);
        let f = if yv.py_truthy() {
            match yv.py_float() {
                Ok(f) => f,
                // float(str) raises ValueError (→ 400); other types raise TypeError (→ 500).
                Err(e) if matches!(yv, PgValue::Text(_)) => return Err(DbError::Value(e)),
                Err(e) => return Err(DbError::Pg(PgError(e))),
            }
        } else {
            0.0
        };
        data.push(crate::json::float(f));
    }
    Ok(json!({
        "labels": labels,
        "datasets": [{"label": agg_label, "data": data}],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chart_sql_shape() {
        let a = ChartArgs {
            table_name: "t".into(),
            schema: "public".into(),
            x_column: "ts".into(),
            y_column: "v".into(),
            aggregation: "sum".into(),
            group_by: "date_trunc_day".into(),
            time_from: None,
            time_to: Some("2024".into()),
            limit: 100,
        };
        let (sql, p, label) = chart_sql(&a);
        assert_eq!(label, "v (SUM)");
        assert_eq!(p, vec!["2024".to_string()]);
        assert_eq!(
            sql,
            "\n            SELECT date_trunc('day', \"ts\") AS x_val, SUM(\"v\") AS y_val\n            FROM \"public\".\"t\"\n            WHERE \"ts\" <= $1::timestamptz\n            GROUP BY date_trunc('day', \"ts\")\n            ORDER BY date_trunc('day', \"ts\")\n            LIMIT 100\n        "
        );
    }
}
