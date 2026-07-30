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
        "Chimera Bridge (Rust) starting — model: {}, upstream: {}",
        config.upstream.model,
        config.upstream.target_url,
    );

    // ── Load persona (always uses embedded EXPERT_PERSONA as base) ────────
    let persona = crate::persona::loader::load_persona(
        &config.persona.file,
        config.persona.load,
    );

    // ── Create and start server ──────────────────────────────────────────
    let app = server::create_app(config.clone(), persona);

    let addr = format!("{}:{}", config.server.host, config.server.port);
    tracing::info!("Listening on http://{}", addr);

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;

    Ok(())
}
