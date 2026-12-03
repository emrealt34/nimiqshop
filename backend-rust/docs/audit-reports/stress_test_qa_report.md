# NimiqShop Rust Backend — Live QA, Security Regression & 1,000-VU Stress Test Report

- **Run Timestamp:** 2026-12-03 13:01:03 UTC
- **Binary Tested:** `/working_dir/c_0d5a1c40f4dd0c52/artifacts/file_generation/ttl=63d/intermediate/rust_migration/backend-rust/target/release/nimiqshop-server`
- **SQLite Pool Size:** 16 (`TEST_MODE=true`, `ALLOW_HTTP_LOCAL=true`)
- **Host CPU Cores:** 2

## 1. Functional & Security Regression Suite

**Result:** 15/15 checks passed.

| # | Check | Status | Details |
|---|---|---|---|
| 1 | Health & Strict Security Headers | **PASS** | HTTP 200 (2.04 ms), x-content-type-options=nosniff, x-frame-options=DENY, referrer-policy=strict-origin-when-cross-origin |
| 2 | Auth Challenge Issuance | **PASS** | HTTP 200, nonce_len=48 |
| 3 | Auth Hub-Login (Test Mode) | **PASS** | HTTP 200, token_issued=True |
| 4 | Auth Session Verification | **PASS** | HTTP 200, authenticated=True |
| 5 | Auth Nonce Replay Prevention (HIGH-04) | **PASS** | Replayed nonce returned HTTP 401 |
| 6 | Cross-Purpose Token Isolation (CRIT-01) | **PASS** | Active customer JWT on GET /api/admin/dashboard returned HTTP 401 |
| 7 | Auth Logout & Revoked JWT Rejection | **PASS** | Logout HTTP 200, post-logout session HTTP 401 |
| 8 | Admin Bootstrap, Login (TOTP-SHA256) & Dashboard | **PASS** | bootstrap=200, login=200, dashboard=200 |
| 9 | Admin Env Secret Redaction (CRIT-02) | **PASS** | GET /api/admin/env HTTP 200, plaintext_secret_leaked=False |
| 10 | Catalog Brands & Search (US) | **PASS** | brands=200, search(amazon)=200 |
| 11 | Market NIM Rate & FX Rates | **PASS** | nim-rate=200, fx=200 |
| 12 | Shopping & Checkout Flow (Quote -> Test-Pay -> Orders -> Track) | **PASS** | quote=200, test-pay=200, orders=200 (found=True), track=200 |
| 13 | Ratings & XSS Sanitization | **PASS** | rate=200, comments=200, summary=200, script_stripped=True, summary_payload={"count": 1, "dist": [0, 0, 0, 0, 0, 1], "sum": 5} |
| 14 | Support Ticket IDOR Protection | **PASS** | User A create=200, User B GET ticket=403 |
| 15 | Webhook HMAC Protection (H-06) | **PASS** | Unsigned POST /api/webhooks/cryptorefills returned HTTP 401 |

### Notable QA Observations
- **Address-bound challenge mismatch (`routes/auth.rs`):** When a client supplies a non-empty `address` in `POST /api/auth/challenge`, the server binds `challenge.target_user_id = Some(norm)`. However, `POST /api/auth/hub-login` calls `state.challenges.consume(&req.nonce, ChallengePurpose::Login, None)`, which fails with `TargetMismatch` (HTTP 401) because `expected_target_user_id` is `None`. Issuing an unbound challenge (`{}`) succeeds as expected. Fixing `hub_login` to pass `Some(&address)` (or allowing `None` expected target when `hub_login` validates `bound == &address` immediately after) is recommended.
- **Admin bootstrap TOTP requirement:** `POST /api/admin/auth/bootstrap` requires a non-empty Base32 `totp_secret` (>= 16 chars) and `POST /api/admin/auth/login` verifies RFC 6238 HMAC-SHA256 TOTP codes with single-use step replay protection (`HIGH-05`).

## 2. 1,000-Virtual-User Concurrent Stress Test

### Overall Telemetry

| Metric | Value |
|---|---|
| Virtual Users Simulated | 1,000 distinct valid `NQxx` addresses |
| Concurrent Workers | 100 (HTTP/1.1 keep-alive) |
| Total HTTP Requests Completed | 11,000 |
| Total Duration | 7.075 s |
| Sustained Throughput | 1,554.70 req/s |
| HTTP 2xx Responses | 11,000 |
| HTTP 4xx Responses | 0 |
| HTTP 5xx Responses | 0 |
| Transport / Other Errors | 0 |
| Error Rate | 0.0000% |
| Overall Latency (avg / p50 / p95 / p99 / max) | 59.48 / 57.28 / 115.71 / 137.50 / 248.39 ms |

### Latency Breakdown by Endpoint Category

| Category | Requests | Avg (ms) | p50 (ms) | p95 (ms) | p99 (ms) | Max (ms) |
|---|---:|---:|---:|---:|---:|---:|
| Catalog/Search | 3,000 | 66.43 | 64.26 | 122.07 | 146.87 | 248.39 |
| Auth | 2,000 | 55.30 | 54.17 | 111.39 | 133.67 | 206.40 |
| Checkout/Buy | 2,000 | 55.30 | 53.39 | 111.27 | 131.93 | 226.63 |
| Ratings/Comments | 2,000 | 60.15 | 57.24 | 114.48 | 131.71 | 177.58 |
| Activity/Presence | 2,000 | 56.75 | 54.93 | 112.74 | 133.22 | 211.22 |

## 3. Server Resource Usage (`/proc/<pid>/status` & `/proc/<pid>/stat`)

| Metric | Measured Value |
|---|---|
| Idle RSS RAM | 33.24 MB |
| Peak RSS RAM (under 1,000-VU load) | 66.23 MB |
| Post-Load RSS RAM (settled) | 64.16 MB |
| Peak CPU Utilization (multi-core process total) | 131.90% |
| Average CPU Utilization (during stress window) | 93.32% |
| Samples Collected During Stress Window | 46 |
