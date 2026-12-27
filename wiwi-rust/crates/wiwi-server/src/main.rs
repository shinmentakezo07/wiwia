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
    // Lifespan startup sequence (`wiwi/server/app.py` `lifespan`): journal
    // sweep/writability probe/TTL loop, OAuth auto-refreshers + 401 hooks,
    // version refreshers, and Cline default-model reconciliation.
    {
        let journals = state.journals.clone();
        journals.sweep_async(None).await;
        let rs = state.config.read().await.router_settings.clone();
        if rs.stream_journal_enabled {
            let dir = journals.dir().to_path_buf();
            let probe_dir = dir.clone();
            let probe = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                std::fs::create_dir_all(&probe_dir)?;
                let p = probe_dir.join(".writable");
                std::fs::write(&p, b"")?;
                std::fs::remove_file(&p)?;
                Ok(())
            })
            .await;
            match probe {
                Ok(Ok(())) => {}
                other => {
                    let msg = match other {
                        Ok(Err(e)) => e.to_string(),
                        Ok(_) => String::new(),
                        Err(e) => e.to_string(),
                    };
                    tracing::error!(
                        dir = %dir.display(),
                        error = %msg,
                        "stream_journal_dir_unwritable"
                    );
                }
            }
            journals.start((rs.stream_journal_ttl_s / 4.0).clamp(1.0, 60.0));
        }
    }
    state.start_oauth_refreshers().await;
    {
        let mut ov = wiwi_providers::opencode_version::OpencodeVersionRefresh::new();
        ov.start();
        *state.opencode_version_refresh.lock() = Some(ov);
        let mut cv = wiwi_providers::cline_version::ClineVersionRefresh::new();
        cv.start();
        *state.cline_version_refresh.lock() = Some(cv);
    }
    state.apply_stored_cline_defaults().await;
    {
        let healer_settings = state.config.read().await.healer.clone();
        let logs = state.logs.clone();
        let proxy: wiwi_server::healer::HealerLogProxy =
            std::sync::Arc::new(move |level, message| {
                let lvl = match level {
                    "debug" => wiwi_logging::events::ProxyLevel::Debug,
                    "warning" | "warn" => wiwi_logging::events::ProxyLevel::Warn,
                    "error" => wiwi_logging::events::ProxyLevel::Error,
                    _ => wiwi_logging::events::ProxyLevel::Info,
                };
                logs.log_proxy(lvl, message, "");
            });
        let healer = std::sync::Arc::new(wiwi_server::healer::HealthHealer::new(
            state.router.clone(),
            healer_settings,
            Some(proxy),
        ));
        healer.start();
        *state.health_healer.lock() = Some(healer);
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
