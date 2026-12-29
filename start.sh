#!/usr/bin/env bash
# start.sh — install web deps, then run the chosen backend AND the Vite dev
# server together with interleaved, prefixed logs. Ctrl-C stops both.
#
# Backend selection: WIWI_BACKEND=python|rust (aliases: py|rs; default python).
#   python — wiwi/, FastAPI (python3 -m wiwi.main)
#   rust   — wiwi-rust/, axum (cargo build; binary from the persisted cargo cache — see section 5)
# Both read the same wiwi.yaml and the same env contract, so only the process
# that answers changes. Set it in .env (loaded by docker compose) or export it
# before running this script.
#
# The Python backend ALWAYS runs this checkout's code: PYTHONPATH pins the repo
# first, so a stale site-packages install or an editable install pointing at a
# different checkout can never shadow it (that failure mode surfaced as
# "unsupported provider type 'opencode'" with new code in the tree).
# Frontend uses npm, matching web/package-lock.json.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
cd "$SCRIPT_DIR"

# No positional arguments: use WIWI_BACKEND to choose the backend. A stray
# `go`/`py` arg would otherwise start Python silently while the caller believes
# they chose something.
if [ "$#" -ge 1 ]; then
    echo "ERROR: start.sh takes no arguments; set WIWI_BACKEND=python|rust instead." >&2
    exit 1
fi

# Read one KEY=value out of a dotenv file. Needed because the backends load
# .env themselves, but the backend CHOICE is consumed here — by the shell, before
# either process exists — so without this a `WIWI_BACKEND=rust` in .env was
# silently ignored and Python started. Quotes and a trailing inline comment are
# stripped; a missing file or key yields an empty string.
read_env_backend() {
    local file="$1" line
    [ -r "$file" ] || return 0
    line="$(grep -m1 -E '^[[:space:]]*(export[[:space:]]+)?WIWI_BACKEND[[:space:]]*=' "$file" || true)"
    [ -n "$line" ] || return 0
    line="${line#*=}"              # drop KEY=
    line="${line%%#*}"             # drop an inline " # comment"
    line="${line//\"/}"            # strip double quotes
    line="${line//\'/}"            # strip single quotes
    line="${line//[[:space:]]/}"   # strip all whitespace
    printf '%s' "$line"
}

# Real environment wins over .env, matching the backends' dotenv
# `override = false`. BACKEND_SOURCE only feeds the one-line echo below.
BACKEND_SOURCE="the environment (WIWI_BACKEND)"
if [ -z "${WIWI_BACKEND:-}" ]; then
    WIWI_BACKEND="$(read_env_backend "$SCRIPT_DIR/.env")"
    if [ -n "$WIWI_BACKEND" ]; then
        BACKEND_SOURCE="$SCRIPT_DIR/.env"
    else
        BACKEND_SOURCE="the default (nothing set)"
    fi
fi

BACKEND="${WIWI_BACKEND:-python}"
BACKEND="$(printf '%s' "$BACKEND" | tr '[:upper:]' '[:lower:]' | tr -d '[:space:]')"
case "$BACKEND" in
    ""|python|py) BACKEND="python" ;;
    rust|rs)      BACKEND="rust" ;;
    *)
        echo "ERROR: WIWI_BACKEND='${WIWI_BACKEND}' is not a known backend (use python or rust)." >&2
        exit 1
        ;;
esac
echo "==> Backend: ${BACKEND} (from ${BACKEND_SOURCE})"

PROXY_PORT="${WIWI_PORT:-4000}"
WEB_PORT="${WIWI_WEB_PORT:-5173}"
WEB_DIR="$SCRIPT_DIR/web"
# Ambient python3 has the runtime deps (never .venv/bin/python — see AGENTS.md).
PYBIN="${WIWI_PYTHON:-python3}"
# Explicit escape hatch only: path to a `wiwi` binary. Unset by default so
# the repo-pinned `python3 -m wiwi.main` below is always used.
WIWI_BIN="${WIWI_BIN:-}"
export PYTHONPATH="$SCRIPT_DIR${PYTHONPATH:+:$PYTHONPATH}"
RELOAD="${WIWI_RELOAD:-1}"          # set WIWI_RELOAD=0 to disable backend reload
RELOAD_DIRS="${WIWI_RELOAD_DIRS:-wiwi}"  # comma-separated, e.g. "wiwi,tests"

# --- node/npm resolution -----------------------------------------------------
#
# Do not trust the ambient `npm`: on this Studio image /settings/.noderc wraps
# node/npm in lazy shell functions that call nvm.sh, and nvm.sh hard-refuses to
# load while `npm_config_prefix` is exported (it is, inherited from the conda
# nvm install and/or an npx-launched parent). The result is a bare
# `nvm is not compatible with the "npm_config_prefix"` error and no install.
# `npm_config_local_prefix` is poison too: it names the project that spawned
# the shell (e.g. .../trails), so npm would run against the wrong root.
#
# Scrub those, then resolve a real binary with `type -P` (which ignores shell
# functions) so every invocation below bypasses the nvm shim entirely.
unset npm_config_prefix NPM_CONFIG_PREFIX
unset npm_config_local_prefix NPM_CONFIG_LOCAL_PREFIX
unset npm_config_global_prefix NPM_CONFIG_GLOBAL_PREFIX
unset npm_config_globalconfig NPM_CONFIG_GLOBALCONFIG
unset npm_config_node_gyp NPM_CONFIG_NODE_GYP
unset npm_execpath npm_node_execpath npm_lifecycle_event npm_lifecycle_script
unset npm_command npm_package_json

NPM_BIN="$(type -P npm 2>/dev/null || true)"
if [ -z "$NPM_BIN" ]; then
    # npm is not on PATH (nvm was never activated for this shell): take the
    # newest nvm-managed install directly instead of sourcing nvm.sh.
    for cand in "${NVM_DIR:-$HOME/.nvm}"/versions/node/*/bin/npm; do
        [ -x "$cand" ] && NPM_BIN="$cand"
    done
fi
if [ -z "$NPM_BIN" ]; then
    echo "ERROR: npm not found on PATH (or under \${NVM_DIR:-~/.nvm}/versions/node/*/bin)." >&2
    echo "       Install Node 20+ (nvm install 22) or put npm on PATH and retry." >&2
    exit 1
fi
# Put the matching node next to the chosen npm first, so npm lifecycle scripts
# and the Vite shebang (#!/usr/bin/env node) resolve to the same install.
export PATH="$(dirname "$NPM_BIN"):$PATH"

# --- helpers ----------------------------------------------------------------

kill_port() {
    local port="$1" pids=""
    # Find PIDs of the processes actually LISTENING on $port. Only listeners
    # are freed — never match an arbitrary command line, or `pgrep -f 4000`
    # would kill an unrelated shell that merely mentions the port.
    # mawk doesn't support match($0, /re/, arr) — use RSTART/RLENGTH instead.
    pids="$(ss -tlnp 2>/dev/null | awk -v p=":$port " '
        $0 ~ p {
            if (match($0, /pid=[0-9]+/)) {
                print substr($0, RSTART+4, RLENGTH-4)
            }
        }' | sort -u || true)"
    if [ -z "$pids" ] && command -v lsof >/dev/null 2>&1; then
        # Fallback for hosts without ss: lsof reports listeners only (-sTCP:LISTEN).
        pids="$(lsof -tiTCP:"$port" -sTCP:LISTEN 2>/dev/null | sort -u || true)"
    fi
    if [ -z "$pids" ] && command -v fuser >/dev/null 2>&1; then
        pids="$(fuser -n tcp "$port" 2>/dev/null | tr ' ' '\n' | grep -E '^[0-9]+$' | sort -u || true)"
    fi
    if [ -n "$pids" ]; then
        echo "    killing pid(s): $(echo "$pids" | tr '\n' ' ')"
        # shellcheck disable=SC2086
        kill $pids 2>/dev/null || true
        sleep 1
        local survivors=""
        for p in $pids; do
            kill -0 "$p" 2>/dev/null && survivors="$survivors $p"
        done
        if [ -n "$survivors" ]; then
            echo "    force-killing survivors:$survivors"
            # shellcheck disable=SC2086
            kill -9 $survivors 2>/dev/null || true
            sleep 1
        fi
    fi
}

# Prefix every line from stdin with a label. Use sed for mawk compatibility
# and line-buffered output. The explicit fflush is for awk; sed is
# line-buffered by default on pipes.
prefixed() {
    local label="$1"
    sed -u "s/^/${label} | /"
}

# --- cleanup on exit --------------------------------------------------------

BACKEND_PID=""
WEB_PID=""

cleanup() {
    echo ""
    echo "==> Shutting down ..."
    for pid in "$BACKEND_PID" "$WEB_PID"; do
        [ -n "$pid" ] && kill "$pid" 2>/dev/null || true
    done
    sleep 2
    for pid in "$BACKEND_PID" "$WEB_PID"; do
        [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null && kill -9 "$pid" 2>/dev/null || true
    done
}
trap cleanup EXIT INT TERM

# --- 1. install web deps (npm) -------------------------------------------------

# `npm ci` is the frozen-lockfile install: it installs strictly from
# web/package-lock.json and fails if package.json has drifted, which is
# exactly what `bun install --frozen-lockfile` used to do here.
#
# Lightning Studio restarts wipe `node_modules` (a documented persistence
# exclusion), so a fresh boot must reinstall. Repeated runs in the same
# session skip it: npm ci stamps node_modules/.package-lock.json, so the
# install is only redone when node_modules is missing or the lockfile moved.
if [ ! -f "$WEB_DIR/node_modules/.package-lock.json" ] \
   || [ "$WEB_DIR/package-lock.json" -nt "$WEB_DIR/node_modules/.package-lock.json" ]; then
    echo "==> Installing web dependencies (npm) in $WEB_DIR ..."
    (cd "$WEB_DIR" && "$NPM_BIN" ci)
else
    echo "==> Web dependencies up to date — skipping npm ci"
fi
DEV_CMD=("$NPM_BIN" run dev -- --port "$WEB_PORT")

# --- 2. free up the ports ----------------------------------------------------

echo "==> Freeing port $PROXY_PORT (backend) ..."
kill_port "$PROXY_PORT"

echo "==> Freeing port $WEB_PORT (web) ..."
kill_port "$WEB_PORT"

# --- 3. backend preflight ----------------------------------------------------

if [ "$BACKEND" = "python" ]; then
    # Verify the backend resolves to THIS checkout (see the header).
    echo "==> Verifying Python backend code ..."
    WIWI_SRC="$("$PYBIN" -c 'import wiwi, os; print(os.path.realpath(wiwi.__file__))')"
    WIWI_WANT="$(realpath "$SCRIPT_DIR/wiwi/__init__.py" 2>/dev/null || "$PYBIN" -c 'import os; print(os.path.realpath("wiwi/__init__.py"))')"
    if [ -z "$WIWI_SRC" ] || [ "$WIWI_SRC" != "$WIWI_WANT" ]; then
        echo "ERROR: 'import wiwi' resolves to '${WIWI_SRC:-<failed>}' instead of this checkout:"
        echo "       $WIWI_WANT"
        echo "Install deps into ambient python3 (uv pip install -e '.[dev]') and retry."
        exit 1
    fi
    echo "    backend code: $WIWI_SRC"
else
    # Rust: the binary is built from this checkout's wiwi-rust/ workspace, so
    # the "stale install" failure mode above cannot occur. Just require cargo.
    if ! command -v cargo >/dev/null 2>&1; then
        echo "ERROR: WIWI_BACKEND=rust needs cargo on PATH (rustup: https://rustup.rs)." >&2
        exit 1
    fi
    # Platform cargo wrappers may require a user systemd manager for cgroup
    # scopes and exit 2 even on `--version` inside containers. Prefer a working
    # wrapper, else fall back to rustup's real cargo so the build can proceed.
    CARGO_BIN="$(type -P cargo 2>/dev/null || true)"
    if [ -z "$CARGO_BIN" ] || ! "$CARGO_BIN" --version >/dev/null 2>&1; then
        if [ -x "$HOME/.cargo/bin/cargo" ] && "$HOME/.cargo/bin/cargo" --version >/dev/null 2>&1; then
            CARGO_BIN="$HOME/.cargo/bin/cargo"
        else
            echo "ERROR: no working cargo found (PATH and \$HOME/.cargo/bin/cargo both failed)." >&2
            exit 1
        fi
    fi
    echo "==> Verifying Rust toolchain ..."
    echo "    cargo: $("$CARGO_BIN" --version) [$CARGO_BIN]"
fi

# --- 4. redis for the response cache --------------------------------------
# Start a Redis container and point the gateway at it so the exact-match
# response cache is Redis-backed by default (survives restarts, shared across
# replicas). This uses a dedicated published-port container — NOT the compose
# `redis` service — because start.sh runs the backend on the host, and the
# compose service publishes no host port (it is only reachable over the
# compose network from the containerized wiwi).
#
# Redis is advisory for wiwi: if it is unreachable the cache degrades to a
# permanent miss and requests still succeed. So this section never fails the
# start — a missing docker daemon, a refused connection, or an image pull
# problem just logs a warning and lets the backend use the in-memory cache.
# Opt out with WIWI_DISABLE_REDIS=1 (e.g. to reuse an existing Redis).
REDIS_PORT="${WIWI_REDIS_PORT:-6379}"
REDIS_CONTAINER="wiwi-redis"

ensure_redis() {
    # Bring up $REDIS_CONTAINER and confirm it answers PING. Reuses a
    # container that already exists so repeated `./start.sh` runs are cheap.
    if docker ps -a --format '{{.Names}}' 2>/dev/null | grep -qx "$REDIS_CONTAINER"; then
        docker start "$REDIS_CONTAINER" >/dev/null 2>&1 || true
    else
        docker run -d --name "$REDIS_CONTAINER" --restart unless-stopped \
            -p "127.0.0.1:${REDIS_PORT}:6379" redis:7-alpine \
            redis-server --appendonly no --maxmemory 256mb \
            --maxmemory-policy allkeys-lru >/dev/null 2>&1 || return 1
    fi
    # Bounded readiness wait (~10s): PING inside the container proves the
    # server is up without depending on the host port being bindable yet.
    for _ in $(seq 1 20); do
        docker exec "$REDIS_CONTAINER" redis-cli ping >/dev/null 2>&1 && return 0
        sleep 0.5
    done
    return 1
}

if [ "${WIWI_DISABLE_REDIS:-0}" = "1" ]; then
    echo "==> Redis disabled (WIWI_DISABLE_REDIS=1); backend uses the in-memory cache"
elif ! command -v docker >/dev/null 2>&1; then
    echo "==> docker not found; backend uses the in-memory response cache" >&2
else
    echo "==> Starting Redis in Docker (host port $REDIS_PORT) ..."
    if ensure_redis; then
        # Exported before the backend launches. Both backends read REDIS_URL
        # (Python via general_settings.redis_url, Rust in its config layer).
        export REDIS_URL="redis://127.0.0.1:${REDIS_PORT}/0"
        echo "    redis ready; REDIS_URL=$REDIS_URL"
    else
        echo "    WARN: redis not reachable; backend falls back to the in-memory cache" >&2
    fi
fi

# --- 5. launch the backend ---------------------------------------------------
# Use process substitution (> >(...)) for prefixing so $! captures the real
# process PID, not the pipeline subshell. This makes liveness checks and
# cleanup work on the actual server process.

echo "==> Starting wiwi backend (${BACKEND}) on :$PROXY_PORT ..."
CMD_ARGS=(--config "$SCRIPT_DIR/wiwi.yaml" --port "$PROXY_PORT")
if [ "$RELOAD" = "1" ] && [ "$BACKEND" = "python" ]; then
    # Only Python has a file watcher (uvicorn). The Rust CLI accepts --reload
    # as a no-op log line and takes a SINGLE --reload-dir, so passing a
    # comma-separated list to it would make clap reject the duplicate flag.
    CMD_ARGS+=(--reload)
    IFS=',' read -ra DIRS <<< "$RELOAD_DIRS"
    for d in "${DIRS[@]}"; do
        CMD_ARGS+=(--reload-dir "$d")
    done
fi
if [ "$BACKEND" = "rust" ]; then
    # Build the debug binary once, then run it. Same --config/--port flag shape
    # as the Python CLI; `cargo run` would add its own noise, so run the binary
    # directly and keep the prefixed log stream.
    #
    # Where the build cache lives is machine-specific and intentionally not
    # tracked in the repo: on this Studio the untracked global
    # ~/.cargo/config.toml redirects builds to ~/.cache/cargo-target/_shared
    # (Lightning restarts wipe every directory named `target`), anywhere else
    # cargo uses the default ./target. Ask cargo where the binary landed
    # instead of hardcoding a path; fall back to ./target if metadata fails.
    echo "==> Building Rust backend (cargo build -p wiwi-server --bin wiwi) ..."
    ( cd "$SCRIPT_DIR/wiwi-rust" && "$CARGO_BIN" build -p wiwi-server --bin wiwi )
    RUST_TARGET_DIR="$(cd "$SCRIPT_DIR/wiwi-rust" && "$CARGO_BIN" metadata --format-version 1 --no-deps 2>/dev/null | grep -o '"target_directory":"[^"]*"' | cut -d'"' -f4 || true)"
    RUST_BIN="${RUST_TARGET_DIR:-$SCRIPT_DIR/wiwi-rust/target}/debug/wiwi"
    if [ ! -x "$RUST_BIN" ]; then
        RUST_BIN="$SCRIPT_DIR/wiwi-rust/target/debug/wiwi"
    fi
    "$RUST_BIN" "${CMD_ARGS[@]}" > >(prefixed "backend") 2>&1 &
elif [ -n "$WIWI_BIN" ]; then
    # Explicit override only — skips the repo pin above. Make sure it points
    # at the code you intend to run.
    echo "    (using WIWI_BIN override: $WIWI_BIN)"
    "$WIWI_BIN" "${CMD_ARGS[@]}" > >(prefixed "backend") 2>&1 &
else
    "$PYBIN" -m wiwi.main "${CMD_ARGS[@]}" > >(prefixed "backend") 2>&1 &
fi
BACKEND_PID=$!

# --- 6. launch web dev server ------------------------------------------------

echo "==> Starting Vite dev server (web) on :$WEB_PORT ..."
cd "$WEB_DIR"
"${DEV_CMD[@]}" > >(prefixed "web") 2>&1 &
WEB_PID=$!
cd "$SCRIPT_DIR"

echo ""
echo "==> Both running. Backend: http://localhost:$PROXY_PORT  Web: http://localhost:$WEB_PORT"
echo "==> Press Ctrl-C to stop both."
echo ""

# --- 7. wait — if either dies, stop the other --------------------------------

while true; do
    if ! kill -0 "$BACKEND_PID" 2>/dev/null; then
        echo "==> backend exited — stopping web ..."
        break
    fi
    if ! kill -0 "$WEB_PID" 2>/dev/null; then
        echo "==> web exited — stopping backend ..."
        break
    fi
    sleep 1
done
