FROM ubuntu:24.04@sha256:562111b88caa79c71391c0c4d3c2114a7d5c35915c20561fd893cb1e07929e6b

# Install packaging tools and essential runtime libraries
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get upgrade -y --no-install-recommends && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    build-essential \
    dpkg-dev \
    rpm \
    libc6-dev \
    libc6 \
    libgcc-s1 \
    libssl-dev \
    libssl3t64 \
    pkg-config \
    file \
    binutils \
    && rm -rf /var/lib/apt/lists/*

# Install Rust 1.100.0 with a pinned rustup-init, checked against the
# SHA-256 that static.rust-lang.org publishes for rustup 1.29.3. To move to a
# new rustup, update the version and both digests from
# https://static.rust-lang.org/rustup/archive/<version>/<target>/rustup-init.sha256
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
    /tmp/rustup-init -y --no-modify-path --profile minimal --default-toolchain 1.100.0; \
    rm /tmp/rustup-init
ENV PATH="/root/.cargo/bin:${PATH}"

# Install pinned packaging tools separately to avoid dependency conflicts
RUN cargo install cargo-deb --version 3.8.0 --locked
RUN cargo install cargo-generate-rpm --version 0.21.1 --locked

WORKDIR /workspace

# Copy the entire project
COPY . .

# Copy and setup the packaging script
COPY docker/package-inside-docker.sh .
RUN chmod +x package-inside-docker.sh

CMD ["./package-inside-docker.sh"]
