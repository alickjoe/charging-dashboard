//! AI DB Query backend (Rust port of the FastAPI service).

mod app;
mod config;
mod error;
mod json;
mod pg;
mod routes;
mod services;
mod store;
mod tunnel;
mod util;
mod validate;

use clap::Parser;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(name = "aidbquery-backend", version, about = "AI DB Query backend service")]
struct Cli {
    #[arg(long, default_value = "0.0.0.0")]
    host: String,
    #[arg(long, default_value_t = 8000)]
    port: u16,
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(windows)]
    let term = async {
        if let Ok(mut s) = tokio::signal::windows::ctrl_break() {
            s.recv().await;
        }
    };
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with_target(false)
        .init();
    let _ = rustls::crypto::ring::default_provider().install_default();

    store::init_db().await?;
    let state = app::AppState::new();
    let rows: Vec<store::Row> = store::connections::list_all()
        .await?
        .into_iter()
        .map(store::connections::decrypt_password)
        .collect();
    state.pools.create_from_rows(rows).await;

    let listener = tokio::net::TcpListener::bind((cli.host.as_str(), cli.port)).await?;
    tracing::info!("Uvicorn-compatible server running on http://{}:{}", cli.host, cli.port);
    axum::serve(listener, app::router(state.clone()))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    state.shutdown().await;
    Ok(())
}
