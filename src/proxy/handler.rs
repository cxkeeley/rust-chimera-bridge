use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use axum::{
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use futures::StreamExt;
use uuid::Uuid;

use crate::config::Config;
use crate::models::anthropic::{AnthropicRequest, SseEvent};
use crate::models::openai::{OpenAIRequest, OpenAIStreamChunk};
use crate::security::circuit_breaker::CircuitBreaker;
use crate::security::rate_limiter::RateLimiter;
use crate::sse::encoder::format_sse_event;
use crate::sse::parser::SseParser;
use crate::translate::to_anthropic::{build_tools_list, SseTranslator};
use crate::translate::to_openai::translate_request;

/// Shared application state.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<crate::config::Config>,
    pub circuit_breaker: Arc<CircuitBreaker>,
    pub rate_limiter: Arc<RateLimiter>,
    pub persona: Option<String>,
    pub http_client: reqwest::Client,
}

// ── Retry Logic ──────────────────────────────────────────────────────────────

/// HTTP status codes that are retryable (transient server/network errors).
fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504)
}

/// Determine if an error from reqwest is retryable.
/// Connection errors, timeouts, and DNS failures are retryable.
/// Client errors (4xx except 408/429) are not.
fn is_retryable_error(err: &reqwest::Error) -> bool {
    if err.is_timeout() || err.is_connect() || err.is_request() {
        return true;
    }
    if let Some(status) = err.status() {
        return is_retryable_status(status);
    }
    // Builder errors, redirect policy errors, etc. are not retryable
    false
}

/// Calculate retry delay with exponential backoff and jitter.
/// delay = base_delay * 2^attempt + jitter (±25%)
/// Capped at max_delay.
fn retry_delay(attempt: u32, base_delay: f64, max_delay: f64) -> Duration {
    let delay = base_delay * 2_f64.powi(attempt as i32);
    let jitter_range = delay * 0.25;
    // Simple deterministic jitter using attempt as seed to avoid std::rand dependency
    let jitter = jitter_range * (if attempt.is_multiple_of(2) { 0.7 } else { -0.3 });
    let actual = (delay + jitter).clamp(0.1, max_delay);
    Duration::from_secs_f64(actual)
}

/// Build the upstream request headers and body, returning a reqwest::RequestBuilder.
fn build_upstream_request(
    http_client: &reqwest::Client,
    config: &Config,
    payload_json: &str,
    anthropic_beta: &Option<String>,
) -> reqwest::RequestBuilder {
    let mut req_builder = http_client
        .post(&config.upstream.target_url)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        .header("User-Agent", "cli-proxy-openai-compat")
        .header("Cache-Control", "no-cache");

    if !config.upstream.token.is_empty() {
        req_builder = req_builder.header("Authorization", format!("Bearer {}", config.upstream.token));
    }

    if let Some(ref beta) = anthropic_beta {
        req_builder = req_builder.header("anthropic-beta", beta);
    }

    req_builder.body(payload_json.to_string())
}

/// POST /v1/messages — main proxy handler (supports both streaming and non-streaming).
pub async fn proxy_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<AnthropicRequest>,
) -> Response {
    // ── Extract anthropic-beta header for prompt caching support ──────────
    let anthropic_beta = headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let request_id = Uuid::new_v4().to_string()[..8].to_string();
    let is_streaming = payload.stream.unwrap_or(true);
    tracing::info!(
        "[handler] POST /v1/messages — request_id={}, messages={}, tools={}, stream={}",
        request_id,
        payload.messages.len(),
        payload.tools.as_ref().map(|t| t.len()).unwrap_or(0),
        is_streaming,
    );

    // ── Rate limiting check ──────────────────────────────────────────────
    if !state.rate_limiter.is_allowed().await {
        let retry_after = state.rate_limiter.get_retry_after().await;
        tracing::warn!("[handler] Rate limit exceeded. Retry after: {}s", retry_after);
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", retry_after.to_string())],
            Json(serde_json::json!({
                "error": {
                    "message": "Rate limit exceeded",
                    "code": "rate_limit_exceeded"
                }
            })),
        )
            .into_response();
    }

    // ── Translate request ────────────────────────────────────────────────
    let tools_list = build_tools_list(&payload.tools);
    let upstream_req = translate_request(payload, &state.config, &state.persona);

    if is_streaming {
        handle_streaming_response(state, upstream_req, tools_list, anthropic_beta).await
    } else {
        handle_nonstreaming_response(state, upstream_req, tools_list, anthropic_beta).await
    }
}

/// Handle a streaming response — emit SSE events as they arrive from upstream.
async fn handle_streaming_response(
    state: AppState,
    upstream_req: OpenAIRequest,
    tools_list: HashMap<String, String>,
    anthropic_beta: Option<String>,
) -> Response {
    let (tx, rx) = mpsc::unbounded_channel::<String>();

    let state_clone = state.clone();
    tokio::spawn(async move {
        if let Err(e) = start_proxy_stream(
            upstream_req,
            &state_clone.config,
            &state_clone.circuit_breaker,
            state_clone.http_client,
            tx.clone(),
            tools_list,
            anthropic_beta,
        ).await {
            tracing::error!("[handler] Stream error: {:?}", e);
            let error_events = finalize_with_error(&e);
            let _ = send_events(&tx, &error_events);
        }
    });

    let stream = UnboundedReceiverStream::new(rx).map(|s| Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(s)));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .body(axum::body::Body::from_stream(stream))
        .unwrap()
}

/// Handle a non-streaming response — collect all SSE data and build a single response.
async fn handle_nonstreaming_response(
    state: AppState,
    upstream_req: OpenAIRequest,
    tools_list: HashMap<String, String>,
    anthropic_beta: Option<String>,
) -> Response {
    let payload_json = serde_json::to_string(&upstream_req).unwrap_or_default();
    let max_attempts = state.config.upstream.retry_max_attempts.max(1);
    let base_delay = state.config.upstream.retry_base_delay_secs.max(0.1);
    let max_delay = state.config.upstream.retry_max_delay_secs.max(1.0);

    for attempt in 0..max_attempts {
        // Check circuit breaker before each attempt
        if !state.circuit_breaker.can_request().await {
            tracing::warn!("[handler] Circuit breaker is OPEN — rejecting request");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": {
                        "message": "Upstream circuit breaker is open",
                        "code": "circuit_breaker_open"
                    }
                })),
            ).into_response();
        }

        let req_builder = build_upstream_request(
            &state.http_client,
            &state.config,
            &payload_json,
            &anthropic_beta,
        );

        match req_builder.send().await {
            Ok(resp) => {
                let status = resp.status();
                if !status.is_success() {
                    if attempt + 1 < max_attempts && is_retryable_status(status) {
                        let delay = retry_delay(attempt, base_delay, max_delay);
                        tracing::warn!(
                            "[handler] Upstream error: status={}, attempt={}/{}, retrying in {:?}",
                            status, attempt + 1, max_attempts, delay,
                        );
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    state.circuit_breaker.record_failure().await;
                    let error_text = resp.text().await.unwrap_or_default();
                    let classified = classify_upstream_error(status, &error_text);
                    tracing::error!(
                        "[handler] Upstream error: status={}, code={}, body={}",
                        status, classified.code, error_text,
                    );
                    return (
                        classified.status,
                        Json(serde_json::json!({
                            "error": {
                                "message": classified.message,
                                "code": classified.code
                            }
                        })),
                    ).into_response();
                }

                state.circuit_breaker.record_success().await;

                // Collect all SSE data
                let body_bytes = resp.bytes().await.unwrap_or_default();
                let body_str = String::from_utf8_lossy(&body_bytes);

                // Build non-streaming response
                let response = build_nonstream_response(&body_str, &tools_list);

                return (
                    StatusCode::OK,
                    Json(response),
                ).into_response();
            }
            Err(e) => {
                if attempt + 1 < max_attempts && is_retryable_error(&e) {
                    let delay = retry_delay(attempt, base_delay, max_delay);
                    tracing::warn!(
                        "[handler] Upstream request failed: attempt={}/{}, retrying in {:?}: {:?}",
                        attempt + 1, max_attempts, delay, e,
                    );
                    tokio::time::sleep(delay).await;
                    continue;
                }
                state.circuit_breaker.record_failure().await;
                tracing::error!(
                    "[handler] Upstream request failed after {} attempts: {:?}",
                    max_attempts, e,
                );
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({
                        "error": {
                            "message": format!("Upstream request failed: {}", e),
                            "code": "upstream_error"
                        }
                    })),
                ).into_response();
            }
        }
    }

    // Should never reach here, but just in case
    (
        StatusCode::BAD_GATEWAY,
        Json(serde_json::json!({
            "error": {
                "message": "Upstream request failed after all retries",
                "code": "upstream_error"
            }
        })),
    ).into_response()
}

/// Build a non-streaming Anthropic response from accumulated SSE data.
fn build_nonstream_response(accumulated_sse: &str, tools_list: &HashMap<String, String>) -> Value {
    crate::translate::to_anthropic::build_nonstream_response(accumulated_sse, tools_list)
}

/// GET / — root status endpoint.
pub async fn root_handler(State(state): State<AppState>) -> Json<Value> {
    Json(serde_json::json!({
        "status": "online",
        "bridge": "chimera-rust",
        "version": env!("CARGO_PKG_VERSION"),
        "model": state.config.upstream.model,
    }))
}

/// GET /health — liveness probe.
pub async fn health_handler(State(_state): State<AppState>) -> Json<Value> {
    Json(serde_json::json!({
        "status": "healthy"
    }))
}

/// GET /v1/status — circuit breaker + rate limiter state.
pub async fn status_handler(State(state): State<AppState>) -> Json<Value> {
    let cb_state = state.circuit_breaker.state().await;
    let cb_failures = state.circuit_breaker.failure_count().await;
    let rl_count = state.rate_limiter.request_count().await;

    Json(serde_json::json!({
        "circuit_breaker": {
            "state": format!("{:?}", cb_state),
            "failure_count": cb_failures,
            "total_requests": state.circuit_breaker.total_requests.load(std::sync::atomic::Ordering::Relaxed),
            "total_failures": state.circuit_breaker.total_failures.load(std::sync::atomic::Ordering::Relaxed),
            "trips": state.circuit_breaker.circuit_breaker_trips.load(std::sync::atomic::Ordering::Relaxed),
        },
        "rate_limiter": {
            "enabled": state.config.rate_limit.enabled,
            "current_count": rl_count,
            "max_requests": state.config.rate_limit.max_requests,
        },
        "model": state.config.upstream.model,
    }))
}

/// GET /metrics — Prometheus-compatible metrics.
pub async fn metrics_handler(State(state): State<AppState>) -> String {
    let cb_state = format!("{:?}", state.circuit_breaker.state().await);
    let total_reqs = state.circuit_breaker.total_requests.load(std::sync::atomic::Ordering::Relaxed);
    let total_fails = state.circuit_breaker.total_failures.load(std::sync::atomic::Ordering::Relaxed);
    let trips = state.circuit_breaker.circuit_breaker_trips.load(std::sync::atomic::Ordering::Relaxed);

    format!(
        "# HELP chimera_requests_total Total requests processed\n\
         # TYPE chimera_requests_total counter\n\
         chimera_requests_total {}\n\
         # HELP chimera_failures_total Total upstream failures\n\
         # TYPE chimera_failures_total counter\n\
         chimera_failures_total {}\n\
         # HELP chimera_circuit_breaker_trips_total Total circuit breaker trips\n\
         # TYPE chimera_circuit_breaker_trips_total counter\n\
         chimera_circuit_breaker_trips_total {}\n\
         # HELP chimera_circuit_breaker_state Current circuit breaker state\n\
         # TYPE chimera_circuit_breaker_state gauge\n\
         chimera_circuit_breaker_state {}",
        total_reqs, total_fails, trips,
        match cb_state.as_str() {
            "Closed" => "0",
            "HalfOpen" => "1",
            "Open" => "2",
            _ => "-1",
        }
    )
}

/// Start the upstream proxy stream and translate SSE events.
/// Retries the initial HTTP request on transient errors with exponential backoff.
async fn start_proxy_stream(
    upstream_req: OpenAIRequest,
    config: &Config,
    circuit_breaker: &CircuitBreaker,
    http_client: reqwest::Client,
    tx: mpsc::UnboundedSender<String>,
    tools_list: HashMap<String, String>,
    anthropic_beta: Option<String>,
) -> Result<(), String> {
    let payload_json = serde_json::to_string(&upstream_req).map_err(|e| format!("Serialization error: {}", e))?;
    let max_attempts = config.upstream.retry_max_attempts.max(1);
    let base_delay = config.upstream.retry_base_delay_secs.max(0.1);
    let max_delay = config.upstream.retry_max_delay_secs.max(1.0);

    // Retry loop for the initial HTTP request
    let resp = 'retry: {
        let mut last_error = None;
        for attempt in 0..max_attempts {
            // Check circuit breaker before each attempt
            if !circuit_breaker.can_request().await {
                return Err("Circuit breaker is open".to_string());
            }

            let req_builder = build_upstream_request(
                &http_client,
                config,
                &payload_json,
                &anthropic_beta,
            );

            match req_builder.send().await {
                Ok(response) => {
                    let status = response.status();
                    if !status.is_success() {
                        if attempt + 1 < max_attempts && is_retryable_status(status) {
                            let delay = retry_delay(attempt, base_delay, max_delay);
                            tracing::warn!(
                                "[handler] Stream upstream error: status={}, attempt={}/{}, retrying in {:?}",
                                status, attempt + 1, max_attempts, delay,
                            );
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                        circuit_breaker.record_failure().await;
                        let error_text = response.text().await.unwrap_or_default();
                        let classified = classify_upstream_error(status, &error_text);
                        return Err(format!("{}: {} (code: {})", classified.message, classified.code, classified.status.as_u16()));
                    }
                    circuit_breaker.record_success().await;
                    break 'retry response;
                }
                Err(e) => {
                    last_error = Some(e);
                    if attempt + 1 < max_attempts && is_retryable_error(last_error.as_ref().unwrap()) {
                        let delay = retry_delay(attempt, base_delay, max_delay);
                        tracing::warn!(
                            "[handler] Stream upstream request failed: attempt={}/{}, retrying in {:?}: {:?}",
                            attempt + 1, max_attempts, delay, last_error.as_ref().unwrap(),
                        );
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    circuit_breaker.record_failure().await;
                    return Err(format!(
                        "Upstream unreachable after {} attempts: {}",
                        max_attempts, last_error.as_ref().unwrap(),
                    ));
                }
            }
        }
        return Err(last_error.map_or(
            "Upstream request failed after all retries".to_string(),
            |e| format!("Upstream request failed after {} attempts: {}", max_attempts, e),
        ));
    };

    // Create the SSE translator with the model name
    let mut translator = SseTranslator::new(tools_list, config.upstream.model.clone());

    // Parse the SSE stream
    let mut parser = SseParser::new();
    let mut stream = resp.bytes_stream();

    while let Some(chunk_result) = stream.next().await {
        match chunk_result {
            Ok(chunk) => {
                let lines = parser.feed(&chunk);
                for line in &lines {
                    if line == "[DONE]" {
                        let done_events = translator.handle_done();
                        send_events(&tx, &done_events)?;
                        return Ok(());
                    }

                    // Parse the JSON line
                    if let Ok(chunk_data) = serde_json::from_str::<OpenAIStreamChunk>(line) {
                        let events = translator.feed_chunk(&chunk_data);
                        send_events(&tx, &events)?;
                    }
                }

                // Also try to parse raw JSON lines that don't have the data: prefix
                // (some upstreams send malformed SSE without the data: prefix)
                if lines.is_empty() {
                    let chunk_str = String::from_utf8_lossy(&chunk);
                    for line in chunk_str.lines() {
                        let trimmed = line.trim();
                        if trimmed.is_empty() || trimmed.starts_with(':') || trimmed.starts_with("event:") || trimmed.starts_with("id:") || trimmed.starts_with("retry:") {
                            continue;
                        }
                        if trimmed == "[DONE]" {
                            let done_events = translator.handle_done();
                            send_events(&tx, &done_events)?;
                            return Ok(());
                        }
                        if let Ok(chunk_data) = serde_json::from_str::<OpenAIStreamChunk>(trimmed) {
                            let events = translator.feed_chunk(&chunk_data);
                            send_events(&tx, &events)?;
                        }
                    }
                }
            }
            Err(e) => {
                tracing::error!("[handler] Stream read error: {:?}", e);
                let final_events = translator.finalize(false);
                send_events(&tx, &final_events)?;
                return Err(format!("Stream read error: {}", e));
            }
        }
    }

    // Stream ended — finalize
    // Feed a synthetic [DONE] marker through the translator so pending
    // response.completed events are still emitted exactly once.
    // (mirrors CLIProxyAPI's openai_compat_executor.go behavior)
    let done_events = translator.handle_done();
    send_events(&tx, &done_events)?;

    Ok(())
}

/// Send events to the SSE channel.
fn send_events(tx: &mpsc::UnboundedSender<String>, events: &[SseEvent]) -> Result<(), String> {
    for event in events {
        let formatted = format_sse_event(event);
        if tx.send(formatted).is_err() {
            return Err("Channel closed".to_string());
        }
    }
    Ok(())
}

/// Create error events for upstream failures.
fn finalize_with_error(message: &str) -> Vec<SseEvent> {
    vec![SseEvent::Error {
        message: message.to_string(),
    }]
}

// ── Logging Middleware ──────────────────────────────────────────────────────────

/// Axum middleware that logs every request with method, URI, status, and duration.
pub async fn logging_middleware(
    req: Request,
    next: Next,
) -> Response {
    let start = Instant::now();
    let method = req.method().clone();
    let uri = req.uri().clone();

    let response = next.run(req).await;
    let duration = start.elapsed();
    let status = response.status();

    tracing::info!(
        "[access] {} {} -> {} ({:?})",
        method,
        uri,
        status,
        duration,
    );

    response
}

// ── Upstream Error Classification ──────────────────────────────────────────────

/// Classified upstream error with a specific error code for the client.
#[derive(Debug, Clone)]
pub struct UpstreamError {
    pub status: StatusCode,
    pub message: String,
    pub code: String,
}

/// Classify an upstream HTTP response status into a structured error.
/// Instead of returning a generic 502 for everything, we map the status
/// to the most appropriate HTTP code and error message so the client
/// (Claude Code) can surface actionable feedback.
pub fn classify_upstream_error(status: reqwest::StatusCode, body: &str) -> UpstreamError {
    match status.as_u16() {
        400 => UpstreamError {
            status: StatusCode::BAD_REQUEST,
            message: format!("Upstream returned 400 Bad Request: {}", truncate_error_body(body)),
            code: "invalid_request_error".to_string(),
        },
        401 | 403 => UpstreamError {
            status: StatusCode::UNAUTHORIZED,
            message: format!("Upstream returned {} — check API key / authentication", status),
            code: "authentication_error".to_string(),
        },
        404 => UpstreamError {
            status: StatusCode::NOT_FOUND,
            message: format!("Upstream returned 404 — model or endpoint not found: {}", truncate_error_body(body)),
            code: "not_found".to_string(),
        },
        413 => UpstreamError {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            message: "Request too large for upstream".to_string(),
            code: "payload_too_large".to_string(),
        },
        429 => UpstreamError {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: format!("Upstream rate limited: {}", truncate_error_body(body)),
            code: "rate_limit_exceeded".to_string(),
        },
        422 => UpstreamError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: format!("Upstream rejected request: {}", truncate_error_body(body)),
            code: "invalid_request_error".to_string(),
        },
        500 | 502 | 503 | 504 => UpstreamError {
            status: StatusCode::BAD_GATEWAY,
            message: format!("Upstream error ({}): {}", status, truncate_error_body(body)),
            code: "upstream_error".to_string(),
        },
        _ => UpstreamError {
            status: StatusCode::BAD_GATEWAY,
            message: format!("Unexpected upstream response ({}): {}", status, truncate_error_body(body)),
            code: "upstream_error".to_string(),
        },
    }
}

/// Truncate an upstream error body to a reasonable length and sanitize it.
fn truncate_error_body(body: &str) -> String {
    let sanitized: String = body
        .chars()
        .filter(|&c| c.is_ascii_graphic() || c == ' ' || c == '\n')
        .collect();
    let trimmed = sanitized.trim();
    if trimmed.len() > 200 {
        format!("{}… ({} chars)", &trimmed[..200], trimmed.len())
    } else {
        trimmed.to_string()
    }
}
