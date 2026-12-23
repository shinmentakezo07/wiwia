# wiwi — multi-stage build producing the runtime image for the selected backend.
#
# The repo carries two implementations of the same gateway (same routes, same
# dialects, same wiwi.yaml): the Python/FastAPI one in wiwi/ and the Rust/axum
# port in wiwi-rust/. The entrypoint (docker/entrypoint-backend.sh) picks which
# one to run at container start from WIWI_BACKEND (.env: `python` default, or
# `rust`).
#
# The Rust backend is built only when the build arg WIWI_BACKEND is `rust`/`rs`
# (default: `python`), so a Python deployment does not pay the ~2 minute cargo
# build. Pass `--build-arg WIWI_BACKEND=rust` (docker compose passes it from
# the environment, see docker-compose.yml) to ship the Rust binary as well.
#
# The admin SPA is built once and served by either backend from
# /app/wiwi/server/static (both read WIWI_STATIC_DIR).

ARG WIWI_BACKEND=python

# Stage 1: Python dependencies + package install
FROM ghcr.io/astral-sh/uv:python3.12-bookworm-slim AS py-builder
WORKDIR /app
COPY pyproject.toml ./
COPY wiwi/ /app/wiwi/
# [redis] extra: the response cache falls back to the in-memory backend when
# the package is missing, but then a configured redis_url silently does
# nothing. Install it so REDIS_URL works in the shipped image.
# [otel] extra: same reasoning for telemetry.enabled — without the SDK a
# configured collector is silently a no-op, which looks like a broken export.
RUN uv venv /app/.venv && uv pip install -p /app/.venv/bin/python ".[redis,otel]"

# Stage 2: Build the admin web UI (React + TypeScript → static assets).
# Node 24 matches web/package.json `engines` (>=24) and the same `npm ci`
# install path as start.sh and local dev — one package manager.
FROM node:24-bookworm-slim AS web-builder
WORKDIR /web
COPY web/package.json web/package-lock.json ./
RUN npm ci
COPY web/ ./
RUN npm run build

# Stage 3: Build the Rust backend (wiwi-rust, axum). Same workspace the repo
# ships; `cargo build --release -p wiwi-server --bin wiwi` produces the `wiwi`
# binary we install as /usr/local/bin/wiwi-rs so it cannot shadow the Python
# console script of the same name.
#
# rusqlite is built with `bundled` (compiles sqlite3 from C) and reqwest/sqlx
# use rustls + webpki roots, so no system OpenSSL or CA bundle is needed.
FROM rust:1-bookworm AS rust-builder
ARG WIWI_BACKEND
WORKDIR /src
# Copy the whole workspace: Cargo.toml lists every crate as a path member, so a
# partial copy cannot resolve the manifest.
COPY wiwi-rust/ /src/
# Build the Rust binary only when the requested backend is rust; otherwise the
# stage still runs (the final stage COPYs from it unconditionally) but produces
# an empty /out directory. wiwi-rust/.cargo/config.toml pins build.target-dir
# to an absolute host path (the Lightning studio's cargo cache), so pass
# --target-dir explicitly or the binary lands outside /src.
RUN backend="$(printf '%s' "${WIWI_BACKEND:-python}" | tr '[:upper:]' '[:lower:]' | tr -d '[:space:]')"; \
    case "$backend" in \
      rust|rs) cargo build --release --target-dir /src/target -p wiwi-server --bin wiwi ;; \
      *) echo "==> WIWI_BACKEND=${WIWI_BACKEND:-python}: skipping Rust backend build" ;; \
    esac; \
    mkdir -p /out; \
    if [ -f /src/target/release/wiwi ]; then cp /src/target/release/wiwi /out/wiwi; fi

# Stage 4: Final runtime image
FROM python:3.12-slim-bookworm
RUN useradd -m -u 10001 wiwi
WORKDIR /app

# Python venv from the builder
COPY --from=py-builder /app/.venv /app/.venv

# Rust binary from the builder, under a distinct name (see stage 3). Present
# only when the image was built with WIWI_BACKEND=rust.
COPY --from=rust-builder /out/ /opt/wiwi-rs/
RUN if [ -f /opt/wiwi-rs/wiwi ]; then \
      install -m 0755 /opt/wiwi-rs/wiwi /usr/local/bin/wiwi-rs; \
    fi

# Built web assets — the vite build outputs to wiwi/server/static/
# Set WIWI_STATIC_DIR so both app.py and the Rust spa_static find them.
COPY --from=web-builder /wiwi/server/static/ /app/wiwi/server/static/
ENV WIWI_STATIC_DIR=/app/wiwi/server/static

# Ship the example config as the default wiwi.yaml so the container boots
# without a volume mount. Set env vars (OPENAI_API_KEY, etc.) to activate
# providers; absent keys are filtered out at load time.
COPY wiwi.yaml.example /app/wiwi.yaml

# Entrypoint: backend-aware, PORT-aware launcher (picks Python or Rust from
# WIWI_BACKEND). Must live in the image directory mounted nowhere else, so COPY
# at /app/entrypoint-backend.sh.
COPY docker/entrypoint-backend.sh /app/entrypoint-backend.sh
RUN chmod +x /app/entrypoint-backend.sh

# Writable data dir for SQLite DB (mounted as a volume in docker-compose).
# /data is also the only writable path on a HuggingFace Docker Space, where
# no volume is mounted — deploy/hf_space.sh points DATABASE_URL there.
#
# /data also holds the stream journal (AUDIT #380). The configured default is
# the RELATIVE `.wiwi/journals`, which resolves against WORKDIR (/app) — and
# /app is owned by root while the process runs as USER wiwi, so nothing could
# create it. Naming the dir explicitly (below, via
# WIWI_STREAM_JOURNAL_DIR) keeps journals on the same path as the SQLite DB,
# so they share one persistence story: persistent where a volume is mounted,
# ephemeral on Railway otherwise.
RUN mkdir -p /app/data && chown wiwi:wiwi /app/data \
    && mkdir -p /data && chown wiwi:wiwi /data \
    && mkdir -p /data/journals && chown wiwi:wiwi /data/journals

ENV WIWI_STREAM_JOURNAL_DIR=/data/journals

# The Python venv is on PATH for the entrypoint's Python branch (console script
# `wiwi`). DATABASE_URL is the SQLite default; both backends normalise the
# sqlite+aiosqlite:// form (the Rust open_db rewrites it to sqlite:).
ENV PATH="/app/.venv/bin:$PATH" \
    PYTHONUNBUFFERED=1 \
    DATABASE_URL=sqlite+aiosqlite:////app/data/wiwi.db

USER wiwi
EXPOSE 4000
# Port-aware healthcheck. A hosting platform that injects PORT (Railway,
# Render, Fly) expects the process to answer there — that is where its edge
# proxy and its own healthcheck talk — so the container probe follows the
# same variable instead of assuming 4000. With PORT unset the shipped
# default (and the HuggingFace Space's app_port) still applies. The probe uses
# the stdlib http client, available in both backends' runtime (Python is in the
# base image regardless of which backend serves).
HEALTHCHECK --interval=30s --timeout=3s \
    CMD python -c "import os,urllib.request;urllib.request.urlopen('http://127.0.0.1:'+os.environ.get('PORT','4000')+'/health')" || exit 1
# No CMD: the entrypoint owns the flags and the backend choice.
ENTRYPOINT ["/app/entrypoint-backend.sh"]
