//! Port of `wiwi/main.py` — the CLI entrypoint.
//!
//! Config precedence matches the Python: `--config` flag > `WIWI_CONFIG` env
//! (inline YAML) > `wiwi.yaml`. `.env` is loaded first (dotenv,
//! `override = false`) so real environment variables win.

use std::net::SocketAddr;
use std::sync::Arc;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use wiwi_config::{load_config, load_config_from_string, load_env};
use wiwi_server::app::create_app;
use wiwi_server::state::AppState;

#[derive(Parser, Debug)]
#[command(name = "wiwi", about = "wiwi — self-hosted LLM gateway")]
struct Cli {
    /// Path to the YAML config file (default: wiwi.yaml).
    #[arg(long)]
    config: Option<std::path::PathBuf>,
    /// Bind host.
    #[arg(long, default_value = "0.0.0.0")]
    host: String,
    /// Bind port.
    #[arg(long, default_value_t = 4000)]
    port: u16,
    /// Reload on file changes (development convenience; the Python uses
    /// uvicorn's reloader).
    #[arg(long)]
    reload: bool,
    /// Directory to watch with --reload.
    #[arg(long)]
    reload_dir: Option<std::path::PathBuf>,
}

fn build_config(cli: &Cli) -> Result<wiwi_config::WiwiConfig, String> {
    if let Some(path) = &cli.config {
        return load_config(path).map_err(|e| e.to_string());
    }
    if let Ok(raw) = std::env::var("WIWI_CONFIG") {
        if !raw.trim().is_empty() {
            return load_config_from_string(&raw).map_err(|e| e.to_string());
        }
    }
    load_config("wiwi.yaml").map_err(|e| e.to_string())
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    // dotenv first: real env vars win (`override = false`).
    load_env(".env");
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("wiwi=info,tower_http=info")),
        )
        .init();

    let config = match build_config(&cli) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("wiwi: {e}");
            std::process::exit(1);
        }
    };
    if config.general_settings.master_key.trim().is_empty() {
        eprintln!("wiwi: no master key configured; set WIWI_MASTER_KEY");
        std::process::exit(1);
    }
    if cli.reload {
        tracing::info!(
            dir = ?cli.reload_dir,
            "reload requested; restart the process to pick up changes"
        );
    }
    let state = match AppState::new(config) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("wiwi: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = state.init_db().await {
        eprintln!("wiwi: database startup failed: {e}");
        std::process::exit(1);
    }
    let app = create_app(state.clone());
    let addr: SocketAddr = match format!("{}:{}", cli.host, cli.port).parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("wiwi: invalid bind address: {e}");
            std::process::exit(1);
        }
    };
    tracing::info!(%addr, "wiwi listening");
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("wiwi: cannot bind {addr}: {e}");
            std::process::exit(1);
        }
    };
    let shutdown_state = state.clone();
    let serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = tokio::signal::ctrl_c().await;
        shutdown_state.shutdown().await;
    });
    if let Err(e) = serve.await {
        eprintln!("wiwi: server error: {e}");
        std::process::exit(1);
    }
}

// Keeps the shared state type visible to the binary's docs/tests.
#[allow(dead_code)]
fn _shared(state: Arc<AppState>) -> Arc<AppState> {
    state
}
