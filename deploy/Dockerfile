# syntax=docker/dockerfile:1.7
# Multi-stage pure-Rust build for Kestrel Search Server (`kestrel-searchd`) & CLI (`kestrel-cli`).
# Zero C++ runtime libraries required (rustls + tiny-skia + tantivy LZ4 + redb).

FROM rust:1.88-bookworm AS builder
WORKDIR /src

# Copy manifests first to leverage Docker layer caching for workspace dependencies.
COPY Cargo.toml Cargo.lock ./
COPY crates/kestrel-types/Cargo.toml crates/kestrel-types/Cargo.toml
COPY crates/kestrel-net/Cargo.toml crates/kestrel-net/Cargo.toml
COPY crates/kestrel-engine/Cargo.toml crates/kestrel-engine/Cargo.toml
COPY crates/kestrel-render/Cargo.toml crates/kestrel-render/Cargo.toml
COPY crates/kestrel-search-core/Cargo.toml crates/kestrel-search-core/Cargo.toml
COPY crates/kestrel-crawler/Cargo.toml crates/kestrel-crawler/Cargo.toml
COPY crates/kestrel-android/Cargo.toml crates/kestrel-android/Cargo.toml
COPY crates/kestrel-cli/Cargo.toml crates/kestrel-cli/Cargo.toml

# Copy workspace source code (excludes android/ via .dockerignore or selective COPY).
COPY crates ./crates

RUN cargo build --release --bin kestrel-searchd --bin kestrel-cli && \
    strip /src/target/release/kestrel-searchd /src/target/release/kestrel-cli

FROM debian:bookworm-slim AS runtime
RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates curl fonts-dejavu-core && \
    rm -rf /var/lib/apt/lists/* && \
    useradd --system --uid 10001 --create-home --shell /usr/sbin/nologin kestrel && \
    mkdir -p /var/lib/kestrel && \
    chown -R kestrel:kestrel /var/lib/kestrel

COPY --from=builder /src/target/release/kestrel-searchd /usr/local/bin/kestrel-searchd
COPY --from=builder /src/target/release/kestrel-cli /usr/local/bin/kestrel-cli

USER kestrel
WORKDIR /var/lib/kestrel
ENV RUST_LOG=kestrel_searchd=info,kestrel_crawler=info

EXPOSE 8080
VOLUME ["/var/lib/kestrel"]

HEALTHCHECK --interval=15s --timeout=3s --start-period=10s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8080/healthz || exit 1

ENTRYPOINT ["/usr/local/bin/kestrel-searchd"]
CMD ["--bind", "0.0.0.0:8080", "--data-dir", "/var/lib/kestrel", "--shards", "8", "--continuous", "--global-seeds"]
