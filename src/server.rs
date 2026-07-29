use std::sync::Arc;
use axum::{
    middleware,
    routing::{get, post},
    Router,
};
use tower_http::cors::CorsLayer;
use tower_http::limit::RequestBodyLimitLayer;

use crate::config::Config;
use crate::proxy::handler::{self, AppState};
use crate::security::circuit_breaker::CircuitBreaker;
use crate::security::rate_limiter::RateLimiter;

/// Create the Axum application with all routes and middleware.
pub fn create_app(config: Arc<Config>, persona: Option<String>) -> Router {
    let circuit_breaker = CircuitBreaker::new(
        config.upstream.retry_max_attempts * 10, // threshold = retries * 10
        30, // timeout seconds
    );
    let rate_limiter = RateLimiter::new(
        config.rate_limit.max_requests,
        config.rate_limit.window_seconds,
        config.rate_limit.enabled,
    );

    // Build a shared HTTP client with connection pooling (singleton transport).
    // This mirrors CLIProxyAPI's antigravityTransport singleton pattern — one
    // connection pool shared across all concurrent requests avoids leaking
    // sockets and goroutines on every stream.
    let http_client = reqwest::Client::builder()
        .danger_accept_invalid_certs(!config.upstream.ssl_verify)
        // Separate connect timeout so slow TCP handshakes don't eat the
        // full request timeout budget (mirrors CLIProxyAPI's behavior).
        .connect_timeout(std::time::Duration::from_secs_f64(config.upstream.connect_timeout_secs))
        .timeout(std::time::Duration::from_secs_f64(config.upstream.timeout_secs))
        .pool_max_idle_per_host(config.upstream.retry_max_attempts as usize * 4)
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        .tcp_keepalive(std::time::Duration::from_secs(30))
        .build()
        .expect("Failed to build HTTP client");

    let state = AppState {
        config,
        circuit_breaker,
        rate_limiter,
        persona,
        http_client,
    };

    Router::new()
        // Routes
        .route("/", get(handler::root_handler))
        .route("/health", get(handler::health_handler))
        .route("/v1/status", get(handler::status_handler))
        .route("/metrics", get(handler::metrics_handler))
        .route("/v1/messages", post(handler::proxy_handler))
        // Middleware — request logging runs first so every request is logged
        .layer(middleware::from_fn(handler::logging_middleware))
        .layer(CorsLayer::permissive())
        .layer(RequestBodyLimitLayer::new(
            state.config.server.max_payload_size,
        ))
        // State
        .with_state(state)
}
