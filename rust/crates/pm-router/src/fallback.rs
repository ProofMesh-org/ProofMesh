//! Transparent pass-through contract for routes the Rust Host has not taken over.
//!
//! The actual proxy lives in `pm-host` (the only crate allowed to depend on an
//! HTTP client); the router only sees this trait.

use async_trait::async_trait;
use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};

use crate::error::ApiError;
use crate::AppState;

/// Forwards an un-taken-over request to the upstream Python Host.
#[async_trait]
pub trait FallbackHandler: Send + Sync {
    async fn forward(&self, request: Request) -> Response;
}

/// Fallback route: proxies when configured, otherwise answers `404`.
pub async fn proxy(State(state): State<AppState>, request: Request) -> Response {
    match state.fallback() {
        Some(handler) => handler.forward(request).await,
        None => ApiError::not_found("route_not_taken_over").into_response(),
    }
}
