//! Router assembly, CORS, fallbacks and shared application state.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::json;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tower_http::cors::{AllowHeaders, AllowOrigin, CorsLayer};

use crate::error::{ApiResult, json_response, ok};
use crate::{config, pg, routes, services, store, tunnel};

pub struct AppState {
    pub pools: pg::Pools,
    pub tunnels: tunnel::TunnelManager,
    pub genaihub: services::genaihub::GenaiHubState,
    pub copilot: services::copilot::CopilotState,
    /// Fire-and-forget persistence tasks (e.g. SSE conversation saves).
    pub background: Mutex<JoinSet<()>>,
}

pub type SharedState = Arc<AppState>;

impl AppState {
    pub fn new() -> SharedState {
        let tunnels = tunnel::TunnelManager::default();
        Arc::new(AppState {
            pools: pg::Pools::new(tunnels.clone()),
            tunnels,
            genaihub: services::genaihub::GenaiHubState::default(),
            copilot: services::copilot::CopilotState::default(),
            background: Mutex::new(JoinSet::new()),
        })
    }

    pub fn spawn_background<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Ok(mut set) = self.background.try_lock() {
            while set.try_join_next().is_some() {}
            set.spawn(fut);
        } else {
            tokio::spawn(fut);
        }
    }

    pub async fn shutdown(&self) {
        self.pools.close_all().await;
        self.tunnels.stop_all().await;
        let mut set = self.background.lock().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            while set.join_next().await.is_some() {}
        })
        .await;
    }
}

/// Every path pattern served, used to emulate Starlette's `redirect_slashes`.
const PATTERNS: &[&str] = &[
    "/api/v1/connections",
    "/api/v1/connections/{}/test",
    "/api/v1/connections/test",
    "/api/v1/connections/{}",
    "/api/v1/connections/{}/schemas",
    "/api/v1/connections/{}/tables",
    "/api/v1/connections/{}/tables/{}/columns",
    "/api/v1/connections/{}/tables/{}/data",
    "/api/v1/connections/{}/annotations",
    "/api/v1/connections/{}/tables/{}/chart-data",
    "/api/v1/ai-query-settings",
    "/api/v1/llm-configs",
    "/api/v1/llm-configs/{}",
    "/api/v1/genaihub/environments",
    "/api/v1/genaihub/login",
    "/api/v1/llm-configs/{}/genaihub/status",
    "/api/v1/llm-configs/{}/genaihub/models",
    "/api/v1/llm-configs/{}/genaihub/logout",
    "/api/v1/llm-configs/{}/test",
    "/api/v1/nl-query",
    "/api/v1/nl-query-stream",
    "/api/v1/conversations",
    "/api/v1/conversations/user-questions",
    "/api/v1/conversations/{}",
    "/api/v1/conversations/{}/skill-ids",
    "/api/v1/connections/{}/query",
    "/api/v1/connections/{}/queries",
    "/api/v1/connections/{}/queries/{}",
    "/api/v1/connections/{}/autocomplete",
    "/api/v1/skills",
    "/api/v1/skills/{}",
    "/api/v1/skills/enhance",
    "/health",
    "/api/v1/setup/status",
];

fn pattern_matches(pattern: &str, path: &str) -> bool {
    let ps: Vec<&str> = pattern.split('/').collect();
    let xs: Vec<&str> = path.split('/').collect();
    ps.len() == xs.len() && ps.iter().zip(xs.iter()).all(|(p, x)| if *p == "{}" { !x.is_empty() } else { p == x })
}

async fn fallback(req: Request) -> Response {
    let path = req.uri().path().to_string();
    if path != "/" {
        let alt = if let Some(stripped) = path.strip_suffix('/') { stripped.to_string() } else { format!("{path}/") };
        if PATTERNS.iter().any(|p| pattern_matches(p, &alt)) {
            let host = req
                .headers()
                .get(header::HOST)
                .and_then(|h| h.to_str().ok())
                .unwrap_or("127.0.0.1")
                .to_string();
            let mut location = format!("http://{host}{alt}");
            if let Some(q) = req.uri().query() {
                location.push('?');
                location.push_str(q);
            }
            let mut r = Response::new(Body::empty());
            *r.status_mut() = StatusCode::TEMPORARY_REDIRECT;
            if let Ok(v) = HeaderValue::from_str(&location) {
                r.headers_mut().insert(header::LOCATION, v);
            }
            return r;
        }
    }
    json_response(404, &json!({"detail": "Not Found"}))
}

/// axum answers 405 with an empty body; Starlette sends `{"detail":"Method Not Allowed"}`.
async fn method_not_allowed_json(req: Request, next: Next) -> Response {
    let resp = next.run(req).await;
    if resp.status() == StatusCode::METHOD_NOT_ALLOWED {
        let (parts, _) = resp.into_parts();
        let mut r = json_response(405, &json!({"detail": "Method Not Allowed"}));
        if let Some(allow) = parts.headers.get(header::ALLOW) {
            r.headers_mut().insert(header::ALLOW, allow.clone());
        }
        return r;
    }
    resp
}

async fn health() -> ApiResult<Response> {
    ok(json!({"status": "ok"}))
}

async fn setup_status(State(_s): State<SharedState>) -> ApiResult<Response> {
    let connections = store::connections::list_all().await?;
    let llm_configs = store::llm_configs::list_all().await?;
    ok(json!({"needs_setup": connections.is_empty() && llm_configs.is_empty()}))
}

fn cors() -> CorsLayer {
    let origins: Vec<HeaderValue> =
        config::cors_origins().iter().filter_map(|o| HeaderValue::from_str(o).ok()).collect();
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([
            Method::DELETE,
            Method::GET,
            Method::HEAD,
            Method::OPTIONS,
            Method::PATCH,
            Method::POST,
            Method::PUT,
        ])
        .allow_headers(AllowHeaders::mirror_request())
        .allow_credentials(true)
        .max_age(Duration::from_secs(600))
}

pub fn router(state: SharedState) -> Router {
    Router::new()
        .merge(routes::connections::routes())
        .merge(routes::databases::routes())
        .merge(routes::charts::routes())
        .merge(routes::llm::routes())
        .merge(routes::nl_query::routes())
        .merge(routes::conversations::routes())
        .merge(routes::custom_query::routes())
        .merge(routes::skills::routes())
        .route("/health", get(health))
        .route("/api/v1/setup/status", get(setup_status))
        .fallback(fallback)
        .layer(middleware::from_fn(method_not_allowed_json))
        .layer(cors())
        .with_state(state)
}

pub fn not_found_response() -> impl IntoResponse {
    json_response(404, &json!({"detail": "Not Found"}))
}
