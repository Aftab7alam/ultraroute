mod auth;
mod cache;
mod config;
mod db;
mod executors;
mod provider_translators;
mod providers;
mod qoder_and_cursor;
mod registry;
mod routes;
mod safety;
mod state;
mod translator;

use config::AppConfig;
use db::Db;
use state::AppState;
use std::net::SocketAddr;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,tower_http=warn,sqlx=warn")),
        )
        .init();

    let cfg = AppConfig::from_env();
    let port = cfg.port;
    let db = match Db::connect(&cfg).await {
        Ok(d) => d,
        Err(err) => {
            tracing::error!(error = %err, "Failed to initialize database");
            std::process::exit(1);
        }
    };

    let state = match AppState::new(cfg, db) {
        Ok(s) => s,
        Err(err) => {
            tracing::error!(error = %err, "Failed to initialize application state");
            std::process::exit(1);
        }
    };

    let app = routes::build_router(state.clone());
    routes::batch_test::spawn_auto_test_scheduler(state);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!(%addr, "Ultraroute Rust backend listening");

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("failed to bind TCP listener");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("server error");
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("Shutdown signal received, exiting gracefully");
}
