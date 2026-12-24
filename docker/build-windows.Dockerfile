# Multi-stage build for Windows targets using cross-compilation
# Pin the Debian release (12, bookworm) so the builder's glibc does not change.
FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c AS builder

# Install mingw-w64 and build dependencies for Windows cross-compilation
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    ca-certificates \
    curl \
    gcc-mingw-w64-x86-64 \
    gcc-mingw-w64-i686 \
    cmake \
    nasm \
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

ARG TAILWIND_VERSION=v4.3.5

# Download the Tailwind CSS standalone executable for the container
# architecture, verified against the SHA-256 the script pins per asset.
COPY scripts/install-tailwind.sh /tmp/install-tailwind.sh
RUN bash /tmp/install-tailwind.sh "${TAILWIND_VERSION}" /usr/local/bin && rm /tmp/install-tailwind.sh

# Configure cargo for cross-compilation
RUN mkdir -p /root/.cargo && echo '[target.x86_64-pc-windows-gnu]\nlinker = "x86_64-w64-mingw32-gcc"' > /root/.cargo/config.toml

# Set up the workspace
WORKDIR /workspace

# Install the pinned toolchain and Windows target before copying the full source
# tree, so they stay cached across source edits.
COPY rust-toolchain.toml ./
RUN rustup target add x86_64-pc-windows-gnu

# Copy source code
COPY . .

# Build for Windows (64-bit)
RUN cargo build --release --locked --target x86_64-pc-windows-gnu

# The builder stage contains our binaries - we'll extract them with docker cp
