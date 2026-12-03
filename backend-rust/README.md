# NimiqShop Rust Backend (`backend-rust`)

Complete modular Rust migration of the `nimiqshop` Go backend (`Axum 0.8` + `Tokio` + `SQLite WAL` + `ArcSwap` + `DashMap`).

## Workspace Crates
- `crates/core-domain`: Domain models, env config, safe Axum `AppError`, integer fixed-point money (`Micros`/`Cents`/`Lunas`), XSS/input validation.
- `crates/storage`: Embedded SQLite in WAL mode (`r2d2` + `rusqlite` bundled), indexed relational schema replacing BadgerDB full-prefix scans, atomic `BEGIN IMMEDIATE` transactions.
- `crates/auth-security`: Argon2id password hashing, Ed25519 Nimiq signature verification, hardened HS256 JWT (`iss`/`aud`/`jti` denylist), single-use bounded `ChallengeStore`, tiered `DashMap` rate limiter, security headers middleware.
- `crates/catalog-market`: Lock-free `ArcSwap` catalog store, in-memory trigram/token search index, FX/NIM rate oracle, geo & E.164 phone validation.
- `crates/commerce-orders`: Quotes, batch quotes, atomic daily/monthly/email limits, strict order state machine, HMAC-SHA256 webhook verifier, settlement circuit breaker.
- `crates/community-admin`: Ratings & XSS-sanitized comments, tiered cashback, pool staking, quiz engine, support tickets (anti-IDOR), bounded `DashMap` presence tracker, secret-redacting admin env & audit tools.
- `crates/server`: Production HTTP binary (`nimiqshop-server`) exposing all API routes with strict CORS, CSP/security headers, and compression.

## Build & Run
```bash
cargo test --workspace
cargo build --release --bin nimiqshop-server
JWT_SECRET="replace-with-at-least-32-byte-secret-key" \
SQLITE_PATH="./nimiqshop.db" \
LISTEN_ADDR="0.0.0.0:8080" \
./target/release/nimiqshop-server
```
