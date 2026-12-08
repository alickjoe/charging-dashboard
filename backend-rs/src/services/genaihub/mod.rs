//! Volvo GenAI Hub integration (port of `app/services/genaihub/`).

pub mod browser_sidecar;
pub mod catalog;
pub mod environments;
pub mod errors;
pub mod oauth;
pub mod rate_limiter;
pub mod token_manager;

#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::sync::Mutex;

/// Process-wide GenAI Hub state held in `AppState::genaihub`.
#[derive(Default)]
pub struct GenaiHubState {
    pub tokens: token_manager::TokenManager,
    pub catalog: catalog::CatalogCache,
    /// Models that rejected a non-default `temperature` (learned at runtime).
    pub no_temperature: Mutex<HashSet<String>>,
    /// Client-side pacing per quota identity (env + AAD user).
    pub limiter: rate_limiter::RateLimiter,
}
