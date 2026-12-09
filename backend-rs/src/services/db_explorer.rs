//! Database exploration (port of app/services/db_explorer_service.py).
//!
//! INTERFACE CONTRACT: `list_schemas`, `list_tables`, `list_columns`, `DbError`.

use serde_json::{Map, Value, json};

use crate::pg::{PgError, PgParam, PgValue, Pool, Pools, QueryResult};
use crate::store::Row;

#[derive(Debug)]
pub enum DbError {
    /// Python `ValueError` (e.g. from `get_pool`).
    Value(String),
    /// asyncpg / timeout errors.
    Pg(PgError),
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DbError::Value(s) => f.write_str(s),
            DbError::Pg(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for DbError {}

impl From<PgError> for DbError {
    /// asyncpg `DataError` (argument encoding) subclasses `ValueError`.
    fn from(e: PgError) -> Self {
        if e.is_value_error() { DbError::Value(e.0) } else { DbError::Pg(e) }
    }
}

pub async fn get_pool(pools: &Pools, name: &str) -> Result<Pool, DbError> {
    pools.get_or_connect(name).await.map_err(DbError::Value)
}

/// `[dict(r) for r in rows]` with `jsonable_encoder` values.
pub fn dict_rows(q: &QueryResult) -> Result<Vec<Row>, DbError> {
    let mut out = Vec::with_capacity(q.rows.len());
    for i in 0..q.rows.len() {
        let mut m = Map::new();
        for (k, v) in q.dict_row(i) {
            m.insert(k.to_string(), v.try_jsonable().map_err(|e| DbError::Pg(PgError(e)))?);
        }
        out.push(m);
    }
    Ok(out)
}

fn column_values(q: &QueryResult, col: &str) -> Vec<String> {
    let idx = q.columns.iter().position(|c| c == col);
    q.rows
        .iter()
        .filter_map(|r| idx.and_then(|i| r.get(i)))
        .map(|v| match v {
            PgValue::Text(s) => s.clone(),
            other => other.py_str(),
        })
        .collect()
}

const SCHEMAS_SQL: &str = "
            SELECT schema_name
            FROM information_schema.schemata
            WHERE schema_name NOT IN ('pg_catalog', 'information_schema')
            ORDER BY schema_name
        ";

const TABLES_SQL: &str = "
            SELECT
                t.table_name,
                t.table_schema AS schema,
                COALESCE(s.n_live_tup, 0)::bigint AS row_count_estimate,
                t.table_type
            FROM information_schema.tables t
            LEFT JOIN pg_stat_user_tables s
                ON s.schemaname = t.table_schema
                AND s.relname = t.table_name
            WHERE t.table_schema = $1
            ORDER BY t.table_name
        ";

const COLUMNS_SQL: &str = "
            SELECT
                c.column_name,
                c.data_type,
                c.is_nullable,
                COALESCE(
                    (SELECT true
                     FROM information_schema.key_column_usage kcu
                     JOIN information_schema.table_constraints tc
                       ON kcu.constraint_name = tc.constraint_name
                     WHERE tc.constraint_type = 'PRIMARY KEY'
                       AND kcu.table_schema = c.table_schema
                       AND kcu.table_name = c.table_name
                       AND kcu.column_name = c.column_name),
                    false
                ) AS is_primary_key
            FROM information_schema.columns c
            WHERE c.table_schema = $1 AND c.table_name = $2
            ORDER BY c.ordinal_position
        ";

pub const VALID_COLUMNS_SQL: &str = "
            SELECT column_name FROM information_schema.columns
            WHERE table_schema = $1 AND table_name = $2
        ";

pub async fn list_schemas(pools: &Pools, name: &str) -> Result<Vec<String>, DbError> {
    let pool = get_pool(pools, name).await?;
    let q = pool.fetch(SCHEMAS_SQL, &[]).await?;
    Ok(column_values(&q, "schema_name"))
}

/// Rows: `table_name`, `schema`, `row_count_estimate`, `table_type` (JSON values).
pub async fn list_tables(pools: &Pools, name: &str, schema: &str) -> Result<Vec<Row>, DbError> {
    let pool = get_pool(pools, name).await?;
    let q = pool.fetch(TABLES_SQL, &[PgParam::Text(schema.to_string())]).await?;
    dict_rows(&q)
}

/// Rows: `column_name`, `data_type`, `is_nullable`, `is_primary_key` (JSON values).
pub async fn list_columns(pools: &Pools, name: &str, table: &str, schema: &str) -> Result<Vec<Row>, DbError> {
    let pool = get_pool(pools, name).await?;
    let q = pool
        .fetch(COLUMNS_SQL, &[PgParam::Text(schema.to_string()), PgParam::Text(table.to_string())])
        .await?;
    dict_rows(&q)
}

/// Column names of `schema.table` from information_schema (unsorted, may repeat).
pub async fn valid_columns(pool: &Pool, schema: &str, table: &str) -> Result<Vec<String>, DbError> {
    let q = pool
        .fetch(VALID_COLUMNS_SQL, &[PgParam::Text(schema.to_string()), PgParam::Text(table.to_string())])
        .await?;
    Ok(column_values(&q, "column_name"))
}

pub struct TableDataArgs {
    pub table_name: String,
    pub schema: String,
    pub page: i64,
    pub page_size: i64,
    pub order_by: Option<String>,
    pub order_dir: String,
    pub time_column: Option<String>,
    pub time_from: Option<String>,
    pub time_to: Option<String>,
}

/// SQL statements built by `fetch_table_data` (exposed for tests).
pub fn table_data_sql(a: &TableDataArgs, cols: &[String], page: i64, page_size: i64) -> (String, String, Vec<String>) {
    let qualified = format!("\"{}\".\"{}\"", a.schema, a.table_name);
    let valid = |c: &str| cols.iter().any(|x| x == c);
    let safe_time = a.time_column.as_deref().filter(|c| !c.is_empty() && valid(c));
    let mut wheres = Vec::new();
    let mut params = Vec::new();
    if let Some(tc) = safe_time {
        if let Some(f) = a.time_from.as_deref().filter(|s| !s.is_empty()) {
            wheres.push(format!("\"{tc}\" >= ${}::timestamptz", params.len() + 1));
            params.push(f.to_string());
        }
        if let Some(t) = a.time_to.as_deref().filter(|s| !s.is_empty()) {
            wheres.push(format!("\"{tc}\" <= ${}::timestamptz", params.len() + 1));
            params.push(t.to_string());
        }
    }
    let where_clause = if wheres.is_empty() { String::new() } else { format!("WHERE {}", wheres.join(" AND ")) };
    let count_sql = format!("SELECT COUNT(*) FROM {qualified} {where_clause}");
    let mut order_clause = String::new();
    if let Some(ob) = a.order_by.as_deref().filter(|c| !c.is_empty() && valid(c)) {
        let dir = if a.order_dir.to_uppercase() == "DESC" { "DESC" } else { "ASC" };
        order_clause = format!("ORDER BY \"{ob}\" {dir}");
    }
    let columns_str = cols.iter().map(|c| format!("\"{c}\"")).collect::<Vec<_>>().join(", ");
    let offset = (page - 1) * page_size;
    let data_sql =
        format!("SELECT {columns_str} FROM {qualified} {where_clause} {order_clause} LIMIT {page_size} OFFSET {offset}");
    (count_sql, data_sql, params)
}

/// `fetch_table_data`: JSON result (values through `jsonable_encoder`).
pub async fn fetch_table_data(pools: &Pools, name: &str, a: &TableDataArgs) -> Result<Value, DbError> {
    let pool = get_pool(pools, name).await?;
    let page_size = a.page_size.min(200);
    let page = a.page.max(1);
    let mut cols = valid_columns(&pool, &a.schema, &a.table_name).await?;
    if cols.is_empty() {
        return Err(DbError::Value(format!("Table '{}.{}' not found or has no columns", a.schema, a.table_name)));
    }
    cols.sort();
    cols.dedup();
    let (count_sql, data_sql, params) = table_data_sql(a, &cols, page, page_size);
    let params: Vec<PgParam> = params.into_iter().map(PgParam::Text).collect();
    let count = pool.fetch(&count_sql, &params).await?;
    let total = match count.scalar() {
        Some(PgValue::Int(i)) => *i,
        _ => 0,
    };
    let rows = pool.fetch(&data_sql, &params).await?;
    let mut out_rows = Vec::with_capacity(rows.rows.len());
    for r in &rows.rows {
        let vals = r.iter().map(|v| v.try_jsonable()).collect::<Result<Vec<_>, _>>().map_err(|e| DbError::Pg(PgError(e)))?;
        out_rows.push(Value::Array(vals));
    }
    Ok(json!({
        "page": page,
        "page_size": page_size,
        "total_rows": total,
        "total_pages": std::cmp::max(1, (total + page_size - 1).div_euclid(page_size)),
        "columns": cols,
        "rows": out_rows,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_data_sql_shapes() {
        let a = TableDataArgs {
            table_name: "t".into(),
            schema: "public".into(),
            page: 2,
            page_size: 10,
            order_by: Some("ts".into()),
            order_dir: "desc".into(),
            time_column: Some("ts".into()),
            time_from: Some("2024-01-01".into()),
            time_to: None,
        };
        let cols = vec!["id".to_string(), "ts".to_string()];
        let (c, d, p) = table_data_sql(&a, &cols, 2, 10);
        assert_eq!(c, "SELECT COUNT(*) FROM \"public\".\"t\" WHERE \"ts\" >= $1::timestamptz");
        assert_eq!(
            d,
            "SELECT \"id\", \"ts\" FROM \"public\".\"t\" WHERE \"ts\" >= $1::timestamptz ORDER BY \"ts\" DESC LIMIT 10 OFFSET 10"
        );
        assert_eq!(p, vec!["2024-01-01".to_string()]);
        let b = TableDataArgs { order_by: Some("zz".into()), time_column: None, ..a };
        let (c, d, _) = table_data_sql(&b, &cols, 1, 50);
        assert_eq!(c, "SELECT COUNT(*) FROM \"public\".\"t\" ");
        assert_eq!(d, "SELECT \"id\", \"ts\" FROM \"public\".\"t\"   LIMIT 50 OFFSET 0");
    }
}
