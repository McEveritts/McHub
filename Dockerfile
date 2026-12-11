# syntax=docker/dockerfile:1

ARG RUST_VERSION=1-bookworm
ARG TRUNK_VERSION=v0.22.2
ARG MCHUB_RELEASE_VERSION=
ARG MCHUB_GIT_SHA=
ARG MCHUB_BUILD_CHANNEL=stable
ARG MCHUB_BUILD_DATE=

# ---------------------------------------------------------------------------
# Stage 1: Build the Leptos WebAssembly frontend (`./dist`) on the build host.
# WASM output is architecture-independent, so running on $BUILDPLATFORM avoids
# slow QEMU emulation during multi-arch builds while mirroring scripts/build.sh.
# ---------------------------------------------------------------------------
FROM --platform=$BUILDPLATFORM rust:${RUST_VERSION} AS frontend-builder

ARG TRUNK_VERSION

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl python3 \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add wasm32-unknown-unknown \
    && arch="$(uname -m)" \
    && case "${arch}" in \
        x86_64)  trunk_target="x86_64-unknown-linux-gnu" ;; \
        aarch64) trunk_target="aarch64-unknown-linux-gnu" ;; \
        *) echo "Unsupported build architecture for trunk: ${arch}" >&2; exit 1 ;; \
       esac \
    && curl -fsSL "https://github.com/trunk-rs/trunk/releases/download/${TRUNK_VERSION}/trunk-${trunk_target}.tar.gz" \
        | tar -xz -C /usr/local/bin \
    && trunk --version

WORKDIR /src

COPY Cargo.toml Cargo.lock Trunk.toml index.html ./
COPY public ./public
COPY styles ./styles
COPY scripts/finalize_dist.py ./scripts/finalize_dist.py
COPY crates ./crates

ARG MCHUB_RELEASE_VERSION
ARG MCHUB_GIT_SHA
ARG MCHUB_BUILD_CHANNEL
ARG MCHUB_BUILD_DATE
ENV MCHUB_RELEASE_VERSION=${MCHUB_RELEASE_VERSION} \
    MCHUB_GIT_SHA=${MCHUB_GIT_SHA} \
    MCHUB_BUILD_CHANNEL=${MCHUB_BUILD_CHANNEL} \
    MCHUB_BUILD_DATE=${MCHUB_BUILD_DATE}

RUN trunk build --release \
    && test -f /src/dist/index.html

# ---------------------------------------------------------------------------
# Stage 2: Build the native `mchub-server` binary for the target architecture.
# ---------------------------------------------------------------------------
FROM rust:${RUST_VERSION} AS server-builder

WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

ARG MCHUB_RELEASE_VERSION
ARG MCHUB_GIT_SHA
ARG MCHUB_BUILD_CHANNEL
ARG MCHUB_BUILD_DATE
ENV MCHUB_RELEASE_VERSION=${MCHUB_RELEASE_VERSION} \
    MCHUB_GIT_SHA=${MCHUB_GIT_SHA} \
    MCHUB_BUILD_CHANNEL=${MCHUB_BUILD_CHANNEL} \
    MCHUB_BUILD_DATE=${MCHUB_BUILD_DATE}

RUN cargo build --release --locked -p mchub-server

# ---------------------------------------------------------------------------
# Stage 3: Minimal non-root runtime image.
# NOTE: Keep this runtime stage in sync with `Dockerfile.release`.
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 --system mchub \
    && useradd --uid 10001 --gid 10001 --system --home-dir /app --shell /usr/sbin/nologin mchub \
    && mkdir -p /app /data \
    && chown 10001:10001 /app /data \
    && chmod 0700 /data

WORKDIR /app

COPY --from=server-builder --chown=10001:10001 /src/target/release/mchub-server /app/mchub-server
COPY --from=frontend-builder --chown=10001:10001 /src/dist /app/dist

ARG MCHUB_BUILD_CHANNEL=stable

ENV MCHUB_BIND=0.0.0.0:8080 \
    MCHUB_DATA_DIR=/data \
    MCHUB_DIST_DIR=/app/dist \
    MCHUB_UPDATE_MODE=container \
    MCHUB_BUILD_CHANNEL=${MCHUB_BUILD_CHANNEL} \
    RUST_LOG=mchub_server=info,tower_http=info

VOLUME ["/data"]
EXPOSE 8080

USER 10001:10001

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["curl", "-fsS", "http://127.0.0.1:8080/api/hub/ready"]

ENTRYPOINT ["/app/mchub-server"]
