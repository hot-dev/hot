# Multi-stage build for Linux targets
# Debian 13: the ONNX Runtime library Hot links needs glibc 2.38 and GCC 13's
# libstdc++, as in infra/images/containers/runtime.Dockerfile.
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS builder

# Install the native and cross compilers. .cargo/config.toml links x86_64 with lld.
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    ca-certificates \
    curl \
    gcc-aarch64-linux-gnu \
    gcc-x86-64-linux-gnu \
    g++-aarch64-linux-gnu \
    g++-x86-64-linux-gnu \
    libc6-dev-arm64-cross \
    libc6-dev-amd64-cross \
    lld \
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

# Configure cross-compilation environment variables and linkers
ENV CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc \
    AR_x86_64_unknown_linux_gnu=x86_64-linux-gnu-ar \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
    AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc

# Set up the workspace
WORKDIR /workspace

# Install the pinned toolchain and cross-compilation targets before copying the
# full source tree, so they stay cached across source edits.
COPY rust-toolchain.toml ./
RUN rustup target add aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu

# Copy source code
COPY . .

# Build for both Linux architectures
RUN cargo build --release --locked --target x86_64-unknown-linux-gnu
RUN cargo build --release --locked --target aarch64-unknown-linux-gnu

# The builder stage contains our binaries - we'll extract them with docker cp
