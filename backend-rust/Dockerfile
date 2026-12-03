# syntax=docker/dockerfile:1.7
#
# Railway-ready Rust backend image with automatic one-time lossless BadgerDB -> SQLite
# migration on first boot. Build context MUST be the repository root so both the legacy
# BadgerDB exporter (backend/go.mod) and the Rust workspace (backend-rust/) are available.
# Note: intentionally omits VOLUME ["/data"] because Railway rejects Dockerfile VOLUME.

# ---------- 1. Legacy BadgerDB read-only JSONL exporter ---------------------
FROM golang:1.27.4-bookworm AS go-exporter
WORKDIR /src/backend
ENV CGO_ENABLED=0     GOFLAGS=-mod=readonly
COPY backend/go.mod backend/go.sum ./
RUN go mod download
COPY backend-rust/deploy/export-badger-to-jsonl.go ./cmd/badger-export/main.go
RUN go build -trimpath -ldflags="-s -w" -o /out/badger-export ./cmd/badger-export

# ---------- 2. Rust backend & SQLite migrator -------------------------------
FROM rust:1-bookworm AS rust-builder
WORKDIR /src/backend-rust
COPY backend-rust/Cargo.toml backend-rust/Cargo.lock ./
COPY backend-rust/crates ./crates
RUN cargo build --release --locked --bin nimiqshop-server --bin nimiqshop-migrate

# ---------- 3. Minimal runtime ----------------------------------------------
FROM debian:bookworm-slim
RUN apt-get update     && apt-get install -y --no-install-recommends ca-certificates curl     && rm -rf /var/lib/apt/lists/*     && mkdir -p /app /data /tmp     && chown -R 65532:65532 /app /data /tmp

WORKDIR /app
COPY --from=go-exporter /out/badger-export /app/badger-export
COPY --from=rust-builder /src/backend-rust/target/release/nimiqshop-server /app/nimiqshop-server
COPY --from=rust-builder /src/backend-rust/target/release/nimiqshop-migrate /app/nimiqshop-migrate
COPY --chmod=0755 backend-rust/deploy/entrypoint-railway.sh /app/entrypoint-railway.sh
RUN ln -s /app/entrypoint-railway.sh /app/out

ENV LISTEN_ADDR=0.0.0.0:8084     SQLITE_PATH=/data/nimiqshop.db     BADGER_DIR=/data/badger     RUST_LOG=nimiqshop_server=info,warn

EXPOSE 8084
# Starts as root solely to fix Railway volume /data ownership, then drops to 65532:65532 via setpriv.

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3   CMD ["curl", "-fsS", "http://127.0.0.1:8084/api/health"]

ENTRYPOINT ["/app/entrypoint-railway.sh"]
