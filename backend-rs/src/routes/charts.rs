//! Chart data route (port of app/routers/charts.py).

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::response::Response;
use axum::routing::post;

use crate::app::SharedState;
use crate::error::{ApiError, ApiResult, ok};
use crate::routes::connections::{QueryParams, with_allow};
use crate::services::chart::{ChartArgs, fetch_chart_data};
use crate::services::db_explorer::DbError;
use crate::validate::parse_body;

pub fn routes() -> Router<SharedState> {
    Router::new().route(
        "/api/v1/connections/{name}/tables/{table_name}/chart-data",
        with_allow(post(chart_data), "POST"),
    )
}

async fn chart_data(
    State(st): State<SharedState>,
    Path((name, table)): Path<(String, String)>,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> ApiResult<Response> {
    let q = QueryParams::parse(q.as_deref());
    let schema = q.str_or("schema", "public");
    let mut b = parse_body(&body)?;
    let x_column = b.req_str("x_column", None, None);
    let y_column = b.req_str("y_column", None, None);
    let _chart_type = b.str_or("chart_type", "bar");
    let aggregation = b.str_or("aggregation", "sum");
    let group_by = b.str_or("group_by", "date_trunc_day");
    let time_from = b.opt_str("time_from");
    let time_to = b.opt_str("time_to");
    let limit = b.int_or("limit", 100, Some(1), Some(500));
    b.finish()?;
    let args = ChartArgs { table_name: table, schema, x_column, y_column, aggregation, group_by, time_from, time_to, limit };
    match fetch_chart_data(&st.pools, &name, &args).await {
        Ok(v) => ok(v),
        Err(DbError::Value(s)) => Err(ApiError::msg(400, s)),
        Err(DbError::Pg(e)) => Err(ApiError::internal(e)),
    }
}
