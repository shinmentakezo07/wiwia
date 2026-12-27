//! Port of `wiwi/main.py` — the CLI entrypoint.
//!
//! Config precedence matches the Python: `--config` flag > `WIWI_CONFIG` env
//! (inline YAML) > `wiwi.yaml`. `.env` is loaded first (dotenv,
//! `override = false`) so real environment variables win.

use std::future::IntoFuture;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use wiwi_config::{load_config, load_config_from_string, load_env};
use wiwi_server::app::create_app;
use wiwi_server::state::AppState;

#[derive(Parser, Debug)]
#[command(name = "wiwi", about = "wiwi — unified LLM gateway proxy")]
struct Cli {
    /// Path to the YAML config file (default: wiwi.yaml).
    #[arg(short = 'c', long)]
    config: Option<PathBuf>,
    /// Bind host (default: wiwi_settings.host from config).
    #[arg(long)]
    host: Option<String>,
    /// Bind port (default: PORT env var if valid, else wiwi_settings.port).
    #[arg(long)]
    port: Option<u16>,
    /// Auto-reload on code changes (dev mode: restarts a supervised child on *.py changes).
    #[arg(long)]
    reload: bool,
    /// Directory to watch for reload (default: wiwi/); may be repeated for multiple dirs.
    #[arg(long = "reload-dir", value_name = "DIR")]
    reload_dirs: Vec<PathBuf>,
    /// Internal flag for a child process spawned by the --reload supervisor.
    #[arg(long = "__supervised", hide = true)]
    supervised: bool,
}

/// Python `int(raw.strip())` semantics for `_platform_port`: optional sign,
/// ASCII digits with single underscores between digits, range-checked by caller.
fn parse_py_int_literal(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (neg, digits) = match s.as_bytes()[0] {
        b'+' => (false, &s[1..]),
        b'-' => (true, &s[1..]),
        _ => (false, s),
    };
    if digits.is_empty() {
        return None;
    }
    let b = digits.as_bytes();
    if b[0] == b'_' || b[b.len() - 1] == b'_' || digits.contains("__") {
        return None;
    }
    if !b.iter().all(|c| c.is_ascii_digit() || *c == b'_') {
        return None;
    }
    let clean: String = digits.chars().filter(|c| *c != '_').collect();
    clean.parse::<i64>().ok().map(|v| if neg { -v } else { v })
}

/// Port of `_platform_port()` (`wiwi/main.py`): `PORT` env honored when a valid
/// TCP port in `0 < port < 65536`; None when unset, empty, or non-numeric.
fn platform_port_from(raw: Option<&str>) -> Option<u16> {
    let raw = raw?;
    if raw.is_empty() {
        return None;
    }
    let port = parse_py_int_literal(raw)?;
    if port > 0 && port < 65536 {
        Some(port as u16)
    } else {
        None
    }
}

/// Python CLI precedence: `--host` > `wiwi_settings.host` and
/// `--port` > `PORT` env (`_platform_port`) > `wiwi_settings.port`.
fn resolve_host_port(
    cli_host: Option<&str>,
    cli_port: Option<u16>,
    cfg_host: &str,
    cfg_port: i64,
    env_port: Option<&str>,
) -> (String, u16) {
    let host = cli_host
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cfg_host.to_string());
    let cfg_port_u16 = u16::try_from(cfg_port).unwrap_or(4000);
    let port = cli_port
        .filter(|p| *p > 0)
        .or_else(|| platform_port_from(env_port))
        .unwrap_or(cfg_port_u16);
    (host, port)
}

fn snapshot_py_files(dirs: &[PathBuf]) -> std::collections::BTreeMap<PathBuf, (SystemTime, u64)> {
    fn walk(dir: &Path, out: &mut std::collections::BTreeMap<PathBuf, (SystemTime, u64)>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let name = entry.file_name();
            if name.to_string_lossy() == "__pycache__" {
                continue;
            }
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|e| e == "py") {
                if let Ok(md) = std::fs::metadata(&p) {
                    let mtime = md.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    out.insert(p, (mtime, md.len()));
                }
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    for d in dirs {
        walk(d, &mut out);
    }
    out
}

/// uvicorn `StatReload`-style process supervisor: runs the binary in a child
/// process and restarts it when watched `*.py` files change or the child exits.
async fn run_reload_supervisor(
    cli: &Cli,
    host: &str,
    port: u16,
    config_path_for_child: Option<PathBuf>,
) -> std::process::ExitCode {
    let reload_dirs = if cli.reload_dirs.is_empty() {
        vec![PathBuf::from("wiwi")]
    } else {
        cli.reload_dirs.clone()
    };
    println!(
        "wiwi dev mode (reload) listening on http://{host}:{port} watching: {}",
        reload_dirs
            .iter()
            .map(|d| d.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("wiwi: cannot resolve current executable: {e}");
            return std::process::ExitCode::from(1);
        }
    };
    let spawn_child = || -> std::io::Result<tokio::process::Child> {
        let mut cmd = tokio::process::Command::new(&exe);
        cmd.arg("--__supervised");
        if let Some(p) = &config_path_for_child {
            cmd.arg("--config").arg(p);
        }
        cmd.arg("--host")
            .arg(host)
            .arg("--port")
            .arg(port.to_string());
        cmd.stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true);
        cmd.spawn()
    };
    let mut child = match spawn_child() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("wiwi: failed to start reloader child: {e}");
            return std::process::ExitCode::from(1);
        }
    };
    let mut snap = snapshot_py_files(&reload_dirs);
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return std::process::ExitCode::SUCCESS;
            }
            status = child.wait() => {
                match status {
                    Ok(st) if !st.success() => {
                        eprintln!("wiwi: child exited with {st}; waiting for file changes to restart");
                    }
                    _ => {
                        eprintln!("wiwi: child exited; waiting for file changes to restart");
                    }
                }
                loop {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => return std::process::ExitCode::SUCCESS,
                        _ = tick.tick() => {
                            let next = snapshot_py_files(&reload_dirs);
                            if next != snap {
                                snap = next;
                                child = match spawn_child() {
                                    Ok(c) => c,
                                    Err(e) => {
                                        eprintln!("wiwi: failed to restart child: {e}");
                                        continue;
                                    }
                                };
                                break;
                            }
                        }
                    }
                }
            }
            _ = tick.tick() => {
                let next = snapshot_py_files(&reload_dirs);
                if next != snap {
                    snap = next;
                    tracing::info!("file change detected; restarting server");
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    child = match spawn_child() {
                        Ok(c) => c,
                        Err(e) => {
                            eprintln!("wiwi: failed to restart child: {e}");
                            return std::process::ExitCode::from(1);
                        }
                    };
                }
            }
        }
    }
}

fn inline_config(raw: &str) -> Result<Option<wiwi_config::WiwiConfig>, String> {
    // Python `if config_yaml:` — any non-empty string is truthy (including
    // whitespace-only, which yaml.safe_load parses to None -> {} defaults).
    if raw.is_empty() {
        Ok(None)
    } else {
        load_config_from_string(raw)
            .map(Some)
            .map_err(|e| e.to_string())
    }
}

fn build_config(cli: &Cli) -> Result<wiwi_config::WiwiConfig, String> {
    if let Some(path) = &cli.config {
        return load_config(path).map_err(|e| e.to_string());
    }
    if let Ok(raw) = std::env::var("WIWI_CONFIG") {
        if let Some(cfg) = inline_config(&raw)? {
            return Ok(cfg);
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
    let (host, port) = resolve_host_port(
        cli.host.as_deref(),
        cli.port,
        &config.wiwi_settings.host,
        config.wiwi_settings.port,
        std::env::var("PORT").ok().as_deref(),
    );
    if cli.reload && !cli.supervised {
        // Absolute config path so a child restart resolves the same file
        // (`wiwi/main.py` publishes `WIWI_CONFIG_PATH` for the same reason).
        let cfg_abs = cli.config.as_ref().map(|p| {
            if p.is_absolute() {
                p.clone()
            } else {
                std::env::current_dir()
                    .map(|d| d.join(p))
                    .unwrap_or_else(|_| p.clone())
            }
        });
        std::process::exit(
            match run_reload_supervisor(&cli, &host, port, cfg_abs).await {
                std::process::ExitCode::SUCCESS => 0,
                _ => 1,
            },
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
    let listener = match tokio::net::TcpListener::bind((host.as_str(), port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("wiwi: cannot bind {host}:{port}: {e}");
            std::process::exit(1);
        }
    };
    let addr: SocketAddr = listener
        .local_addr()
        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], port)));
    println!(
        "wiwi listening on http://{host}:{port} ({} deployments, {} providers)",
        state.config.read().await.model_list.len(),
        state.config.read().await.providers.len()
    );
    tracing::info!(%addr, "wiwi listening");
    let shutdown_state = state.clone();
    let (drain_start_tx, drain_start_rx) = tokio::sync::oneshot::channel::<()>();
    let serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        #[cfg(unix)]
        let sigterm = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut sig) => {
                    sig.recv().await;
                }
                Err(_) => std::future::pending::<()>().await,
            }
        };
        #[cfg(not(unix))]
        let sigterm = std::future::pending::<()>();
        tokio::select! {
            _ = ctrl_c => {}
            _ = sigterm => {}
        }
        shutdown_state.shutdown().await;
        let _ = drain_start_tx.send(());
    })
    .into_future();
    // Python uvicorn `timeout_graceful_shutdown=5`: once shutdown begins,
    // in-flight connections (e.g. unbounded SSE streams) have at most 5s to
    // drain before the server future is dropped and the process exits.
    tokio::pin!(serve);
    let drain_deadline = async move {
        let _ = drain_start_rx.await;
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    };
    tokio::pin!(drain_deadline);
    let result = tokio::select! {
        r = &mut serve => r,
        _ = &mut drain_deadline => Ok(()),
    };
    if let Err(e) = result {
        eprintln!("wiwi: server error: {e}");
        std::process::exit(1);
    }
}

// Keeps the shared state type visible to the binary's docs/tests.
#[allow(dead_code)]
fn _shared(state: Arc<AppState>) -> Arc<AppState> {
    state
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn whitespace_only_wiwi_config_loads_defaults_like_python() {
        assert!(inline_config("").unwrap().is_none());
        let cfg = inline_config("   \n  ").unwrap().expect("truthy string");
        assert!(cfg.model_list.is_empty());
    }

    #[test]
    fn platform_port_matches_python_rules() {
        assert_eq!(platform_port_from(Some("8080")), Some(8080));
        assert_eq!(platform_port_from(Some(" 9090 ")), Some(9090));
        assert_eq!(platform_port_from(Some("+443")), Some(443));
        assert_eq!(platform_port_from(Some("1_024")), Some(1024));
        for bad in [
            None,
            Some(""),
            Some("   "),
            Some("0"),
            Some("-1"),
            Some("65536"),
            Some("70000"),
            Some("abc"),
            Some("80.5"),
            Some("_80"),
            Some("80_"),
            Some("8__0"),
            Some("0x10"),
        ] {
            assert_eq!(platform_port_from(bad), None, "input {bad:?}");
        }
    }

    #[test]
    fn host_port_precedence_flag_then_env_then_config() {
        let cfg_host = "127.0.0.1";
        let cfg_port = 4321;
        assert_eq!(
            resolve_host_port(None, None, cfg_host, cfg_port, None),
            ("127.0.0.1".to_string(), 4321)
        );
        assert_eq!(
            resolve_host_port(None, None, cfg_host, cfg_port, Some("8080")),
            ("127.0.0.1".to_string(), 8080)
        );
        assert_eq!(
            resolve_host_port(
                Some("0.0.0.0"),
                Some(1234),
                cfg_host,
                cfg_port,
                Some("8080")
            ),
            ("0.0.0.0".to_string(), 1234)
        );
        // Empty --host string is falsy in Python `args.host or config.wiwi_settings.host`.
        assert_eq!(
            resolve_host_port(Some(""), Some(0), cfg_host, cfg_port, Some("bad")),
            ("127.0.0.1".to_string(), 4321)
        );
    }

    #[test]
    fn cli_accepts_short_c_repeated_reload_dirs_and_optional_host_port() {
        let cli = Cli::try_parse_from([
            "wiwi",
            "-c",
            "custom.yaml",
            "--reload",
            "--reload-dir",
            "a",
            "--reload-dir",
            "b",
        ])
        .unwrap();
        assert_eq!(cli.config, Some(PathBuf::from("custom.yaml")));
        assert!(cli.reload);
        assert_eq!(
            cli.reload_dirs,
            vec![PathBuf::from("a"), PathBuf::from("b")]
        );
        assert_eq!(cli.host, None);
        assert_eq!(cli.port, None);
        Cli::command().debug_assert();
    }
}
