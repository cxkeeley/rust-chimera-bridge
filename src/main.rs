mod config;
mod models;
mod persona;
mod proxy;
mod security;
mod server;
mod sse;
mod translate;

use std::sync::Arc;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // ── Load configuration ───────────────────────────────────────────────
    let config = Arc::new(config::Config::from_env()?);

    // ── Initialize logging ───────────────────────────────────────────────
    let log_level = config.logging.level.to_uppercase();
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new(&log_level)))
        .with_target(true)
        .with_thread_ids(false)
        .with_file(false)
        .with_line_number(false)
        .init();

    tracing::info!(
        "Chimera Bridge (Rust) v{} starting — model: {}, upstream: {}",
        env!("CARGO_PKG_VERSION"),
        config.upstream.model,
        config.upstream.target_url,
    );

    // ── Load persona (always uses embedded EXPERT_PERSONA as base) ────────
    let persona = crate::persona::loader::load_persona(
        &config.persona.file,
        config.persona.load,
    );

    // ── Create and start server with graceful shutdown ───────────────────
    let app = server::create_app(config.clone(), persona);

    let addr = format!("{}:{}", config.server.host, config.server.port);
    tracing::info!("Listening on http://{}", addr);

    let listener = tokio::net::TcpListener::bind(&addr).await?;

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    tracing::info!("Server shut down gracefully");
    Ok(())
}

/// Wait for SIGINT (Ctrl+C) or SIGTERM (Docker stop) to trigger graceful shutdown.
/// In-flight streaming requests are allowed to complete before the server exits.
async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("Failed to register SIGTERM handler");

    tokio::select! {
        _ = ctrl_c => {
            tracing::info!("SIGINT received — shutting down gracefully");
        }
        _ = term.recv() => {
            tracing::info!("SIGTERM received — shutting down gracefully");
        }
    }
}
