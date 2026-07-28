use std::collections::HashMap;
use std::sync::Arc;
use axum::{
    extract::State,
    http::{StatusCode, header},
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
    // Build the upstream request
    let payload_json = serde_json::to_string(&upstream_req).unwrap_or_default();

    // Check circuit breaker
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

    // Build the upstream request
    let mut req_builder = state.http_client
        .post(&state.config.upstream.target_url)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        .header("User-Agent", "cli-proxy-openai-compat")
        .header("Cache-Control", "no-cache");

    if !state.config.upstream.token.is_empty() {
        req_builder = req_builder.header("Authorization", format!("Bearer {}", state.config.upstream.token));
    }

    // Forward anthropic-beta header for prompt caching support
    if let Some(ref beta) = anthropic_beta {
        req_builder = req_builder.header("anthropic-beta", beta);
    }

    let req_builder = req_builder.body(payload_json.clone());

    // Send the request
    match req_builder.send().await {
        Ok(resp) => {
            let status = resp.status();
            if !status.is_success() {
                state.circuit_breaker.record_failure().await;
                let error_text = resp.text().await.unwrap_or_default();
                tracing::error!("[handler] Upstream error: status={}, body={}", status, error_text);
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({
                        "error": {
                            "message": format!("Upstream error: {}", status),
                            "code": "upstream_error"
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

            (
                StatusCode::OK,
                Json(response),
            ).into_response()
        }
        Err(e) => {
            state.circuit_breaker.record_failure().await;
            tracing::error!("[handler] Upstream request failed: {:?}", e);
            (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": {
                        "message": format!("Upstream request failed: {}", e),
                        "code": "upstream_error"
                    }
                })),
            ).into_response()
        }
    }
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

    // Check circuit breaker
    if !circuit_breaker.can_request().await {
        return Err("Circuit breaker is open".to_string());
    }

    // Build the upstream request
    let mut req_builder = http_client
        .post(&config.upstream.target_url)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        .header("User-Agent", "cli-proxy-openai-compat")
        .header("Cache-Control", "no-cache");

    if !config.upstream.token.is_empty() {
        req_builder = req_builder.header("Authorization", format!("Bearer {}", config.upstream.token));
    }

    // Forward anthropic-beta header for prompt caching support
    if let Some(ref beta) = anthropic_beta {
        req_builder = req_builder.header("anthropic-beta", beta);
    }

    let req_builder = req_builder.body(payload_json);

    // Send the request
    let resp = req_builder.send().await.map_err(|e| format!("Upstream request failed: {}", e))?;

    let status = resp.status();
    if !status.is_success() {
        circuit_breaker.record_failure().await;
        let error_text = resp.text().await.unwrap_or_default();
        return Err(format!("Upstream error: status={}, body={}", status, error_text));
    }

    circuit_breaker.record_success().await;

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
