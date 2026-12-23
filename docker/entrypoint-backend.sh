#!/bin/sh
# entrypoint-backend.sh — exec the selected backend.
# Called from the container's ENTRYPOINT. `set -eu` guarantees a missing binary
# fails the container loudly instead of looping as an unhealthy ghost.
#
# Which backend runs is chosen by WIWI_BACKEND (from .env / the environment):
#   python (default; alias `py`)  — the FastAPI gateway (wiwi/main.py)
#   rust             (alias `rs`) — the axum port (crates/wiwi-server, /usr/local/bin/wiwi-rs)
# Both read the same wiwi.yaml and the same env contract, so nothing else in
# the deployment changes; only which process answers.
#
# No --port here on purpose: wiwi.main resolves the listen port itself as
# explicit flag > platform-injected PORT > wiwi.yaml, and a platform that
# injects PORT (Railway, Render, Fly) must get the gateway on THAT port. An
# --port passed here would be the "explicit flag" and silently win, leaving
# the container answering where the platform's edge proxy never looks.
# WIWI_CONFIG_PATH overrides the default /app/wiwi.yaml.
set -eu

CFG="${WIWI_CONFIG_PATH:-/app/wiwi.yaml}"

# docker compose injects WIWI_BACKEND from env_file, but a bare `docker run`
# with a mounted .env would otherwise fall through to the default and start
# Python while the operator believes they chose Rust. Read the selector out of
# /app/.env when (and only when) the environment does not already set it —
# environment wins, matching the backends' dotenv `override = false`.
if [ -z "${WIWI_BACKEND:-}" ] && [ -r /app/.env ]; then
  WIWI_BACKEND="$(sed -n 's/^[[:space:]]*\(export[[:space:]]*\)\{0,1\}WIWI_BACKEND[[:space:]]*=[[:space:]]*\(.*\)$/\2/p' /app/.env \
    | head -n 1 | sed 's/#.*//' | tr -d '"\047' | tr -d '[:space:]')"
fi

# Normalize the selector: trim, lowercase, and map the short aliases. An
# unrecognized value is a hard error rather than a silent fallback to Python —
# an operator who typed `rsut` must not get the Python gateway believing they
# chose Rust.
backend="$(printf '%s' "${WIWI_BACKEND:-python}" | tr '[:upper:]' '[:lower:]' | tr -d '[:space:]')"
case "${backend}" in
  ""|python|py) backend="python" ;;
  rust|rs)      backend="rust" ;;
  *)
    echo "ERROR: WIWI_BACKEND='${WIWI_BACKEND}' is not a known backend (use python or rust)" >&2
    exit 1
    ;;
esac

if [ "${backend}" = "rust" ]; then
  if ! command -v wiwi-rs >/dev/null 2>&1; then
    echo "ERROR: WIWI_BACKEND=rust but this image was built without the Rust backend (rebuild with --build-arg WIWI_BACKEND=rust)" >&2
    exit 1
  fi
  # The Rust binary is the same CLI shape as the Python one, but it does NOT
  # consult PORT itself (only the explicit --port flag). Resolve the platform
  # port here so a Railway/Render/Fly deployment still answers where it is told,
  # matching wiwi.main's precedence: PORT (when a valid TCP port) else 4000.
  port="${PORT:-4000}"
  case "${port}" in
    ""|*[!0-9]*) port=4000 ;;              # empty or non-numeric → default
  esac
  if [ "${port}" -le 0 ] || [ "${port}" -ge 65536 ]; then port=4000; fi
  echo "==> wiwi: starting backend (Rust) on :${port}"
  exec wiwi-rs --config "$CFG" --host 0.0.0.0 --port "$port"
fi

echo "==> wiwi: starting backend (Python)"
exec wiwi --config "$CFG" --host 0.0.0.0
