#!/usr/bin/env bash

### Cross-compile the hotbox binary for Linux using Docker.
### Used during local development on macOS/Windows where `cargo build`
### produces a native binary that cannot run inside Linux containers.
###
### Output: target/hotbox-linux-{arm64|x86_64}

set -e

cd "$(dirname "$0")/.."

if ! command -v docker > /dev/null 2>&1; then
    echo "Error: Docker is required to cross-compile hotbox for Linux"
    exit 1
fi

# Detect the Docker host architecture.
DOCKER_ARCH=$(docker info --format '{{.Architecture}}' 2>/dev/null || echo "unknown")
case "$DOCKER_ARCH" in
    aarch64|arm64)  ARCH="arm64" ;;
    x86_64|amd64)   ARCH="x86_64" ;;
    *)
        echo "Error: Unsupported Docker architecture: $DOCKER_ARCH"
        exit 1
        ;;
esac

OUTPUT="target/hotbox-linux-${ARCH}"
echo "Building hotbox for linux/${ARCH}..."

CARGO_LOCK_HASH=$(shasum -a 256 Cargo.lock 2>/dev/null | cut -c1-16 || sha256sum Cargo.lock | cut -c1-16)

DOCKER_BUILDKIT=1 docker build --progress=plain \
    --build-arg CARGO_LOCK_HASH="$CARGO_LOCK_HASH" \
    -f - \
    -t hotbox-builder:latest \
    --output "type=local,dest=target/hotbox-build" \
    . <<'DOCKERFILE'
# syntax=docker/dockerfile:1.4
FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    gcc \
    libc6-dev \
    musl-tools \
    && rm -rf /var/lib/apt/lists/*

# Install rustup 1.29.3, checked against the SHA-256 that static.rust-lang.org
# publishes. It comes without a toolchain: rust-toolchain.toml picks that below.
RUN set -eux; \
    case "$(uname -m)" in \
        x86_64) target=x86_64-unknown-linux-gnu; \
                sha256=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55 ;; \
        aarch64) target=aarch64-unknown-linux-gnu; \
                 sha256=9f608c142e0e38a78957d0661ba1dfaf0b6fb37184cfaa4b9a0aa57af6184282 ;; \
        *) echo "unsupported architecture: $(uname -m)" >&2; exit 1 ;; \
    esac; \
    curl --proto '=https' --tlsv1.2 -fsSL -o /tmp/rustup-init \
        "https://static.rust-lang.org/rustup/archive/1.29.3/${target}/rustup-init"; \
    echo "${sha256}  /tmp/rustup-init" | sha256sum -c -; \
    chmod +x /tmp/rustup-init; \
    /tmp/rustup-init -y --no-modify-path --profile minimal --default-toolchain none; \
    rm /tmp/rustup-init
ENV PATH="/root/.cargo/bin:${PATH}"

WORKDIR /workspace

# Build with the toolchain rust-toolchain.toml pins.
COPY rust-toolchain.toml ./

# Detect native architecture and add the corresponding musl target.
RUN ARCH=$(uname -m) && \
    if [ "$ARCH" = "aarch64" ] || [ "$ARCH" = "arm64" ]; then \
      MUSL_TARGET="aarch64-unknown-linux-musl"; \
    else \
      MUSL_TARGET="x86_64-unknown-linux-musl"; \
    fi && \
    rustup target add $MUSL_TARGET && \
    echo "$MUSL_TARGET" > /tmp/musl-target

ENV CARGO_INCREMENTAL=0 \
    CARGO_NET_RETRY=2

COPY Cargo.toml Cargo.lock ./
COPY crates/hotbox ./crates/hotbox/
COPY crates/ ./crates/

ARG CARGO_LOCK_HASH=default

RUN --mount=type=cache,id=hotbox-registry-${CARGO_LOCK_HASH},target=/root/.cargo/registry \
    --mount=type=cache,id=hotbox-git-${CARGO_LOCK_HASH},target=/root/.cargo/git \
    --mount=type=cache,id=hotbox-target-${CARGO_LOCK_HASH},target=/workspace/target \
    MUSL_TARGET=$(cat /tmp/musl-target) && \
    cargo build --release --locked --target $MUSL_TARGET -p hotbox && \
    cp /workspace/target/$MUSL_TARGET/release/hotbox /hotbox

FROM scratch
COPY --from=builder /hotbox /hotbox
DOCKERFILE

mv target/hotbox-build/hotbox "$OUTPUT"
chmod +x "$OUTPUT"
rm -rf target/hotbox-build

echo "Built: $OUTPUT"
file "$OUTPUT"
