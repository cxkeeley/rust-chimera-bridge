use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use axum::{
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    Json,
};
use futures::FutureExt;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::{sleep, Duration};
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

/// POST /v1/messages — main proxy handler.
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
    tracing::info!(
        "[handler] POST /v1/messages — request_id={}, messages={}, tools={}, anthropic_beta={:?}",
        request_id,
        payload.messages.len(),
        payload.tools.as_ref().map(|t| t.len()).unwrap_or(0),
        anthropic_beta,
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

    // ── Create SSE channel ───────────────────────────────────────────────
    let (tx, rx) = mpsc::unbounded_channel::<String>();

    // ── Spawn streaming task with panic safety net ───────────────────────
    let state_clone = state.clone();
    tokio::spawn(async move {
        // Wrap the entire stream in catch_unwind so that any unexpected panic
        // emits error events instead of silently dropping the channel (which
        // would leave the client hanging on an incomplete stream).
        let result = AssertUnwindSafe(start_proxy_stream(
            upstream_req,
            &state_clone.config,
            &state_clone.circuit_breaker,
            state_clone.http_client,
            tx.clone(),
            tools_list,
            anthropic_beta,
        ))
        .catch_unwind()
        .await;

        if let Err(panic_err) = result {
            let msg = if let Some(s) = panic_err.downcast_ref::<&str>() {
                s.to_string()
            } else if let Some(s) = panic_err.downcast_ref::<String>() {
                s.clone()
            } else {
                "Unknown panic in stream task".to_string()
            };
            tracing::error!("[stream] PANIC: {}", msg);
            let error_events = vec![
                SseEvent::Error { message: format!("Internal error: {}", msg) },
                SseEvent::ContentBlockStop { index: 0 },
                SseEvent::MessageDelta {
                    stop_reason: "end_turn".to_string(),
                    input_tokens: 0,
                    output_tokens: 0,
                },
                SseEvent::MessageStop,
            ];
            send_events(&tx, &error_events);
        }
    });

    // ── Return raw SSE response ──────────────────────────────────────────
    let stream = UnboundedReceiverStream::new(rx)
        .map(Ok::<String, std::convert::Infallible>);
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .body(axum::body::Body::from_stream(stream))
        .unwrap()
}

/// GET / — root status.
pub async fn root_handler(State(state): State<AppState>) -> Json<Value> {
    Json(serde_json::json!({
        "status": "online",
        "bridge": "chimera-rust",
        "model": state.config.upstream.model,
    }))
}

/// GET /health — process liveness check.
pub async fn health_handler(State(state): State<AppState>) -> Json<Value> {
    Json(serde_json::json!({
        "status": "ok",
        "bridge": "chimera-rust",
        "model": state.config.upstream.model,
    }))
}

/// GET /v1/status — circuit breaker and rate limiter state.
pub async fn status_handler(State(state): State<AppState>) -> Json<Value> {
    let cb_state = state.circuit_breaker.state().await;
    let cb_failures = state.circuit_breaker.failure_count().await;
    let rl_count = state.rate_limiter.request_count().await;

    Json(serde_json::json!({
        "circuit_breaker": {
            "state": format!("{:?}", cb_state).to_lowercase(),
            "failure_count": cb_failures,
            "total_requests": state.circuit_breaker.total_requests.load(std::sync::atomic::Ordering::Relaxed),
            "total_failures": state.circuit_breaker.total_failures.load(std::sync::atomic::Ordering::Relaxed),
        },
        "rate_limiter": {
            "max_requests": state.config.rate_limit.max_requests,
            "window_seconds": state.config.rate_limit.window_seconds,
            "requests_count": rl_count,
        },
        "model": state.config.upstream.model,
        "upstream_url": state.config.upstream.target_url,
        "status": "ok",
    }))
}

/// GET /metrics — Prometheus-compatible metrics.
pub async fn metrics_handler(State(state): State<AppState>) -> String {
    let cb_state = state.circuit_breaker.state().await;
    let state_val = match cb_state {
        crate::security::circuit_breaker::CircuitState::Closed => 0.0,
        crate::security::circuit_breaker::CircuitState::Open => 1.0,
        crate::security::circuit_breaker::CircuitState::HalfOpen => 2.0,
    };

    format!(
        "# HELP bridge_requests_total Total requests processed by the bridge\n\
         # TYPE bridge_requests_total counter\n\
         bridge_requests_total {}\n\
         # HELP bridge_failures_total Total failed upstream requests\n\
         # TYPE bridge_failures_total counter\n\
         bridge_failures_total {}\n\
         # HELP bridge_circuit_breaker_state Current state of the circuit breaker\n\
         # TYPE bridge_circuit_breaker_state gauge\n\
         bridge_circuit_breaker_state{{state=\"{:?}\"}} {}\n",
        state.circuit_breaker.total_requests.load(std::sync::atomic::Ordering::Relaxed),
        state.circuit_breaker.total_failures.load(std::sync::atomic::Ordering::Relaxed),
        cb_state,
        state_val,
    )
}

// ── Streaming Logic ─────────────────────────────────────────────────────────

struct StreamConfig {
    retry_max: u32,
    retry_base_delay: Duration,
    target_url: String,
    token: String,
}

/// Start the streaming proxy: connect to upstream, translate SSE, send to client.
async fn start_proxy_stream(
    upstream_req: OpenAIRequest,
    config: &Config,
    circuit_breaker: &Arc<CircuitBreaker>,
    http_client: reqwest::Client,
    tx: mpsc::UnboundedSender<String>,
    tools_list: HashMap<String, String>,
    anthropic_beta: Option<String>,
) {
    let stream_cfg = StreamConfig {
        retry_max: config.upstream.retry_max_attempts,
        retry_base_delay: Duration::from_secs_f64(config.upstream.retry_base_delay_secs),
        target_url: config.upstream.target_url.clone(),
        token: config.upstream.token.clone(),
    };

    tracing::info!(
        "[stream] Starting proxy stream to {} with model {}",
        stream_cfg.target_url, config.upstream.model
    );

    let mut translator = SseTranslator::new(tools_list);

    // ── Step 1: Always emit message_start first ──────────────────────────
    let msg_id = Uuid::new_v4().to_string().replace('-', "");
    tracing::debug!("[stream] Message ID: msg_{}", msg_id);
    let start_event = SseEvent::MessageStart {
        id: msg_id.clone(),
        model: config.upstream.model.clone(),
    };
    if tx.send(format_sse_event(&start_event)).is_err() {
        tracing::warn!("[stream] Client disconnected before message_start");
        return;
    }

    // ── Step 2: Check circuit breaker ────────────────────────────────────
    if !circuit_breaker.can_request().await {
        tracing::warn!("[stream] Circuit breaker OPEN — rejecting request");
        let error_events = vec![
            SseEvent::Error {
                message: "Circuit Breaker OPEN. Upstream service is temporarily unreachable.".to_string(),
            },
            SseEvent::ContentBlockStop { index: 0 },
            SseEvent::MessageDelta {
                stop_reason: "end_turn".to_string(),
                input_tokens: 0,
                output_tokens: 0,
            },
            SseEvent::MessageStop,
        ];
        for event in &error_events {
            if tx.send(format_sse_event(event)).is_err() {
                return;
            }
        }
        return;
    }

    // ── Step 3: Connect to upstream with retry logic ─────────────────────
    let payload_json = match serde_json::to_string(&upstream_req) {
        Ok(j) => j,
        Err(e) => {
            tracing::error!("[stream] Failed to serialize request: {}", e);
            send_events(&tx, &finalize_with_error(&format!("Failed to serialize request: {}", e)));
            return;
        }
    };

    let mut last_error: Option<String> = None;
    let mut upstream_fatal = false;

    for attempt in 0..stream_cfg.retry_max {
        let mut request_builder = http_client
            .post(&stream_cfg.target_url)
            .header("Authorization", format!("Bearer {}", stream_cfg.token))
            .header("Content-Type", "application/json")
            .body(payload_json.clone());

        // Forward anthropic-beta header for prompt caching support
        if let Some(beta) = &anthropic_beta {
            request_builder = request_builder.header("anthropic-beta", beta);
            tracing::debug!("[stream] Forwarding anthropic-beta header: {}", beta);
        }

        match request_builder.send().await {
            Ok(resp) => {
                let status = resp.status();

                if !status.is_success() {
                    circuit_breaker.record_failure().await;

                    if status.as_u16() >= 500
                        && (status.as_u16() == 502 || status.as_u16() == 503 || status.as_u16() == 504)
                        && attempt < stream_cfg.retry_max - 1
                    {
                        let delay = compute_backoff(attempt, stream_cfg.retry_base_delay);
                        tracing::warn!(
                            "[stream] Upstream {} error, retrying in {:?} (attempt {}/{})",
                            status.as_u16(), delay, attempt + 1, stream_cfg.retry_max
                        );
                        sleep(delay).await;
                        continue;
                    }

                    let body = resp.text().await.unwrap_or_default();
                    let truncated = &body[..body.len().min(4096)];
                    tracing::error!("[stream] Upstream error {}: {}", status.as_u16(), truncated);
                    last_error = Some(format!("Upstream error {}: {}", status.as_u16(), truncated));
                    upstream_fatal = true;
                    break;
                }

                // ── Step 4: Stream the response with ping keepalive ──────
                let mut parser = SseParser::new();
                let mut stream = resp.bytes_stream();

                // Spawn a background task that sends ping keepalive events
                // every 30 seconds while the stream is active. This prevents
                // Claude Code from timing out on long-running streams where
                // the upstream is silent (e.g., deep thinking).
                let ping_tx = tx.clone();
                let ping_handle = tokio::spawn(async move {
                    let mut interval = tokio::time::interval(Duration::from_secs(30));
                    interval.tick().await; // skip first immediate tick
                    loop {
                        interval.tick().await;
                        if ping_tx.send("event: ping\ndata: {\"type\":\"ping\"}\n\n".to_string()).is_err() {
                            break; // client disconnected
                        }
                        tracing::trace!("[stream] Sent ping keepalive");
                    }
                });

                while let Some(chunk_result) = stream.next().await {
                    match chunk_result {
                        Ok(chunk) => {
                            let data_lines = parser.feed(&chunk);
                            for data_str in &data_lines {
                                if data_str == "[DONE]" {
                                    let done_events = translator.handle_done();
                                    send_events(&tx, &done_events);
                                    break;
                                }
                                match serde_json::from_str::<OpenAIStreamChunk>(data_str) {
                                    Ok(chunk_data) => {
                                        let events = translator.feed_chunk(&chunk_data);
                                        send_events(&tx, &events);
                                    }
                                    Err(e) => {
                                        tracing::debug!(
                                            "[stream] Failed to parse chunk: {} | data={}",
                                            e,
                                            &data_str[..data_str.len().min(512)]
                                        );
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            tracing::error!("[stream] Stream read error: {}", e);
                            last_error = Some(format!("Stream read error: {}", e));
                            upstream_fatal = true;
                            break;
                        }
                    }
                }

                // Stop the ping keepalive task
                ping_handle.abort();

                if !translator.data_received() {
                    circuit_breaker.record_failure().await;
                    tracing::error!("[stream] Upstream returned HTTP 200 with empty body");
                    send_events(&tx, &[SseEvent::Error {
                        message: "Upstream returned an empty response (HTTP 200). \
                                  The request may have been intercepted by a proxy or gateway.".to_string(),
                    }]);
                    upstream_fatal = true;
                } else {
                    circuit_breaker.record_success().await;
                }

                break;
            }
            Err(e) => {
                circuit_breaker.record_failure().await;
                if is_retryable_error(&e) && attempt < stream_cfg.retry_max - 1 {
                    let delay = compute_backoff(attempt, stream_cfg.retry_base_delay);
                    tracing::warn!("Connection error ({}), retrying in {:?}...", e, delay);
                    sleep(delay).await;
                    continue;
                }
                last_error = Some(format!("Connection failed: {}", e));
                upstream_fatal = true;
                break;
            }
        }
    }

    if let Some(err) = last_error {
        tracing::error!("{}", err);
        send_events(&tx, &[SseEvent::Error { message: err }]);
    }

    send_events(&tx, &translator.finalize(upstream_fatal));
}

fn send_events(tx: &mpsc::UnboundedSender<String>, events: &[SseEvent]) {
    for event in events {
        if tx.send(format_sse_event(event)).is_err() {
            break;
        }
    }
}

fn finalize_with_error(message: &str) -> Vec<SseEvent> {
    vec![
        SseEvent::Error { message: message.to_string() },
        SseEvent::ContentBlockStop { index: 0 },
        SseEvent::MessageDelta { stop_reason: "end_turn".to_string(), input_tokens: 0, output_tokens: 0 },
        SseEvent::MessageStop,
    ]
}

fn compute_backoff(attempt: u32, base_delay: Duration) -> Duration {
    let delay_ms = base_delay.as_millis() as f64;
    let exponential = delay_ms * (2u64.pow(attempt) as f64);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let jitter = 0.75 + ((now.as_nanos() as f64 * 0.0001).fract() * 0.5);
    Duration::from_millis((exponential * jitter) as u64)
}

fn is_retryable_error(err: &reqwest::Error) -> bool {
    if err.is_connect() || err.is_timeout() {
        return true;
    }
    if let Some(status) = err.status() {
        return status.as_u16() == 502 || status.as_u16() == 503 || status.as_u16() == 504;
    }
    false
}
