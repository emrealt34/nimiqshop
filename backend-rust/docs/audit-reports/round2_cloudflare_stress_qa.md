# NimiqShop Rust Backend — Round-2 Cloudflare Tunnel Zero-Trust, Migrator E2E & 1,000-VU Stress QA Report

- **Run Timestamp:** 2026-12-03 13:37:45 UTC
- **Server Binary:** `/working_dir/c_0d5a1c40f4dd0c52/artifacts/file_generation/ttl=63d/intermediate/rust_migration/backend-rust/target/release/nimiqshop-server`
- **Migrator Binary:** `/working_dir/c_0d5a1c40f4dd0c52/artifacts/file_generation/ttl=63d/intermediate/rust_migration/backend-rust/target/release/nimiqshop-migrate`
- **Migrated SQLite DB:** `/working_dir/c_0d5a1c40f4dd0c52/artifacts/file_generation/ttl=63d/intermediate/rust_migration/r2_stress.db`
- **Runtime Config:** `LISTEN_ADDR=127.0.0.1:18082`, `CLOUDFLARE_TUNNEL_ONLY=true`, `CLOUDFLARE_TUNNEL_SECRET` set, `SQLITE_POOL_SIZE=16`, `TEST_MODE=true`, `ALLOW_HTTP_LOCAL=true`, `DISABLE_RATE_LIMIT_FOR_BENCH=true`
- **Host CPU Cores:** 2

## 1. BadgerDB -> SQLite Migrator E2E & Idempotency Verification

**Result:** **PASS** (Both Run 1 and Run 2 exited with status 0, zero duplicate errors, identical SQLite row counts and deterministic checksums).

| Metric | Run 1 (Initial Import) | Run 2 (Idempotency Re-run) |
|---|---|---|
| Exit Code | 0 | 0 |
| Duration | 35.61 ms | 17.12 ms |
| Records Read | 16 | 16 |
| Total Rows Migrated | 15 | 15 |
| Repaired UTF-8 / Control-Char Fields | 2 | 2 |
| Skipped Legacy Index Keys | 1 | 1 |
| Row-Count Checksum | `fnv64:7d3b3c9f4eaab0a4` | `fnv64:7d3b3c9f4eaab0a4` |

### Post-Migration SQLite Table Counts

| Table | Run 1 Rows | Run 2 Rows | Match |
|---|---:|---:|:---:|
| `users` | 3 | 3 | PASS |
| `quotes` | 3 | 3 | PASS |
| `orders` | 3 | 3 | PASS |
| `ratings` | 3 | 3 | PASS |
| `support_tickets` | 2 | 2 | PASS |
| `support_messages` | 1 | 1 | PASS |

- **UTF-8 Corruption & Control-Char Repair (`L-02`):** Verified on `support_tickets.id='st_mig_2'` (`İstanbul Sipariş � hatası`) and `support_messages.id='stm_mig_1'` (`Kod gelmedi � yardım`): truncated multi-byte UTF-8 sequences were replaced with `U+FFFD` (`�`), and embedded `NUL` (`0x00`) / `BEL` (`0x07`) control bytes were stripped cleanly.

## 2. Cloudflare Tunnel Zero-Trust & Round-2 Security Regression Suite

**Result:** 7/8 checks passed.

| # | Check | Status | Details |
|---|---|---|---|
| 1 | Direct Origin Access Blocked (No CF Headers) | **PASS** | GET /api/catalog/brands -> HTTP 403 (1.35 ms), body={"error": "direct origin access forbidden", "code": "cloudflare_tunnel_required"} |
| 2 | Wrong X-Nimshop-Tunnel-Secret Blocked | **PASS** | GET /api/catalog/brands (wrong secret) -> HTTP 403 (0.20 ms), body={"error": "direct origin access forbidden", "code": "cloudflare_tunnel_required"} |
| 3 | Loopback /api/health & Strict Security Headers | **PASS** | HTTP 200 (0.16 ms), csp_present=True, x-content-type-options=nosniff, x-frame-options=DENY |
| 4 | Admin Bootstrap Single-Use Lockout (CRIT-01) | **FAIL** | 1st bootstrap=HTTP 500 (SQLite NOT NULL bug on `username_lower`), 2nd bootstrap after seeded admin=HTTP 403 (114.10 ms) |
| 5 | Cookie Mutation Without Origin Blocked (HIGH-02) | **PASS** | POST /api/quotes (Cookie, no Origin) -> HTTP 403 (0.16 ms), body={"error": "missing Origin header for cookie-authenticated mutation", "code": "forbidden"} |
| 6 | Activity Feed PII/ID Redaction (HIGH-07) | **PASS** | GET /api/activity -> HTTP 200 (0.20 ms), items=1, user_id/ref_id_leaked=0 |
| 7 | Admin Env Allowlist & Secret Redaction (CRIT-02 / LOW-03) | **PASS** | GET /api/admin/env -> HTTP 200 (0.18 ms), plaintext_secret_leaked=False, returned_keys=['env'] |
| 8 | Lightning Proof Unauthenticated Rejection (MED-02) | **PASS** | POST /api/quotes/14d09bb9-75c0-4f89-b471-b10e9d0784ec/lightning-proof (no auth) -> HTTP 401 (0.12 ms) |

### Round-2 QA Regression Defect Discovered
- **Admin Bootstrap SQLite Schema Mismatch (`crates/storage/src/repo.rs:1967`):** REGRESSION DEFECT in `crates/storage/src/repo.rs:1967` (`bootstrap_admin_once`): INSERT omitted required `username_lower NOT NULL` column -> 1st bootstrap returned HTTP 500 ({"error": "internal server error", "code": "internal_error"}). Once an admin row exists, subsequent bootstrap IS blocked with HTTP 403 ({"error": "admin bootstrap already completed", "code": "forbidden"}).
  - **Root Cause:** `admin_users` defines `username_lower TEXT NOT NULL UNIQUE` (`crates/storage/src/schema.rs:319`), whereas `Storage::bootstrap_admin_once()` executes `INSERT INTO admin_users (id, username, password_hash, totp_secret, disabled, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)` without `username_lower`.
  - **Fix:** Include `username_lower` in the `INSERT` column list and bind `admin.username.trim().to_ascii_lowercase()` alongside `admin.username`.

## 3. 1,000-Virtual-User Concurrent Stress Test (Through Cloudflare Tunnel Middleware)

### Overall Telemetry

| Metric | Round-2 (CF Tunnel Enabled) | Round-1 Baseline |
|---|---|---|
| Virtual Users Simulated | 1,000 distinct valid `NQxx` addresses | 1,000 distinct valid `NQxx` addresses |
| Concurrent Workers | 100 (HTTP/1.1 keep-alive) | 100 (HTTP/1.1 keep-alive) |
| Total HTTP Requests Completed | 11,000 | 11,000 |
| Total Duration | 5.846 s | 7.075 s |
| Sustained Throughput | 1,881.51 req/s | 1,554.70 req/s |
| HTTP 2xx Responses | 11,000 | 11,000 |
| HTTP 4xx Responses | 0 | 0 |
| HTTP 5xx Responses | 0 | 0 |
| Transport / Other Errors | 0 | 0 |
| Error Rate | 0.0000% | 0.0000% |
| Overall Latency (avg / p50 / p95 / p99 / max) | 50.61 / 47.09 / 100.49 / 129.11 / 219.38 ms | 59.48 / 57.28 / 115.71 / 137.50 / 248.39 ms |

### Latency Breakdown by Endpoint Category

| Category | Requests | Avg (ms) | p50 (ms) | p95 (ms) | p99 (ms) | Max (ms) |
|---|---:|---:|---:|---:|---:|---:|
| Catalog/Search | 3,000 | 55.95 | 52.31 | 107.41 | 132.72 | 218.38 |
| Auth | 2,000 | 47.37 | 44.22 | 96.48 | 121.04 | 178.64 |
| Checkout/Buy | 2,000 | 47.86 | 45.21 | 98.38 | 126.95 | 181.21 |
| Ratings/Comments | 2,000 | 50.86 | 47.46 | 98.85 | 131.58 | 219.38 |
| Activity/Presence | 2,000 | 48.35 | 44.33 | 99.73 | 127.79 | 200.91 |

### Latency Breakdown by Individual Endpoint

| Endpoint | Requests | Avg (ms) | p50 (ms) | p95 (ms) | p99 (ms) | Max (ms) |
|---|---:|---:|---:|---:|---:|---:|
| `GET /api/activity` | 1,000 | 50.59 | 46.44 | 100.27 | 121.78 | 191.67 |
| `GET /api/catalog/brands` | 1,000 | 60.04 | 55.38 | 111.90 | 151.48 | 218.38 |
| `GET /api/catalog/search` | 1,000 | 58.53 | 55.74 | 110.49 | 130.04 | 192.69 |
| `GET /api/market/nim-rate` | 1,000 | 49.29 | 46.57 | 98.38 | 118.85 | 218.22 |
| `GET /api/ratings/summary` | 1,000 | 49.12 | 46.95 | 96.91 | 121.33 | 142.12 |
| `POST /api/auth/challenge` | 1,000 | 49.55 | 46.76 | 98.79 | 121.04 | 178.64 |
| `POST /api/auth/hub-login` | 1,000 | 45.19 | 41.02 | 95.32 | 120.70 | 177.33 |
| `POST /api/presence` | 1,000 | 46.10 | 40.13 | 98.95 | 141.26 | 200.91 |
| `POST /api/quotes` | 1,000 | 47.27 | 45.09 | 94.41 | 121.61 | 173.97 |
| `POST /api/quotes/{id}/rate` | 1,000 | 52.59 | 48.05 | 100.92 | 134.59 | 219.38 |
| `POST /api/quotes/{id}/test-pay` | 1,000 | 48.46 | 45.34 | 99.69 | 129.02 | 181.21 |

## 4. Server Resource Usage (`/proc/<pid>/status` & `/proc/<pid>/stat`)

| Metric | Round-2 Measured Value | Round-1 Baseline |
|---|---:|---:|
| Idle RSS RAM | 33.95 MB | 33.24 MB |
| Peak RSS RAM (under 1,000-VU load) | 67.89 MB | 66.23 MB |
| Post-Load RSS RAM (settled) | 64.12 MB | 64.16 MB |
| Peak CPU Utilization (multi-core process total) | 137.68% | 131.90% |
| Average CPU Utilization (during stress window) | 94.35% | 93.32% |
| Telemetry Samples Collected | 56 | 46 |
