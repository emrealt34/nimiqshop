# Round-2 Defensive Security Audit — `backend-rust`

- **Target Codebase**: `/working_dir/c_0d5a1c40f4dd0c52/artifacts/file_generation/ttl=63d/intermediate/rust_migration/backend-rust`
- **Crates Audited (7/7)**:
  - `crates/server/src/*`
  - `crates/auth-security/src/*`
  - `crates/storage/src/*`
  - `crates/core-domain/src/*`
  - `crates/commerce-orders/src/*`
  - `crates/community-admin/src/*`
  - `crates/catalog-market/src/*`
- **Audit Date**: 2026-12-03
- **Scope**: Defensive source-code review for authentication/authorization flaws, un-wired security middleware, CSRF/CORS/CSP/caching posture, proxy header trust boundaries, cryptographic & integer safety, SQLite query safety, error leakage, and runtime panic paths.

---

## Executive Summary

| Severity | Count | Key Themes |
|---|---:|---|
| **Critical** | 2 | Unauthenticated multi-admin creation on `/api/admin/auth/bootstrap`; signed integer overflow in webhook timestamp skew check (release-mode replay-window bypass / debug panic) |
| **High** | 8 | Un-wired `rate_limiter`, un-wired `LimitGuard`, customer CSRF missing + admin CSRF `Origin`-omission & `localhost` prefix bypass, hardcoded `TEST_MODE` JWT secret, `hub_login` test-mode bypass, un-wired `ProxyPolicy`/`GeoPolicy` + hardcoded loopback in `geo_info`, unverified on-chain ratings with `max_ratings: 100_000`, public `/api/activity` PII/`ref_id` leakage |
| **Medium** | 9 | Missing CSP & un-wired `private_no_store_middleware`, unauthenticated `POST /api/quotes/{id}/lightning-proof`, webhook status regression, TOTP replay TOCTOU & unbounded map, non-CSPRNG `StakeLinkManager` invite tokens, misleading `admin_stub_*` / `admin_reset` `{"ok": true}` stubs, error detail leakage, unauthenticated `/api/presence` flood, unverified support ticket `order_id` & empty replies |
| **Low** | 6 | `LimitGuard` poisoned-mutex `.expect()` panic paths, empty IP/UA & missing admin audit entries, `admin_list_env` host env dump with blocklist redaction, `DUMMY_ADMIN_PASSWORD_HASH` parallelism mismatch (`p=1` vs `p=2`), volatile in-memory JWT denylist & un-wired cookie config, non-atomic `user_test_pay` |
| **Total** | **25** | |

---

## Critical Findings

### CRIT-01: Unauthenticated `POST /api/admin/auth/bootstrap` Allows Creating Arbitrary Additional Admin Accounts
- **Location**:
  - `crates/server/src/routes/auth.rs:145-174` (`admin_bootstrap`)
  - `crates/storage/src/repo.rs:1955-1995` (`Storage::create_admin_user`)
- **Vulnerability**:
  `POST /api/admin/auth/bootstrap` is publicly exposed without authentication and never checks whether an administrator account already exists. In `crates/storage/src/repo.rs:1966-1978`, `create_admin_user` only rejects a duplicate `username_lower` (`SELECT id FROM admin_users WHERE username_lower = ?1`), not a non-empty `admin_users` table. Any unauthenticated remote caller can submit a fresh `username`, `password`, and `totp_secret` at any time—even in production after initial setup—and immediately obtain full admin credentials. Additionally, `admin_bootstrap` does not validate `req.totp_secret` with `auth_security::validate_totp_secret`.
- **Remediation Patch**:
  1. Add an atomic `bootstrap_first_admin` method in `crates/storage/src/repo.rs` using `with_immediate_tx`:
  ```rust
  pub fn bootstrap_first_admin(&self, admin: &AdminUser) -> AppResult<()> {
      let username_lower = admin.username.trim().to_ascii_lowercase();
      if username_lower.is_empty() || admin.password_hash.is_empty() || admin.totp_secret.is_empty() {
          return Err(AppError::BadRequest("admin identity is incomplete".into()));
      }
      self.with_immediate_tx(|tx| {
          let existing_count: i64 = tx
              .query_row("SELECT COUNT(*) FROM admin_users", [], |r| r.get(0))
              .map_err(map_sql_err)?;
          if existing_count > 0 {
              return Err(AppError::Forbidden("admin bootstrap is closed".into()));
          }
          tx.execute(
              "INSERT INTO admin_users (id, username_lower, username, password_hash, totp_secret, disabled, created_at)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
              params![
                  admin.id,
                  username_lower,
                  admin.username.trim(),
                  admin.password_hash,
                  admin.totp_secret,
                  bool_to_int(admin.disabled),
                  fmt_dt(admin.created_at),
              ],
          )
          .map_err(map_sql_err)?;
          Ok(())
      })
  }
  ```
  2. In `crates/server/src/routes/auth.rs:145-174`, validate `req.totp_secret` with `auth_security::validate_totp_secret(&req.totp_secret)`, call `state.storage.bootstrap_first_admin(&admin)?`, write an audit entry, and require an explicit one-time `ADMIN_BOOTSTRAP_TOKEN` header in non-local environments (rejecting with `403 Forbidden` if unset).

---

### CRIT-02: Signed Integer Overflow in Webhook Timestamp Skew Check Causes Release-Mode Replay-Window Bypass & Debug-Mode Panic
- **Location**: `crates/commerce-orders/src/webhook.rs:118-124`
- **Vulnerability**:
  ```rust
  let skew = (now.timestamp() - timestamp).abs();
  if skew > self.config.max_timestamp_skew_secs { ... }
  ```
  `timestamp` is parsed directly from the untrusted `x-timestamp` HTTP header as `i64`.
  - In **debug builds**, extreme values (e.g., `i64::MIN` or `i64::MAX`) trigger a signed integer overflow panic, crashing the handler task.
  - In **release builds** (wrapping two's-complement arithmetic), if `now.timestamp().wrapping_sub(timestamp) == i64::MIN`, `.abs()` wraps back to `i64::MIN` (negative). The check `skew > self.config.max_timestamp_skew_secs` (`-9223372036854775808 > 300`) evaluates to `false`, completely bypassing the replay-window check.
- **Remediation Patch**:
  Replace lines 118–124 in `crates/commerce-orders/src/webhook.rs` with overflow-free unsigned `abs_diff`:
  ```rust
  if timestamp <= 0 {
      return Err(WebhookError::InvalidTimestamp);
  }
  let max_skew = self.config.max_timestamp_skew_secs.max(0) as u64;
  let skew = now.timestamp().abs_diff(timestamp);
  if skew > max_skew {
      return Err(WebhookError::TimestampOutOfRange {
          skew_secs: i64::try_from(skew).unwrap_or(i64::MAX),
          max_skew_secs: self.config.max_timestamp_skew_secs,
      });
  }
  ```

---

## High Findings

### HIGH-01: `state.rate_limiter` Is Never Wired as Axum Middleware on Any Route
- **Location**:
  - `crates/server/src/state.rs:32, 82, 124`
  - `crates/server/src/routes/mod.rs:53-153`
  - `crates/server/src/main.rs:41`
- **Vulnerability**:
  `TieredRateLimiter` is constructed in `AppState::new` (with defaults, ignoring `AppConfig::rate_limit_per_minute` and `rate_limit_burst`) but is never attached as an Axum middleware layer or called in any route handler. Every endpoint—including Argon2id-backed `/api/admin/auth/login` (CPU/RAM DoS and credential stuffing), `/api/auth/challenge`, `/api/quotes`, `/api/webhooks/cryptorefills`, and `/api/presence`—has zero rate limiting. Additionally, `crates/server/src/main.rs:41` calls `axum::serve(listener, app)` instead of `app.into_make_service_with_connect_info::<SocketAddr>()`, so middleware cannot extract the real TCP peer IP.
- **Remediation Patch**:
  1. In `crates/server/src/main.rs:41`:
  ```rust
  axum::serve(
      listener,
      app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
  )
  ```
  2. Add a rate-limiting middleware in `crates/server/src/routes/mod.rs` that resolves the client IP via `auth_security::resolve_client_ip(connect_info.ip(), req.headers(), &state.proxy_policy)`, maps the path/method to `RateLimitTier` (`AdminLogin` for `/api/admin/auth/login` and `/bootstrap`, `Login` for `/api/auth/*`, `Checkout` for `POST /api/quotes*`, `Webhook` for `/api/webhooks/*`, `Support` for `/api/support/*`, `Presence` for `/api/presence`, `Admin` for `/api/admin/*`, `Write` for other mutating routes), checks `state.rate_limiter.check_tier(tier, &ip_str)`, and returns `AppError::RateLimited` (`429` + `Retry-After`) when limited. Mount it with `.layer(middleware::from_fn_with_state(state.clone(), rate_limit_middleware))`.

---

### HIGH-02: Missing Customer CSRF Protection, Admin `Origin`-Omission Bypass, and `localhost` Prefix Bypass
- **Location**:
  - `crates/server/src/extractors.rs:29-62, 64-92, 108-140`
  - `crates/core-domain/src/config.rs:432-452`
- **Vulnerability**:
  1. **No CSRF check on customer routes**: `AuthedUser` (`extractors.rs:64-92`) accepts the `nimshop_session` cookie but performs no CSRF origin check on any customer state-changing endpoint (`POST /api/quotes`, `POST /api/quotes/batch`, `POST /api/quotes/{id}/rate`, `POST /api/support/tickets`, `PUT /api/account/notifications`, `POST /api/auth/logout`).
  2. **Admin CSRF bypassed when `Origin` is omitted**: `AuthedAdmin` (`extractors.rs:126-139`) wraps the check in `if let Some(origin) = ...`. A cookie-authenticated mutating request without an `Origin` header skips CSRF verification entirely.
  3. **Origin / URL prefix bypass**: `extractors.rs:134-135` and `config.rs:441-443` check `origin.starts_with("http://localhost") || origin.starts_with("http://127.0.0.1")` without verifying a delimiter (`:` or end-of-string). Origins such as `http://localhost.attacker.example` or `http://127.0.0.1.attacker.example` match when `allow_http_local` is enabled.
- **Remediation Patch**:
  1. Update `extract_bearer_or_cookie` to return `Option<(String, AuthTransport)>` where `enum AuthTransport { Bearer, Cookie }`.
  2. Enforce a shared `verify_csrf_origin(parts: &Parts, cfg: &AppConfig)` helper on **both** `AuthedUser` and `AuthedAdmin` whenever `transport == AuthTransport::Cookie` and `parts.method` is non-safe (`POST | PUT | DELETE | PATCH`):
     - Reject if `Sec-Fetch-Site` is `"cross-site"`.
     - Require `Origin` header (or extract scheme+host+port from `Referer` if `Origin` is absent); reject with `403 Forbidden` if both are missing.
     - Validate strict equality against `allowed_origins`, `frontend_url`, or exact loopback origin (`is_exact_http_local_origin(origin)` checking `origin == "http://localhost" || origin.starts_with("http://localhost:")` with numeric port, and likewise for `127.0.0.1` and `[::1]`).
  3. Apply the same exact-host check in `crates/core-domain/src/config.rs:432-452` (`validate_url_scheme`).

---

### HIGH-03: Hardcoded Static Fallback `JWT_SECRET` in `TEST_MODE` Allows Forging User & Admin JWTs
- **Location**:
  - `crates/core-domain/src/config.rs:139-143`
  - `crates/server/src/state.rs:61-65`
- **Vulnerability**:
  When `TEST_MODE=true` and `JWT_SECRET` is unset, `config.rs:141` sets `jwt_secret` to the hardcoded literal `"test-only-ephemeral-jwt-secret-0123456789abcdef"`. `state.rs:65` then deterministically derives `admin_secret` as `"admin-domain-sep::" + jwt_secret`. Any staging/QA server running with `TEST_MODE=true` without an explicit `JWT_SECRET` is trivially compromised by forging HS256 JWTs for both customers and admins.
- **Remediation Patch**:
  Replace `config.rs:141` with CSPRNG generation via `rand::rngs::OsRng` (32 random bytes hex-encoded to 64 chars) so ephemeral test secrets are unique per process, and log a startup warning. Do the same for `admin_session_secret` in `state.rs:61-65` when unset in `test_mode` (and fail closed in production if `ADMIN_SESSION_SECRET` is unset or equals `JWT_SECRET`).

---

### HIGH-04: `hub_login` Signature Bypass in `TEST_MODE` & Unbound Challenge Handling Bug
- **Location**:
  - `crates/server/src/routes/auth.rs:28-36, 74-94`
  - `crates/auth-security/src/challenge.rs:190-194`
- **Vulnerability**:
  1. In `auth.rs:86`:
     ```rust
     if !state.config.test_mode || (!req.public_key.is_empty() && !req.signature.is_empty())
     ```
     When `test_mode == true`, omitting either `public_key` OR `signature` skips Ed25519 signature verification completely—allowing login as *any* Nimiq address without owning its private key. Even providing a valid `public_key` with an empty `signature` bypasses verification due to `&&`.
  2. In `auth_challenge` (`auth.rs:28-36`), an empty `req.address` issues a challenge with `target_user_id: None`, but `hub_login` (`auth.rs:77`) unconditionally calls `consume(&req.nonce, ChallengePurpose::Login, Some(&address))`, which `ChallengeStore::consume` (`challenge.rs:190-194`) rejects as `TargetMismatch` for `(None, Some(_))`.
- **Remediation Patch**:
  1. Require `address` in `auth_challenge` so every login challenge is strictly bound to a validated Nimiq address.
  2. In `hub_login`, always verify Ed25519 signatures unless `state.config.test_mode && state.config.allow_http_local && state.storage.is_test_account(&address).unwrap_or(false)` AND both `public_key` and `signature` are explicitly empty (change `&&` to `||` so partial credentials are never accepted).

---

### HIGH-05: Cloudflare Tunnel / Proxy Header Trust Boundary Un-Wired (`geo_info` Hardcodes Loopback)
- **Location**:
  - `crates/server/src/routes/catalog.rs:198-214`
  - `crates/server/src/state.rs:83, 93`
  - `crates/auth-security/src/headers.rs:146-174`
- **Vulnerability**:
  1. `AppState::new` initializes `ProxyPolicy::default()` (`trust_proxy: false`) and `GeoPolicy::default()` (`trust_proxy: false`) without wiring `config.trust_proxy`, `config.trusted_proxy_cidrs`, Cloudflare mode, or `X-Nimshop-Proxy-Secret`.
  2. `catalog::geo_info` (`catalog.rs:211`) hardcodes `IpAddr::V4(Ipv4Addr::LOCALHOST)` as the remote peer IP and forwards raw client-supplied `cf-ipcountry` and `cf-ray` headers. If `GeoPolicy.trust_proxy` is enabled without fixing this call site, *every* internet client appears to come from loopback (`127.0.0.1`) and can spoof `CF-IPCountry`, `CF-Ray`, and `X-Forwarded-For`.
  3. `headers.rs:146-174` (`request_was_https`) trusts `X-Forwarded-Proto: https` and `CF-Visitor` from any peer regardless of `ProxyPolicy`.
- **Remediation Patch**:
  1. Construct `ProxyPolicy` and `GeoPolicy` in `AppState::new` from `AppConfig` (`trust_proxy`, parsed `trusted_proxy_cidrs`, `PROXY_HEADER_MODE`, `PROXY_SHARED_SECRET`) and call `proxy_policy.validate().expect(...)` at startup.
  2. Extract `ConnectInfo(addr): ConnectInfo<SocketAddr>` in `catalog::geo_info` and pass `addr.ip()` (plus `x-forwarded-for`, `cf-connecting-ip`, `cf-connecting-ipv6`, and `x-nimshop-proxy-secret`) to `state.geo.resolve(...)`.
  3. Gate `X-Forwarded-Proto` / `CF-Visitor` trust in `request_was_https` behind `ProxyPolicy::trusts(peer_ip)`.

---

### HIGH-06: Unverified On-Chain Ratings & `max_ratings: 100_000` Allow Reputation Manipulation
- **Location**: `crates/server/src/routes/community.rs:25-82`
- **Vulnerability**:
  `submit_rating_common` checks that the order/quote belongs to `user.user_id` (and `storage::apply_rating` checks delivery status), but:
  - It **never verifies** `req.tx_hash` on-chain (does not call `community_admin::ratings::verify_rating_tx` or bind to an active `RatingIntent`).
  - If `req.tx_hash` is empty, lines 57–61 fabricate a random `format!("tx-{}", uuid::Uuid::new_v4())`.
  - Line 71 passes `max_ratings: 100_000` instead of `community_admin::ratings::MAX_RATINGS_PER_ORDER` (`5`).
  Any user with a single delivered purchase can submit up to 100,000 fake ratings (alternating star values or comments to pass the `rating_repeat` check), completely distorting the public rating aggregate and comments feed.
- **Remediation Patch**:
  Set `max_ratings: community_admin::ratings::MAX_RATINGS_PER_ORDER` (`5`), reject empty/malformed `tx_hash` (must be 64 hex chars), verify the transaction against Nimiq RPC using `verify_rating_tx` against the stored `RatingIntent` (only allowing synthetic tx hashes when `state.config.test_mode` is true for test-mode quotes), and pass `intent_key: Some(format!("{kind}:{target_id}"))` so the intent is atomically consumed.

---

### HIGH-07: Public `GET /api/activity` Leaks Internal `user_id`, Order/Quote `ref_id`s, and Anonymous Buyer Addresses
- **Location**:
  - `crates/server/src/routes/community.rs:200-213`
  - `crates/storage/src/repo.rs:1296-1320, 2511-2529`
- **Vulnerability**:
  `GET /api/activity` is unauthenticated and serializes raw `ActivityItem` records directly. Every entry exposes `user_id`, `ref_id` (the private order or quote UUID), and `address` (without masking when `anonymous == true`). Because `/api/track/{id}` and `/api/quotes/{id}/lightning-proof` are unauthenticated and keyed only by quote/order ID, leaking `ref_id` exposes private purchase tracking records and de-anonymizes anonymous buyers.
- **Remediation Patch**:
  Map `ActivityItem` to a dedicated `PublicActivityItem` struct in `community::list_activity` that omits `user_id` and `ref_id`, and sets `address: None` whenever `item.anonymous` is `true` (or masks non-anonymous addresses to prefix/suffix).

---

### HIGH-08: Un-Wired `LimitGuard`, Missing `Idempotency-Key` Enforcement, Hardcoded Batch Pricing & Silent `$0` Fallback
- **Location**:
  - `crates/server/src/state.rs:95-104`
  - `crates/server/src/routes/commerce.rs:138-248, 371-413`
- **Vulnerability**:
  1. `state.limit_guard` is initialized in `AppState::new` but never called in `commerce.rs`. Per-email spending limits (`email_per_order_limit`, `email_daily_limit`, `email_monthly_limit`) and `x-idempotency-key` deduplication are never enforced on `POST /api/quotes` or `POST /api/quotes/batch`.
  2. `create_quote_batch` (`commerce.rs:216-237`) hardcodes `total_usd = (norm.total_units as f64) * 25.0` and `estimated_nim = total_usd / 0.002` instead of pricing each line via `state.market.compute_quote_price`.
  3. `commerce.rs:169, 217, 380` convert floats using `Micros::from_f64_rounded(...).unwrap_or(Micros::ZERO)`. In Rust, `f64::NAN.clamp(1.0, 500.0)` evaluates to `NaN` (`test_buy` line 380), silently creating a `$0` (`Micros::ZERO`) quote/order instead of returning `400 Bad Request`.
- **Remediation Patch**:
  1. Extract and validate `x-idempotency-key` via `commerce_orders::validate_idempotency_key`, store it on `Quote.idempotency_key`, and enforce per-email limits inside `create_quote_with_limits` (persisted in SQLite so limits survive restarts and avoid `LimitGuard`'s unbounded in-memory maps).
  2. Price every batch item via `state.market.compute_quote_price` using integer `Micros::checked_add`.
  3. Replace `.unwrap_or(Micros::ZERO)` with `.map_err(|_| AppError::validation("price_usd", "invalid monetary amount"))?` and reject `!req.price_usd.is_finite() || req.price_usd <= 0.0`.

---

## Medium Findings

### MED-01: Missing `Content-Security-Policy` Header & Un-Wired `private_no_store_middleware`
- **Location**:
  - `crates/auth-security/src/headers.rs:98-144`
  - `crates/server/src/routes/mod.rs:51, 148`
- **Vulnerability**:
  - `security_headers_middleware` does not emit a `Content-Security-Policy` header.
  - `private_no_store_middleware` (`headers.rs:135-144`), which sets `Cache-Control: no-store` AND `CDN-Cache-Control: private, no-store`, is never wired in `routes/mod.rs`. Private endpoints (`/api/auth/*`, `/api/admin/*`, `/api/quotes*`, `/api/orders*`, `/api/account/*`, `/api/support/*`, `/api/cashback/me`, `/api/wallet/balance`) lack `CDN-Cache-Control: private, no-store` and `Vary: Cookie, Authorization`.
  - `routes/mod.rs:51` uses `SecurityHeadersConfig::default()`, ignoring `AppConfig::hsts` and `AppConfig::hsts_preload`.
- **Remediation Patch**:
  Add `content_security_policy: String` (defaulting to `"default-src 'none'; frame-ancestors 'none'; base-uri 'none'"`) to `SecurityHeadersConfig` and emit `header::CONTENT_SECURITY_POLICY` in `security_headers_middleware`. Build `SecurityHeadersConfig` from `state.config.hsts` / `state.config.hsts_preload`, and split private/admin routes into a nested `Router` layered with `middleware::from_fn(auth_security::private_no_store_middleware)` (also setting `Vary: Cookie, Authorization`).

---

### MED-02: Unauthenticated `POST /api/quotes/{id}/lightning-proof` Missing `AuthedUser` & Ownership Check
- **Location**:
  - `crates/server/src/routes/mod.rs:87`
  - `crates/server/src/routes/commerce.rs:289-299`
- **Vulnerability**:
  Unlike all other `/api/quotes/{id}/*` endpoints, `POST /api/quotes/{id}/lightning-proof` routes to `commerce::lightning_proof`, which does not require `AuthedUser` and reads `state.storage.get_quote(&id)` without verifying ownership.
- **Remediation Patch**:
  Split `POST /api/quotes/{id}/lightning-proof` into an authenticated handler requiring `user: AuthedUser`, calling `state.storage.get_quote_for_user(&id, &user.user_id)?`, and validating the submitted proof via `QuoteValidator::validate_lightning_proof`.

---

### MED-03: Webhook Handler Allows Status Regression & Lacks Replay Deduplication
- **Location**:
  - `crates/server/src/routes/commerce.rs:505-517`
  - `crates/storage/src/repo.rs:806-854`
- **Vulnerability**:
  `cryptorefills_webhook` calls `storage.update_quote_status`, which unconditionally overwrites `quote.status`. An out-of-order or replayed webhook within the 300-second window can regress a `fulfilled` or `refunded` quote back to `delivering` or `expired`.
- **Remediation Patch**:
  Enforce monotonic state transitions inside `update_quote_status` (rejecting transitions out of terminal states `fulfilled`, `refunded`, `expired`, `failed` unless `fulfilled -> refunded`) using `OrderStateMachine::can_transition`, and record processed webhook `(order_id, status, timestamp)` or signature digests in a bounded replay cache/table.

---

### MED-04: `admin_login` TOTP Replay Guard Has TOCTOU Race, Unbounded Map & Skew-Step Gap
- **Location**:
  - `crates/server/src/routes/auth.rs:199-214`
  - `crates/server/src/state.rs:41, 132`
- **Vulnerability**:
  1. `totp_used_steps.get(...)` followed by `totp_used_steps.insert(...)` has a TOCTOU race: two concurrent requests with the same TOTP code can both pass before either inserts.
  2. `verify_totp_sha256` accepts `step - 1`, `step`, and `step + 1`, but `admin_login` always records `step` instead of the *matched* step; a code from `step + 1` can be replayed once the clock advances to `step + 1`.
  3. `totp_used_steps` is in-memory (lost on restart) and unbounded.
- **Remediation Patch**:
  Have `verify_totp_sha256` return `Option<i64>` (the matched time step), and persist `last_totp_step` atomically on `admin_users` in SQLite (`UPDATE admin_users SET last_totp_step = ?1 WHERE id = ?2 AND last_totp_step < ?1`, checking `rows_affected == 1`).

---

### MED-05: Predictable Non-CSPRNG Invite Tokens & Missing Checksum Validation in `StakeLinkManager`
- **Location**: `crates/community-admin/src/poolstake.rs:127-140, 338-344`
- **Vulnerability**:
  `StakeLinkManager::create_invite` computes tokens as `SHA-256(user_id || acct || timestamp_nanos || invite_seq)` with no CSPRNG entropy (`OsRng`) or server secret. Additionally, `normalize_nimiq_address` (`poolstake.rs:127-140`) only checks length/prefix/alphanumeric characters without verifying the ISO 7064 mod-97-10 checksum or Nimiq base32 alphabet, and `used_nonces`/`invites` grow without bound.
- **Remediation Patch**:
  Generate 16–24 random bytes from `rand::rngs::OsRng` (hex-encoded) for invite tokens, delegate address validation to `core_domain::validate_nimiq_address`, and prune expired invites/nonces with a max-capacity cap.

---

### MED-06: Stubbed Admin & Rating Routes Return Misleading `{"ok": true}`
- **Location**:
  - `crates/server/src/routes/mod.rs:136-147`
  - `crates/server/src/routes/admin.rs:154-195, 205-211`
  - `crates/server/src/routes/community.rs:124-129, 153-158, 395-397`
- **Vulnerability**:
  12 admin routes (including `DELETE /api/admin/test-accounts/{address}`) invoke `admin_stub_ok` / `admin_stub_id`, returning `200 OK {"ok": true}` without performing the operation (and echoing unvalidated `id`). `admin_reset` logs `"admin_reset_executed"` and returns `{"ok": true}` without deleting data. `cancel_rating_intent_order` / `cancel_rating_intent_quote` return `{"ok": true}` without checking ownership or removing the intent from SQLite. Operators or clients may believe a security-critical revocation (e.g., removing a test account) succeeded when nothing changed.
- **Remediation Patch**:
  Return `StatusCode::NOT_IMPLEMENTED` (`501`) on unimplemented routes until backed by real storage methods, and implement real ownership-checked deletion for `cancel_rating_intent_*` and `DELETE /api/admin/test-accounts/{address}`.

---

### MED-07: Internal Error Detail Leakage on Webhook, Reset & Catalog Endpoints
- **Location**:
  - `crates/server/src/routes/commerce.rs:503`
  - `crates/server/src/routes/admin.rs:182`
  - `crates/server/src/routes/catalog.rs:28, 34, 52, 76, 89, 133, 160, 181, 189, 212`
- **Vulnerability**:
  - `commerce.rs:503` returns `format!("webhook verification failed: {e}")`, exposing whether `CR_WEBHOOK_KEY` is unconfigured (`NotConfigured`), exact timestamp skew, or signature mismatch.
  - `admin.rs:182` exposes `AdminError::InvalidConfirmationPhrase { expected }`, revealing the exact reset confirmation phrase in the 400 error body.
  - `catalog.rs` maps internal domain error `Display` strings directly into HTTP responses.
- **Remediation Patch**:
  Log detailed `WebhookError` / `CatalogError` / `GeoError` server-side via `tracing::warn!` and return generic client-facing messages (e.g., `AppError::Unauthorized("invalid webhook signature".into())`, `AppError::BadRequest("invalid confirmation phrase".into())`).

---

### MED-08: Unauthenticated `POST /api/presence` Allows Trivial Active-Visitor Inflation & Eviction
- **Location**: `crates/server/src/routes/community.rs:300-312`
- **Vulnerability**:
  Each unauthenticated `POST /api/presence` generates a fresh random `anon-<uuid>` and inserts it into `PresenceTracker`. Without IP-derived anonymous keys and rate limiting, a single client can flood the tracker to `max_capacity` (50,000), inflating `active_visitors` and evicting legitimate visitors.
- **Remediation Patch**:
  Derive anonymous visitor keys from a keyed hash of the resolved client IP (e.g., `HMAC-SHA256(ephemeral_key, client_ip)`) rather than a random UUID per request, and enforce `RateLimitTier::Presence` in middleware.

---

### MED-09: Support Ticket `order_id` Not Ownership-Checked & Empty Replies Permitted
- **Location**: `crates/server/src/routes/community.rs:352-393, 417-435`
- **Vulnerability**:
  - `create_support_ticket` accepts any arbitrary `req.order_id` without validating its syntax or verifying that the referenced order belongs to `user.user_id` (and bypasses `community_admin::support::validate_new_ticket`).
  - `add_support_message` (`community.rs:430-434`) does not reject empty messages after `sanitize_text` (`clean.is_empty()`) and does not enforce `SUPPORT_MESSAGE_PER_TICKET_MAX` (`500`).
- **Remediation Patch**:
  Use `community_admin::support::validate_new_ticket` and `validate_message` in `community.rs`, and when `req.order_id` is `Some(oid)`, verify ownership via `state.storage.get_order_for_user(&oid, &user.user_id)` (or `get_quote_for_user`) before creating the ticket.

---

## Low Findings

### LOW-01: Poisoned-Mutex `.expect()` Panic Paths in `LimitGuard` & Startup/Helper `unwrap()`s
- **Location**:
  - `crates/commerce-orders/src/limits.rs:231, 401, 415, 423, 432`
  - `crates/community-admin/src/poolstake.rs:195`
  - `crates/server/src/state.rs:59, 73, 99`
- **Vulnerability**:
  `LimitGuard` calls `self.state.lock().expect("LimitGuard mutex poisoned")` in 5 public methods. If any thread panics while holding the mutex, every subsequent request calling `LimitGuard` will panic (cascading DoS). `poolstake.rs:195` uses `.unwrap()` on `distinct_sources.iter().next()`.
- **Remediation Patch**:
  Recover from poisoned mutexes (`self.state.lock().unwrap_or_else(|e| e.into_inner())`) or use `parking_lot::Mutex` (which does not poison). Replace `poolstake.rs:195` with `distinct_sources.iter().next().copied().unwrap_or(StakeSource::Unknown)`.

---

### LOW-02: Admin Audit Entries Record Empty IP/User-Agent & Missing Audit Trails on Admin Mutations
- **Location**:
  - `crates/server/src/routes/admin.rs:54-62, 93-101, 126-133, 143-152, 184-192`
  - `crates/server/src/routes/auth.rs:145-174, 184-230`
- **Vulnerability**:
  `admin_update_margin`, `admin_update_cashback`, and `admin_reset` hardcode `ip: String::new(), user_agent: String::new()`. Meanwhile, `admin_set_rating_comments`, `admin_update_catalog_rules`, `admin_bootstrap`, and `admin_login` (both successes and failures) write no audit entries at all.
- **Remediation Patch**:
  Extract resolved client IP and `User-Agent` (truncated to 256 chars) in an extractor/middleware and record them on all admin mutations and authentication events.

---

### LOW-03: `admin_list_env` Dumps All Host `std::env::vars()` With Blocklist Redaction
- **Location**:
  - `crates/server/src/state.rs:181-200`
  - `crates/community-admin/src/admin.rs:20-39, 330-356`
- **Vulnerability**:
  `safe_env_list()` enumerates every OS environment variable (`std::env::vars()`) and relies on substring blocklisting (`SECRET_KEY_PATTERNS`). Embedded credentials inside URL variables (e.g., `NIMIQ_RPC_URL=https://user:pass@host`, `HTTP_PROXY`) or non-matching secret variable names (`TOTP`, `BEARER`, `SALT`, `HASH`) would be exposed in plaintext.
- **Remediation Patch**:
  Switch `safe_env_list()` to an explicit allowlist of known non-sensitive `AppConfig` keys (plus masked status booleans for sensitive keys) and scrub userinfo (`user:pass@`) from any URL values.

---

### LOW-04: `DUMMY_ADMIN_PASSWORD_HASH` Uses `p=1` While Real Hashes Use `p=2`
- **Location**: `crates/auth-security/src/password.rs:25-26, 78-80`
- **Vulnerability**:
  `Argon2Policy::default()` hashes real admin passwords with `m=65536,t=3,p=2`, whereas `DUMMY_ADMIN_PASSWORD_HASH` uses `m=65536,t=3,p=1`. On multi-core hosts, `verify_password_or_dummy` can exhibit a measurable latency difference between existing and non-existent usernames.
- **Remediation Patch**:
  Update `DUMMY_ADMIN_PASSWORD_HASH` to `m=65536,t=3,p=2` so dummy verification matches the default Argon2id parameters identically.

---

### LOW-05: In-Memory JWT Revocation Denylist Lost on Restart & Cookie Flags Un-Wired
- **Location**:
  - `crates/auth-security/src/jwt.rs:116-194`
  - `crates/server/src/routes/auth.rs:97-110, 216-230`
  - `crates/core-domain/src/config.rs:261-267`
- **Vulnerability**:
  `TokenDenylist` is purely in-memory, so revocations from `/api/auth/logout` and `/api/admin/auth/logout` are lost upon process restart (even though `crates/storage/src/schema.rs:70-81` already defines a `sessions` table with `revoked_at`). Additionally, `AppConfig`'s `session_cookie_secure`, `admin_cookie_secure`, `session_cookie_same_site`, and `session_cookie_domain` are never used because login handlers do not emit `Set-Cookie` headers.
- **Remediation Patch**:
  Persist revoked `jti` entries (with `expires_at`) in SQLite `sessions` (loading active revocations into `TokenDenylist` at startup or checking SQLite on admin tokens), and if cookie auth is used by the frontend, emit `Set-Cookie` with `HttpOnly; Path=/; Secure` (from config) and `SameSite` (from config).

---

### LOW-06: `user_test_pay` Missing Status Pre-Check & Non-Atomic Multi-Table Write
- **Location**: `crates/server/src/routes/commerce.rs:302-355`
- **Vulnerability**:
  `user_test_pay` calls `update_quote_status(..., "fulfilled", ...)` before `create_order` without verifying `quote.status == "awaiting_payment"` and without wrapping quote update + order creation + activity insertion in a single transaction.
- **Remediation Patch**:
  Reject `user_test_pay` if `quote.status != "awaiting_payment"` (`AppError::Conflict`), and execute quote fulfillment + order creation atomically inside `storage.with_immediate_tx`.

---

## Verified Hardened Controls (Passed Inspection)

- **SQLite Query Safety (`crates/storage/src/repo.rs`, `schema.rs`)**: All SQL statements across the 2,890-line repository use parameterized `?1..N` bindings via `rusqlite::params!`; zero string interpolation into SQL was found. `BEGIN IMMEDIATE` transactions (`with_immediate_tx`) and WAL + `foreign_keys=ON` + `busy_timeout=5000` pragmas are properly configured.
- **Storage / Internal Error Redaction (`crates/core-domain/src/error.rs`)**: `AppError::Storage`, `AppError::Config`, and `AppError::Internal` log full details via `tracing::error!` and return a generic `"internal server error"` JSON envelope.
- **JWT Cryptographic Hardening (`crates/auth-security/src/jwt.rs`)**: Enforces `HS256` in both header pre-check and `Validation`, rejects `alg: none` and algorithm confusion, caps token length at 4096 bytes, validates `iss`/`aud`/`exp`/`nbf`/`iat`/`sub`/`jti`, and isolates customer (`nimiqshop-user`) vs. admin (`nimiqshop-admin`) audiences.
- **Nimiq Ed25519 Verification (`crates/auth-security/src/nimiq_sig.rs`)**: Uses `ed25519_dalek::VerifyingKey::verify_strict` (blocking malleable/small-order signatures), derives Blake2b-256 addresses, and verifies ISO 7064 mod-97-10 checksums.
- **Argon2id PHC DoS Guard (`crates/auth-security/src/password.rs`)**: Parses and bounds `m`, `t`, and `p` before allocating Argon2 memory, and uses `subtle::ConstantTimeEq` for digest and TOTP comparisons.
- **Fixed-Point Money Arithmetic (`crates/core-domain/src/money.rs`)**: Uses checked/saturating `i64`/`i128` arithmetic for `Micros`, `Cents`, and `Lunas`, with ceiling rounding on `quote_nim`.
- **Request Body Limit & CORS Allowlist (`crates/server/src/routes/mod.rs`)**: `RequestBodyLimitLayer` clamps body size to `16 KiB..=1 MiB`, and `CorsLayer` uses an explicit `AllowOrigin::list` with no wildcard or hardcoded third-party origins.
