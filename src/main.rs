mod config;
mod models;
mod persona;
mod proxy;
mod security;
mod server;
mod sse;
mod translate;

use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter, Layer};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // ── Load configuration ───────────────────────────────────────────────
    let config = Arc::new(config::Config::from_env()?);

    // ── Initialize logging ───────────────────────────────────────────────
    let log_level = config.logging.level.to_uppercase();
    let env_filter = || -> EnvFilter {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&log_level))
    };

    // Layer 1: JSON tracing to stdout (always)
    let stdout_layer = tracing_subscriber::fmt::layer()
        .json()
        .with_target(true)
        .with_thread_ids(false)
        .with_file(false)
        .with_line_number(false)
        .with_ansi(false)
        .with_filter(env_filter());

    // Layer 2: JSON tracing to file (only if BRIDGE_LOG_DIR is set and BRIDGE_LOG_ENABLED != false)
    let log_enabled = std::env::var("BRIDGE_LOG_ENABLED")
        .map(|v| v == "true" || v == "1" || v == "yes")
        .unwrap_or(true);
    let log_dir = &config.logging.log_dir;
    let registry = tracing_subscriber::registry().with(stdout_layer);

    if !log_dir.is_empty() && log_enabled {
        let dir = PathBuf::from(log_dir);
        let _ = fs::create_dir_all(&dir);
        let date = chrono::Local::now().format("%Y-%m-%d");
        let path = dir.join(format!("chimera-bridge-{}.jsonl", date));
        match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => {
                // Use eprintln here because tracing isn't initialized yet
                eprintln!("[logging] JSON log file: {}", path.display());
                let file_layer = tracing_subscriber::fmt::layer()
                    .json()
                    .with_target(true)
                    .with_ansi(false)
                    .with_writer(file)
                    .with_filter(env_filter());
                registry.with(file_layer).init();
            }
            Err(e) => {
                eprintln!(
                    "[logging] WARN: failed to open log file {}: {}",
                    path.display(),
                    e
                );
                registry.init();
            }
        }
    } else {
        registry.init();
    }

    tracing::info!(
        "Chimera Bridge (Rust) starting — model: {}, upstream: {}",
        config.upstream.model,
        config.upstream.target_url,
    );

    // ── Start log file cleaner (runs on startup + every hour) ────────────
    let max_log_files = config.logging.max_log_files;
    if !log_dir.is_empty() && log_enabled && max_log_files > 0 {
        let log_dir = log_dir.clone();
        tokio::spawn(async move {
            let dir = PathBuf::from(&log_dir);
            // Run once on startup
            clean_log_files(&dir, max_log_files);
            // Then periodically every hour
            loop {
                sleep(Duration::from_secs(3600)).await;
                clean_log_files(&dir, max_log_files);
            }
        });
    }

    // ── Load persona (always uses embedded EXPERT_PERSONA as base) ────────
    let persona = crate::persona::loader::load_persona(&config.persona.file, config.persona.load);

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

/// Cleans old JSONL log files, keeping only the most recent `max_files`.
/// Runs on startup and every hour. Only targets `chimera-bridge-*.jsonl` files.
fn clean_log_files(dir: &PathBuf, max_files: usize) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    let mut files: Vec<(PathBuf, std::time::SystemTime)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_type().map(|t| t.is_file()).unwrap_or(false)
                && e.file_name().to_string_lossy().starts_with("chimera-bridge-")
                && e.file_name().to_string_lossy().ends_with(".jsonl")
        })
        .filter_map(|e| {
            let path = e.path();
            let modified = e.metadata().ok()?.modified().ok()?;
            Some((path, modified))
        })
        .collect();

    if files.len() <= max_files {
        return;
    }

    // Sort oldest first
    files.sort_by(|a, b| a.1.cmp(&b.1));

    let to_delete = files.len() - max_files;
    for (path, _) in files.iter().take(to_delete) {
        if let Err(e) = fs::remove_file(path) {
            eprintln!("[logging] WARN: failed to remove old log file {}: {}", path.display(), e);
        } else {
            eprintln!("[logging] Removed old log file: {}", path.display());
        }
    }
}
