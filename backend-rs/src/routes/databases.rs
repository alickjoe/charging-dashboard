//! Database exploration + annotation routes (port of app/routers/databases.py).

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::response::Response;
use axum::routing::get;
use serde_json::{Map, Value, json};

use crate::app::SharedState;
use crate::error::{ApiError, ApiResult, created, no_content, ok};
use crate::routes::connections::{QueryParams, with_allow};
use crate::services::db_explorer::{self, DbError, TableDataArgs};
use crate::store::{self, Row};
use crate::validate::{self, parse_body, unprocessable};

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/v1/connections/{name}/schemas", with_allow(get(get_schemas), "GET, HEAD"))
        .route("/api/v1/connections/{name}/tables", with_allow(get(get_tables), "GET, HEAD"))
        .route("/api/v1/connections/{name}/tables/{table_name}/columns", with_allow(get(get_columns), "GET, HEAD"))
        .route("/api/v1/connections/{name}/tables/{table_name}/data", with_allow(get(get_table_data), "GET, HEAD"))
        .route(
            "/api/v1/connections/{name}/annotations",
            with_allow(get(get_annotations).put(upsert_annotation).delete(delete_annotation), "GET, HEAD"),
        )
}

/// `except ValueError → 404`; anything else is an unhandled 500.
fn map_err(e: DbError) -> ApiError {
    match e {
        DbError::Value(s) => ApiError::msg(404, s),
        DbError::Pg(e) => ApiError::internal(e),
    }
}

async fn get_schemas(State(st): State<SharedState>, Path(name): Path<String>) -> ApiResult<Response> {
    let schemas = db_explorer::list_schemas(&st.pools, &name).await.map_err(map_err)?;
    ok(json!({"schemas": schemas}))
}

async fn get_tables(State(st): State<SharedState>, Path(name): Path<String>, RawQuery(q): RawQuery) -> ApiResult<Response> {
    let q = QueryParams::parse(q.as_deref());
    let schema = q.str_or("schema", "public");
    let tables = db_explorer::list_tables(&st.pools, &name, &schema).await.map_err(map_err)?;
    ok(json!({"tables": tables}))
}

async fn get_columns(
    State(st): State<SharedState>,
    Path((name, table)): Path<(String, String)>,
    RawQuery(q): RawQuery,
) -> ApiResult<Response> {
    let q = QueryParams::parse(q.as_deref());
    let schema = q.str_or("schema", "public");
    let columns = db_explorer::list_columns(&st.pools, &name, &table, &schema).await.map_err(map_err)?;
    ok(json!({"columns": columns}))
}

async fn get_table_data(
    State(st): State<SharedState>,
    Path((name, table)): Path<(String, String)>,
    RawQuery(q): RawQuery,
) -> ApiResult<Response> {
    let q = QueryParams::parse(q.as_deref());
    let mut errors = Vec::new();
    let schema = q.str_or("schema", "public");
    let page = validate::param_int("query", "page", q.get("page"), Some(1), Some(1), None, &mut errors);
    let page_size = validate::param_int("query", "page_size", q.get("page_size"), Some(50), Some(1), Some(200), &mut errors);
    if !errors.is_empty() {
        return Err(unprocessable(errors));
    }
    let args = TableDataArgs {
        table_name: table,
        schema,
        page,
        page_size,
        order_by: q.get("order_by").map(String::from),
        order_dir: q.str_or("order_dir", "asc"),
        time_column: q.get("time_column").map(String::from),
        time_from: q.get("time_from").map(String::from),
        time_to: q.get("time_to").map(String::from),
    };
    let result = db_explorer::fetch_table_data(&st.pools, &name, &args).await.map_err(map_err)?;
    ok(result)
}

// ─── annotations ─────────────────────────────────────────────────────

/// `AnnotationResponse(**row)` in model field order.
fn annotation_response(row: &Row) -> Value {
    let mut m = Map::new();
    for k in ["id", "connection_name", "table_name", "column_name", "annotation", "created_at", "updated_at"] {
        m.insert(k.into(), row.get(k).cloned().unwrap_or(Value::Null));
    }
    Value::Object(m)
}

async fn get_annotations(Path(name): Path<String>) -> ApiResult<Response> {
    let rows = store::annotations::list_by_connection(&name).await?;
    ok(Value::Array(rows.iter().map(annotation_response).collect()))
}

async fn upsert_annotation(Path(name): Path<String>, body: Bytes) -> ApiResult<Response> {
    let mut b = parse_body(&body)?;
    let table_name = b.req_str("table_name", None, None);
    let column_name = b.opt_str("column_name");
    let annotation = b.str_or("annotation", "");
    b.finish()?;
    let row = store::annotations::upsert(&name, &table_name, column_name, &annotation).await?;
    created(annotation_response(&row))
}

async fn delete_annotation(Path(name): Path<String>, RawQuery(q): RawQuery) -> ApiResult<Response> {
    let q = QueryParams::parse(q.as_deref());
    let Some(table_name) = q.get("table_name") else {
        let mut errors = Vec::new();
        validate::param_missing("query", "table_name", &mut errors);
        return Err(unprocessable(errors));
    };
    let column_name = q.get("column_name").map(String::from);
    if !store::annotations::delete(&name, table_name, column_name).await? {
        return Err(ApiError::msg(404, "注解不存在"));
    }
    no_content()
}
