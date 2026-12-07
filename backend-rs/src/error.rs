//! HTTP error type mirroring FastAPI `HTTPException` and Starlette's 500.

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::json;

#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub detail: Value,
    pub internal: bool,
}

impl ApiError {
    pub fn new(status: u16, detail: Value) -> Self {
        Self { status, detail, internal: false }
    }
    pub fn msg(status: u16, detail: impl Into<String>) -> Self {
        Self::new(status, Value::String(detail.into()))
    }
    /// Unhandled exception → Starlette `500 Internal Server Error` (text/plain).
    pub fn internal(e: impl std::fmt::Display) -> Self {
        tracing::error!("unhandled error: {e}");
        Self { status: 500, detail: Value::Null, internal: true }
    }
    pub fn not_found() -> Self {
        Self::msg(404, "Not Found")
    }
}

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        ApiError::internal(e.into())
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

pub fn json_response(status: u16, v: &Value) -> Response {
    let body = json::dumps(v, json::RESPONSE);
    let mut r = Response::new(Body::from(body));
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    r
}

pub fn ok(v: Value) -> ApiResult<Response> {
    Ok(json_response(200, &v))
}

pub fn created(v: Value) -> ApiResult<Response> {
    Ok(json_response(201, &v))
}

pub fn no_content() -> ApiResult<Response> {
    let mut r = Response::new(Body::empty());
    *r.status_mut() = StatusCode::NO_CONTENT;
    Ok(r)
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if self.internal {
            let mut r = Response::new(Body::from("Internal Server Error"));
            *r.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            r.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
            return r;
        }
        json_response(self.status, &json!({"detail": self.detail}))
    }
}
