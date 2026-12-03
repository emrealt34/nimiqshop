# Round-2 Zero-Vulnerability Verification Audit Scorecard

- **Audit Date:** 2026-12-03
- **Rust Backend Audited:** `/working_dir/c_0d5a1c40f4dd0c52/artifacts/file_generation/ttl=63d/intermediate/rust_migration/backend-rust`
- **Frontend Audited:** `/working_dir/c_0d5a1c40f4dd0c52/artifacts/file_generation/ttl=63d/intermediate/nimiqshop/nimiqshop-cb96141803bc989922e77796b67d772394f64db9`
- **Baseline Reports:** `reports/round2_rust_security_audit.md` (25 findings) and `reports/round2_frontend_security_audit.md` (10 findings)
- **Unit Test Gate (`cargo test --workspace`):** **PASS — 99/99 tests passed** (0 failed, 0 ignored)
- **Overall Zero-Vulnerability Verdict:** **FAIL / CONDITIONAL — Blocking Remediations Still Open**

---

## Executive Summary

While 11 targeted Round-2 backend security controls and all requested frontend UI fixes (product quantity/balance calculation and storefront spacing) are present in the codebase and all **99/99 Rust workspace unit tests pass**, the repository does **not** yet pass a Zero-Vulnerability gate:

1. **Critical Backend Blockers (2):**
   - **CRIT-01 (`bootstrap_admin_once`)** adds the atomic single-admin count check, but its `INSERT INTO admin_users` statement omits the `NOT NULL UNIQUE` column `username_lower` (`schema.rs:319`), causing any runtime bootstrap call to fail with a SQLite constraint error.
   - **CRIT-02 (`commerce-orders/src/webhook.rs:118`)** is **unpatched**—it still computes `(now.timestamp() - timestamp).abs()` instead of overflow-safe `abs_diff`.
2. **Remaining Backend Audit Findings:**
   - **HIGH-03, HIGH-04, HIGH-06, HIGH-08**, **MED-05, MED-06, MED-08**, and **LOW-01, LOW-04, LOW-05, LOW-06** from `round2_rust_security_audit.md` remain unpatched, and **HIGH-05**, **MED-07**, and **LOW-02** are only partially remediated.
3. **Frontend Security Audit (`FE-01` – `FE-10`):**
   - **0/10** security findings from `round2_frontend_security_audit.md` (including `src/lib/router.tsx:307-319`, `functions/api/[[path]].js`, `AdminPage.tsx:468`, `SupportPage.tsx:44`, CSP hardening, and `UnifiedThumb.tsx`) have been applied yet. Only the UI/layout/balance fixes (`ProductPage.tsx`, `WalletBalance.tsx`, `HomePage.tsx`, `app.css`, `fixes.css`, and locale files) were modified.

---

## 1. Unit Test Verification (`cargo test --workspace`)

Command: `export PATH="$HOME/.cargo/bin:$PATH" && cargo test --workspace`

| Crate | Passed | Failed | Ignored |
|---|---:|---:|---:|
| `auth-security` | 39 | 0 | 0 |
| `catalog-market` | 8 | 0 | 0 |
| `commerce-orders` | 8 | 0 | 0 |
| `community-admin` | 22 | 0 | 0 |
| `core-domain` | 14 | 0 | 0 |
| `migrator` | 5 | 0 | 0 |
| `storage` | 3 | 0 | 0 |
| `nimiqshop-server` (unit + bin) | 0 | 0 | 0 |
| **Total** | **99** | **0** | **0** |

*Note:* Neither `bootstrap_admin_once` (CRIT-01) nor extreme `i64::MIN`/`i64::MAX` webhook timestamps (CRIT-02) are covered by unit tests, which is why the suite passes despite those defects.

---

## 2. Targeted Verification Scorecard (Checklist Items)

| ID | Target Control | Status | Verified Code Evidence & Residual Gaps |
|---|---|---|---|
| **CRIT-01** | `bootstrap_admin_once` single-admin atomic guard | **PARTIAL (BROKEN SQL)** | `crates/storage/src/repo.rs:1956-1981` wraps `SELECT COUNT(*) FROM admin_users` in `with_immediate_tx` and returns `403 Forbidden` when `count > 0`, wired in `crates/server/src/routes/auth.rs:169`. **Defect:** `repo.rs:1967` inserts `(id, username, password_hash, totp_secret, disabled, created_at)` without `username_lower`, which is `TEXT NOT NULL UNIQUE` in `crates/storage/src/schema.rs:319`. Also `auth.rs:164` does not validate `totp_secret` or require `ADMIN_BOOTSTRAP_TOKEN`. |
| **CRIT-02** | `abs_diff` overflow-safe webhook timestamp skew | **FAIL (UNPATCHED)** | `crates/commerce-orders/src/webhook.rs:118` still executes `let skew = (now.timestamp() - timestamp).abs();`. Vulnerable to debug-mode panic and release-mode `i64::MIN` replay-window bypass. |
| **HIGH-01** | `rate_limit_middleware` wired in `routes/mod.rs` | **PASS (CAVEAT)** | Implemented in `crates/server/src/routes/mod.rs:27-76` and layered at `routes/mod.rs:224` inside `cloudflare_tunnel_middleware` (so `VerifiedTunnelClient` is available). **Caveats:** `main.rs:48` does not use `into_make_service_with_connect_info::<SocketAddr>()`, so non-tunnel traffic shares the `127.0.0.1` fallback bucket; `/api/admin/auth/*` shares `RateLimitTier::Login`. |
| **HIGH-02** | Exact-host CSRF + mandatory `Origin` on cookie mutations | **PASS (CAVEAT)** | `crates/server/src/extractors.rs:31-47` (`is_allowed_origin`) extracts exact authority host (`localhost` / `127.0.0.1`), blocking `http://localhost.evil.com`. `verify_csrf_if_mutating` (`extractors.rs:85-101`) rejects missing `Origin` when `from_cookie == true` on both `AuthedUser` (L115) and `AuthedAdmin` (L161). **Minor residual:** `core-domain/src/config.rs:441-443` still uses `starts_with` prefix checks; `Sec-Fetch-Site: cross-site` is not checked. |
| **HIGH-05** | `cloudflare_tunnel_middleware` + loopback bind validation | **PARTIAL** | `cloudflare_tunnel_middleware` is wired at `routes/mod.rs:225` and `state.cloudflare_tunnel.validate_listen_addr(&config.listen_addr)` is enforced at startup in `crates/server/src/main.rs:36-39`. **Residual:** `catalog::geo_info` (`routes/catalog.rs:211`) still hardcodes `Ipv4Addr::LOCALHOST`; `state.rs:87,97` still uses `ProxyPolicy::default()` / `GeoPolicy::default()`; `headers.rs:147-175` trusts `X-Forwarded-Proto`/`CF-Visitor` unconditionally. |
| **HIGH-07** | Public `/api/activity` projection excluding PII/`ref_id` | **PASS** | `crates/server/src/routes/community.rs:200-228` explicitly projects only `id`, `kind`, `product_id`, `amount_usd`, `estimated_nim`, `status`, and `created_at`—omitting `user_id`, `ref_id`, and `address`. |
| **MED-01** | CSP in `headers.rs` + `private_no_store_middleware` | **PASS (CAVEAT)** | `crates/auth-security/src/headers.rs:110` emits `Content-Security-Policy: default-src 'none'; frame-ancestors 'none'; base-uri 'none'`. `private_no_store_middleware` is wired on `private_routes` (`routes/mod.rs:188`). **Minor residual:** `routes/mod.rs:118` uses `SecurityHeadersConfig::default()` instead of config HSTS flags; login/bootstrap routes sit outside `private_routes` (no `CDN-Cache-Control: private, no-store`). |
| **MED-02** | `AuthedUser` + ownership check on `lightning_proof` | **PASS** | `crates/server/src/routes/commerce.rs:289-300` requires `user: AuthedUser` and loads the quote via `state.storage.get_quote_for_user(&id, &user.user_id)?`. |
| **MED-03** | Webhook replay dedup + terminal status regression guard | **PASS (CAVEAT)** | `crates/server/src/routes/commerce.rs:506-530` adds bounded `seen_webhooks` dedup (10k cap, 600s TTL) and skips updates when `quote.status` is `fulfilled`, `delivered`, or `refunded`. **Caveat:** Dedup is in-memory only and `storage::update_quote_status` (`repo.rs:806-854`) still allows arbitrary transitions if called elsewhere (or out of `expired`/`failed`). |
| **MED-04** | Atomic bounded TOTP replay guard | **PASS (CAVEAT)** | `crates/server/src/routes/auth.rs:206-225` uses atomic `DashMap::entry(...).and_modify(...).or_insert(step)` with a 10,000-entry retention cap. **Caveat:** In-memory only (lost on restart) and records `now_unix / 30` rather than the matched skew step. |
| **MED-07** | Generic error messages without internal leakage | **PARTIAL** | `commerce.rs:504` (`cryptorefills_webhook`) now returns generic `"webhook verification failed"`. **Residual:** `admin.rs:182` (`admin_reset`) still leaks `e.to_string()` (exposing expected confirmation phrase) and `catalog.rs:28,34,52,76,89,181,189,212` still forward domain error `Display` strings. |
| **MED-09** | Support ticket `order_id` ownership + non-empty reply | **PASS** | `crates/server/src/routes/community.rs:388-392` verifies `order_id` ownership via `get_order_for_user(oid.trim(), &user.user_id)?`, and `community.rs:451-453` rejects empty sanitized messages (`clean.is_empty()`). |
| **LOW-02** | Real IP/UA in `AuditEntry` | **PARTIAL** | `AuthedAdmin` (`extractors.rs:172-183`) populates `client_ip` and sanitized `user_agent`, recorded in `admin_update_margin`, `admin_update_cashback`, and `admin_reset` (`admin.rs:58-59, 97-98, 188-189`). **Residual:** `admin_set_rating_comments`, `admin_update_catalog_rules`, `admin_bootstrap`, and `admin_login` still write no audit entries. |
| **LOW-03** | Strict operational allowlist in `admin_list_env` | **PASS** | `crates/server/src/state.rs:188-212` replaces `std::env::vars()` with a strict 11-key operational `ALLOWLIST` filtered through `filter_env_vars`. |
| **FE-UI** | Product quantity balance fix & storefront spacing | **PASS** | `src/components/product/ProductPage.tsx:983` passes single-unit `targetNim={unitProductNIM()}` and `quantity={qty}` to `<WalletBalance />`; `src/components/wallet/WalletBalance.tsx:165-186` computes max affordable units from single-unit price while evaluating shortfall/tight against `targetNim * selectedQty`. Storefront/card spacing & responsive polish verified in `src/styles/fixes.css:4563-4621`, `src/styles/app.css:3363-3390`, `HomePage.tsx`, and all 6 locale files. |
| **FE-SEC** | Frontend security fixes (`src/lib/router.tsx`, `FE-01`–`FE-10`) | **FAIL (UNPATCHED)** | `src/lib/router.tsx:307-319` still assigns `window.location.href = url.href` without protocol or same-origin validation. None of `FE-01` through `FE-10` from `round2_frontend_security_audit.md` have been patched yet. |

---

## 3. Full Cross-Check of Remaining Audit Findings

### Rust Backend (`round2_rust_security_audit.md`) — Unpatched Items
- **HIGH-03 (`OPEN`)**: `crates/core-domain/src/config.rs:141` still uses hardcoded `"test-only-ephemeral-jwt-secret-0123456789abcdef"` when `TEST_MODE=true`.
- **HIGH-04 (`OPEN`)**: `crates/server/src/routes/auth.rs:28-36, 86` still skips Ed25519 verification in `test_mode` if either `public_key` or `signature` is empty (`&&`), and allows unbound login challenges.
- **HIGH-06 (`OPEN`)**: `crates/server/src/routes/community.rs:57-74` still fabricates synthetic `tx-<uuid>`, skips on-chain `verify_rating_tx`, and passes `max_ratings: 100_000`.
- **HIGH-08 (`OPEN`)**: `crates/server/src/routes/commerce.rs:169, 217` still uses `.unwrap_or(Micros::ZERO)`, hardcodes batch pricing (`* 25.0`), and does not wire `LimitGuard` or `x-idempotency-key`.
- **MED-05 (`OPEN`)**: `crates/community-admin/src/poolstake.rs` still does not use `OsRng` for invite tokens.
- **MED-06 (`OPEN`)**: `crates/server/src/routes/mod.rs:187` still maps `DELETE /api/admin/test-accounts/{address}` to `admin_stub_id` (`{"ok": true}`), and `admin_reset` still performs no data deletion.
- **MED-08 (`OPEN`)**: `crates/server/src/routes/community.rs:315-322` still creates random `anon-<uuid>` per heartbeat (partially mitigated by `RateLimitTier::Presence`).
- **LOW-01 (`OPEN`)**: `crates/commerce-orders/src/limits.rs:231,401,415,423,432` still uses `.expect("LimitGuard mutex poisoned")`; `poolstake.rs:195` still uses `.unwrap()`.
- **LOW-04 (`OPEN`)**: `crates/auth-security/src/password.rs:26` still sets `p=1` in `DUMMY_ADMIN_PASSWORD_HASH`.
- **LOW-05 (`OPEN`)**: JWT denylist remains in-memory only.
- **LOW-06 (`OPEN`)**: `crates/server/src/routes/commerce.rs:303-320` (`user_test_pay`) still lacks `awaiting_payment` pre-check and single-transaction atomicity.

### Frontend & Cloudflare Pages Proxy (`round2_frontend_security_audit.md`) — Unpatched Items
- **FE-01 (`OPEN`, High)**: `functions/api/[[path]].js:36-44, 74-76` — `country` not validated against `/^[A-Z]{2}$/`, `decodeURIComponent` outside `try/catch`, unvalidated JSON cached at edge.
- **FE-02 (`OPEN`, Medium)**: `functions/api/[[path]].js:122-176` — unvalidated `Connection` header tokens, encoded path traversal forwarded, missing `X-Nimshop-Proxy-Secret`.
- **FE-03 (`OPEN`, Medium)**: `functions/api/[[path]].js:211-217` — uncaught `new URL(location, target)` and unvalidated non-`/api/` 3xx `Location` pass-through.
- **FE-04 (`OPEN`, Medium)**: `public/_headers:39`, `src/layouts/Base.astro:161-173`, `integrations/csp-inline-hashes.mjs:217-222` — broad `img-src https:`, testnet Hub origins in production CSP, non-fatal hash drift warning.
- **FE-05 (`OPEN`, Medium)**: `src/components/admin/AdminPage.tsx:468`, `src/components/support/SupportPage.tsx:44`, `src/lib/router.tsx:307-319` — unvalidated `href` / `window.location.href` sinks.
- **FE-06 (`OPEN`, Low)**: `src/lib/pay.ts:344-369`, `src/lib/miniapp.ts:140-158` — missing `lightning:` / same-origin scheme validation.
- **FE-07 (`OPEN`, Low)**: `src/components/ui/UnifiedThumb.tsx:53-58` — unvalidated `bgColor` interpolated into CSS `background`.
- **FE-08 (`OPEN`, Low)**: `src/i18n/index.tsx:377`, `src/lib/session.ts:211-233` — missing `Secure` cookie flag on HTTPS and incomplete `localStorage` purge on `signOut()`.
- **FE-09 (`OPEN`, Low)**: `src/lib/format.ts:183-208`, `src/layouts/Base.astro:310` — missing mXSS drop tags (`NOSCRIPT`, `NOEMBED`, `NOFRAMES`, `XMP`, `TITLE`), `http:` images allowed, prototype-chain lookup in `resolveKey`.
- **FE-10 (`OPEN`, Low)**: `astro.config.mjs:32, 76, 79` — `allowedHosts: true` on dev/preview servers.

---

## 4. Immediate Remediation Priority Before Sign-Off

1. **Fix `CRIT-01` SQL column bug** in `crates/storage/src/repo.rs:1967`: include `username_lower` in the `INSERT INTO admin_users` column list and add a unit test exercising `bootstrap_admin_once` (first call succeeds, second returns `403`).
2. **Patch `CRIT-02`** in `crates/commerce-orders/src/webhook.rs:118`: reject `timestamp <= 0` and compute `now.timestamp().abs_diff(timestamp)` with a regression test for `i64::MIN` and `i64::MAX`.
3. **Patch `FE-01` – `FE-05`** in the frontend (`functions/api/[[path]].js`, `src/lib/router.tsx`, `AdminPage.tsx`, `SupportPage.tsx`, CSP headers/meta) before production deployment.
4. **Address remaining High backend items (`HIGH-03`, `HIGH-04`, `HIGH-06`, `HIGH-08`)** and wire `ConnectInfo<SocketAddr>` in `crates/server/src/main.rs:48` so non-tunnel rate limiting and `geo_info` use real peer IPs.
