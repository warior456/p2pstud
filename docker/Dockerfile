FROM rust:1.100-slim-bookworm@sha256:47145dcd375f5f2a29b245a79009b5a341c6001cf42e9bff5f5e5ab9f4abf16a AS builder
WORKDIR /build

RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        build-essential \
        pkg-config \
        libssl-dev \
        libwebkit2gtk-4.1-dev \
        libayatana-appindicator3-dev \
        librsvg2-dev && \
    rm -rf /var/lib/apt/lists/*

# Cache dependency compilation separately from source changes.
COPY Cargo.toml Cargo.lock ./
COPY src-tauri/Cargo.toml src-tauri/Cargo.toml

# Create stub src files so cargo can resolve deps without full source.
RUN mkdir -p src-tauri/src/bin dist && \
    echo 'fn main(){}' > src-tauri/src/main.rs && \
    echo 'fn main(){}' > src-tauri/src/bin/anchor.rs && \
    echo 'fn main(){}' > src-tauri/src/bin/sign_release.rs && \
    echo '' > src-tauri/src/lib.rs && \
    cargo build --locked --release --bin anchor 2>/dev/null || true

# Now copy the real source and do the proper build.
COPY src-tauri/src src-tauri/src
COPY src-tauri/build.rs src-tauri/build.rs
COPY src-tauri/tauri.conf.json src-tauri/tauri.conf.json
COPY src-tauri/capabilities src-tauri/capabilities
COPY src-tauri/icons src-tauri/icons
RUN touch src-tauri/src/main.rs src-tauri/src/bin/anchor.rs && \
    cargo build --locked --release --bin anchor

# ── Runtime image ──────────────────────────────────────────────────────────
FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c

RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates && \
    rm -rf /var/lib/apt/lists/* && \
    groupadd --system p2pstud && \
    useradd --system --gid p2pstud --home-dir /var/lib/p2pstud --shell /usr/sbin/nologin p2pstud && \
    mkdir -p /var/lib/p2pstud && \
    chown -R p2pstud:p2pstud /var/lib/p2pstud

COPY --from=builder /build/target/release/anchor /usr/local/bin/anchor

# Persistent volumes — blob storage and TLS certificates.
VOLUME ["/var/lib/p2pstud", "/etc/letsencrypt"]

# Run as unprivileged non-root user (AUDIT-40).
USER p2pstud:p2pstud

# Relay (QUIC + TCP on 443) and certbot renewal (HTTP on 80).
EXPOSE 443/udp 443/tcp 80/tcp

HEALTHCHECK --interval=30s --timeout=5s --retries=3 \
    CMD ["/usr/local/bin/anchor", "--health-check"]

ENTRYPOINT ["/usr/local/bin/anchor"]
CMD ["--data-dir", "/var/lib/p2pstud", "--no-relay"]

