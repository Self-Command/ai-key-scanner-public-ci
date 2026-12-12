# syntax=docker/dockerfile:1.7
#
# API image for the Rust panel + scanner (`DESIGN.md` 11).
#
# Contents: Debian slim runtime, git, curl, the two Rust binaries, and a
# version-pinned Kingfisher. There is deliberately no Python/pip in any stage.
#
# Build from the repository root:
#   docker build -t gitee-key-scan-api:0.1.0 .
#
# Architecture is selected by BuildKit's TARGETARCH (amd64 -> x64,
# arm64 -> arm64); see docs/DEPLOY.md for the multi-arch buildx command.

# ---------------------------------------------------------------------------
# 1. Rust builder
# ---------------------------------------------------------------------------
# The repository pins `stable-x86_64-pc-windows-gnu` in rust-toolchain.toml for
# local Windows development.  That file is intentionally not copied into this
# Linux image, so cargo uses the official image's host toolchain.
FROM rust:1-bookworm AS builder

ENV CARGO_TERM_COLOR=never \
    CARGO_INCREMENTAL=0

WORKDIR /src

# `fernet` pulls in the native OpenSSL crate, so the builder needs the headers
# and pkg-config even though all HTTP clients use rustls.
RUN apt-get update \
 && apt-get install -y --no-install-recommends libssl-dev pkg-config \
 && rm -rf /var/lib/apt/lists/*

# Manifests first, then sources.  The build cache mounts below keep the
# dependency graph between rebuilds; `install` copies the final binaries out of
# the cache into /out before the cache layer is discarded.
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release -p akc-cli --bin akc-cli \
 && cargo build --release -p akc-panel --bin akc-panel \
 && install -Dm0755 target/release/akc-cli /out/akc-cli \
 && install -Dm0755 target/release/akc-panel /out/akc-panel

# ---------------------------------------------------------------------------
# 2. Kingfisher v2.20.0 (fixed version + pinned SHA-256)
# ---------------------------------------------------------------------------
# Upstream ships static musl binaries for Linux amd64/arm64, so the same asset
# runs on Debian bookworm without an extra libc package.
FROM debian:bookworm-slim AS kingfisher

ARG KINGFISHER_VERSION=v2.20.0
ARG TARGETARCH=amd64

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/* \
 && case "${TARGETARCH}" in \
        amd64) kf_arch=x64; \
               kf_sha=825a5e89cdf6c0d52e85bf029061f76ad6ba7cc6e55406c6eb9f68572ee6b774 ;; \
        arm64) kf_arch=arm64; \
               kf_sha=245c34ee00caf24bffe9fed54a23bcb617fe95a0755ff881ef7d2c869f9d4ad7 ;; \
        *) echo "unsupported TARGETARCH='${TARGETARCH}' (expected amd64 or arm64)" >&2; exit 1 ;; \
    esac \
 && curl -fsSL --retry 3 --retry-delay 2 \
        -o /tmp/kingfisher.tgz \
        "https://github.com/mongodb/kingfisher/releases/download/${KINGFISHER_VERSION}/kingfisher-linux-${kf_arch}.tgz" \
 && echo "${kf_sha}  /tmp/kingfisher.tgz" | sha256sum -c - \
 && mkdir -p /opt/kingfisher \
 && tar -xzf /tmp/kingfisher.tgz -C /opt/kingfisher kingfisher \
 && chmod 0755 /opt/kingfisher/kingfisher \
 && /opt/kingfisher/kingfisher --version 2>&1 | tee /tmp/kingfisher.version \
 && grep -F "${KINGFISHER_VERSION#v}" /tmp/kingfisher.version \
 && rm -f /tmp/kingfisher.tgz /tmp/kingfisher.version

# ---------------------------------------------------------------------------
# 3. Runtime
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS runtime

ARG KINGFISHER_VERSION=v2.20.0
ARG TARGETARCH=amd64
LABEL org.opencontainers.image.title="gitee-key-scan-api" \
      org.opencontainers.image.description="Rust panel and scanner with Kingfisher ${KINGFISHER_VERSION}"

ENV DEBIAN_FRONTEND=noninteractive

# git is required by the scanner; curl is the health probe; libssl3 is the
# dynamic runtime dependency of the `openssl` crate used by `fernet`.  No Python.
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        git \
        libssl3 \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --system --gid 10001 akc \
 && useradd --system --uid 10001 --gid akc \
        --home-dir /home/akc --create-home --shell /usr/sbin/nologin akc \
 && mkdir -p /data/runs /data/state /data/reports /data/workspace/tools/kingfisher /app \
 && chown -R akc:akc /data /home/akc /app

# Gitee's so.gitee.com widget rejects the reqwest/hyper TLS fingerprint with a
# captcha 405.  The scan binary uses the system `curl` first and this small
# curl-impersonate binary (Chrome fingerprint, ~3.3 MB, no browser) as the
# retry path; both are ordinary curl clients, not a headless browser.
RUN case "${TARGETARCH}" in \
        amd64) ci_arch=x86_64; \
               ci_sha=fa1e1614f7ba69ccc66721a0f38be457a3647eb64c75d66974b56186e3316b12 ;; \
        arm64) ci_arch=aarch64; \
               ci_sha=b45f14366e4766fbd70a54a07182d2ffaf1e8aed0f0d85aa4e0183fa9d041694 ;; \
        *) echo "unsupported TARGETARCH='${TARGETARCH}' (expected amd64 or arm64)" >&2; exit 1 ;; \
    esac \
 && curl -fsSL --retry 3 --retry-delay 2 \
        -o /tmp/curl-impersonate.tgz \
        "https://github.com/lwthiker/curl-impersonate/releases/download/v0.6.1/curl-impersonate-v0.6.1.${ci_arch}-linux-gnu.tar.gz" \
 && echo "${ci_sha}  /tmp/curl-impersonate.tgz" | sha256sum -c - \
 && tar -xzf /tmp/curl-impersonate.tgz -C /tmp curl-impersonate-chrome \
 && install -m 0755 /tmp/curl-impersonate-chrome /usr/local/bin/curl-impersonate-chrome \
 && rm -f /tmp/curl-impersonate.tgz /tmp/curl-impersonate-chrome

COPY --from=kingfisher /opt/kingfisher/kingfisher /opt/kingfisher/kingfisher
COPY --from=builder /out/akc-cli /usr/local/bin/akc-cli
COPY --from=builder /out/akc-panel /usr/local/bin/akc-panel

RUN ln -s /usr/local/bin/akc-cli /usr/local/bin/gitee-key-scan \
 && chmod 0755 /usr/local/bin/akc-cli /usr/local/bin/akc-panel /opt/kingfisher/kingfisher \
 && ! command -v python3 \
 && ! command -v python \
 && ! command -v pip \
 && ! command -v pip3

# The scanner resolves its default Kingfisher path relative to the panel
# workspace, so mirror /opt/kingfisher there. PANEL_KINGFISHER_BIN is also set
# for builds that read the documented environment variable.
RUN ln -s /opt/kingfisher/kingfisher /data/workspace/tools/kingfisher/kingfisher \
 && chown -h akc:akc /data/workspace/tools/kingfisher/kingfisher

ENV PANEL_RUNS_DIR=/data/runs \
    PANEL_STATE_DIR=/data/state \
    PANEL_REPORTS_DIR=/data/reports \
    PANEL_WORKSPACE=/data/workspace \
    PANEL_SCANNER_BIN=gitee-key-scan \
    PANEL_KINGFISHER_BIN=/opt/kingfisher/kingfisher \
    PANEL_BIND=0.0.0.0:8000 \
    HOME=/home/akc \
    RUST_LOG=info

USER akc
WORKDIR /app

EXPOSE 8000

# /api/health answers 200 even while the database is degraded; inspect
# database_ok when readiness matters (docs/DEPLOY.md).
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
    CMD curl -fsS --max-time 3 http://127.0.0.1:8000/api/health >/dev/null || exit 1

CMD ["akc-panel", "serve"]
