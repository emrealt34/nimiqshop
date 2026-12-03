# Defensive Security Audit: Authentication, Admin, Middleware, IP Handling, and Cryptography

**Target Codebase:** `nimiqshop` Go Backend (`backend/`)
**Audit Date:** 2026-12-03
**Scope:**
- `internal/auth/`, `internal/admin/`, `internal/middleware/`, `internal/clientip/`, `internal/xcrypto/`, `internal/safe/`, `internal/nimiq/signature.go`, `internal/nimiq/address.go`, `internal/config/`, `internal/httpx/`
- `internal/handlers/auth_handlers.go`, `auth_session.go`, `admin_auth_handlers.go`, `admin_env.go`, `admin_reset_handlers.go`, `admin_api_handlers.go`, `poolstake_link.go`
- `cmd/server/main.go`

---

## Executive Summary

| Severity | Count | Key Themes |
| :--- | :---: | :--- |
| **Critical** | 2 | Cross-purpose JWT token confusion (full account takeover + auth bypass); arbitrary host env-var secret exfiltration and injection via `/api/admin/env` |
| **High** | 6 | Missing admin CSRF protection; hardcoded third-party CORS/CSRF origin; plaintext admin password mode without MFA + enumeration oracle; stateless login challenge replay; TOTP 90s replay; non-revocable 30-day JWTs with unbounded sliding renewal |
| **Medium** | 8 | Unthrottled `/api/health` STW DoS + info disclosure; missing CSP headers; rate-limiter O(N) eviction/FNV-1a/IPv6 bypass; weak CORS/CSRF origin parsing; spoofable HSTS TLS detection; unverified proxy country headers; global `allowHTTPLocal` data race; missing audit record on `AdminReset` |
| **Low** | 5 | Nimiq base32 alphabet not enforced in `ValidateAddress`; vendored pure-Go Argon2/BLAKE2b + dummy hash `p=1` vs `p=2` timing leak; non-strict Ed25519 verification; admin cookie `SameSite=None`/`Secure` mismatch + webhook key exposure; unguarded goroutine & username trimming mismatch |
| **Total** | **21** | |

---

## Critical Findings

### CRIT-01: Cross-Purpose JWT Token Confusion (Stake-Link Invite Grants Full Account Takeover & Unauthenticated Challenge Token Bypasses `RequireAuth`)

- **Locations:**
  - `internal/auth/auth.go:12-15` (`Claims` struct with `uid`)
  - `internal/auth/auth.go:46-51, 166-206` (`StakeLinkInviteClaims` with `uid` and `purpose: "stake_link_invite"`)
  - `internal/auth/auth.go:56-66, 84-135` (`ChallengeClaims` with `nonce` and `purpose`)
  - `internal/auth/auth.go:137-161` (`IssueToken` / `ParseToken`)
  - `internal/middleware/auth.go:55-86` (`RequireAuth`)
  - `internal/handlers/auth_session.go:67-126` (`AuthSession` sliding renewal)
  - `internal/handlers/poolstake_link.go:307-330` (`StakeAddressInviteCreate`)
- **Root Cause:**
  All four JWT types—customer session tokens (`Claims`), login/stake-link challenges (`ChallengeClaims`), cross-device pairing invites (`StakeLinkInviteClaims`), and invite challenges—are signed with the **same `JWTSecret`** using HS256 and carry no `typ` header or enforced `purpose` check inside `ParseToken`.
  1. `StakeLinkInviteClaims` uses the identical JSON claim name `"uid"` (`internal/auth/auth.go:47`) as `Claims` (`internal/auth/auth.go:13`). When a pairing token is submitted to `ParseToken`, Go's `encoding/json` ignores the extra `account` and `purpose` fields and accepts it as a valid session token for that `UserID`.
  2. `ParseToken` never checks `claims.UserID != ""`, and `RequireAuth` (`internal/middleware/auth.go:64-84`) passes `claims.UserID` directly into the request context. Submitting an unauthenticated `challenge_token` from `POST /api/auth/challenge` passes signature and expiry validation with `claims.UserID == ""`.
- **Impact:**
  1. **Full Account Takeover & Session Escalation:** Although `StakeLinkInviteClaims` is explicitly documented as carrying *"NO session authority (it cannot read orders, quotes, or account history)"* and is designed to be shared in `?stake_link=<token>` URLs across devices, presenting that token as `Authorization: Bearer <invite_token>` or `Cookie: nimshop_session=<invite_token>` grants full authenticated access to the inviting account's orders, quotes, cashback, and support tickets. Worse, because `StakeLinkInviteTTL` (15 minutes) is always less than half of `JWTExpiryMins` (15 days), calling `GET /api/auth/session` with an invite token triggers sliding renewal (`internal/handlers/auth_session.go:113-126`) and mints a fresh **30-day** full session cookie.
  2. **Authentication Middleware Bypass:** Any unauthenticated user can pass a `POST /api/auth/challenge` token to `RequireAuth`-protected endpoints and execute handler code with `UserID(ctx) == ""`.
- **Rust Remediation Requirement:**
  - Derive distinct cryptographic signing keys per token class from the master secret using HKDF-SHA256 (e.g., info labels `"nimshop:v1:session"`, `"nimshop:v1:challenge"`, `"nimshop:v1:stake-invite"`, `"nimshop:v1:stake-invite-challenge"`).
  - Include a mandatory `typ` (or `purpose`) claim in every JWT payload and enforce exact matching during deserialization (e.g., `#[serde(tag = "purpose")]` enum or explicit constant verification).
  - Validate that `sub`/`uid` is a non-empty, well-formed user ID inside the token verifier and the Axum/Actix `AuthUser` extractor before invoking any handler.

---

### CRIT-02: Arbitrary Host Environment Variable Plaintext Exfiltration & Persistent Override Injection via `/api/admin/env`

- **Locations:**
  - `internal/handlers/admin_env.go:97-114` (`applyLiveEnv`)
  - `internal/handlers/admin_env.go:152-185` (`AdminListEnv`)
  - `internal/handlers/admin_env.go:193-243` (`AdminSetEnv`)
  - `internal/handlers/admin_env.go:249-288` (`AdminDeleteEnv`)
  - `internal/config/envoverrides.go:96-131` (`envDenyList`, `ManagedEnvSpec`, `ValidateEnvKey`)
  - `internal/config/envoverrides.go:183-247` (`ApplyEnvOverrides`)
  - `internal/config/envoverrides.go:267-284` (`MaskValue`)
  - `cmd/server/main.go:146, 335-348` (`SnapshotEnv` and boot-time override application)
- **Root Cause:**
  1. **Default-Unmasked Secret Oracle:** `ValidateEnvKey` uses a minimal 6-key denylist (`BADGER_DIR`, `LISTEN_ADDR`, `PORT`, `STATIC_DIR`, `JWT_SECRET`, `ADMIN_SESSION_SECRET`) instead of an allowlist, permitting any `SCREAMING_SNAKE_CASE` key. For any key not in `ManagedEnvKeys`, `ManagedEnvSpec(key)` returns `ManagedEnv{Secret: false}`. `AdminDeleteEnv` (which succeeds even when no override exists) and `AdminSetEnv` look up the real host environment value from `h.HostEnv[key]` (captured by `config.SnapshotEnv()` at boot) and pass `spec.Secret == false` to `config.MaskValue()`, returning up to **160 characters of unmasked plaintext**.
  2. **Arbitrary Environment Injection & Validation Bypass:** Any non-denylisted variable (`CASHBACK_WALLET_SEED`, `NOTIFY_WALLET_SEED`, `ADMIN_PASSWORD`, `TRUST_PROXY`, `TRUSTED_PROXY_CIDRS`, `ALLOW_TUNNEL_ORIGINS`, `TEST_MODE`, `ALLOWED_ORIGINS`, etc.) can be persisted in BadgerDB and exported via `os.Setenv` on boot. Moreover, `ApplyEnvOverrides` runs in `cmd/server/main.go:343` **after** `cfg.Validate()` (`cmd/server/main.go:181`), bypassing startup validation.
  3. **Unsafe Runtime `os.Setenv`:** `applyLiveEnv` mutates process environment variables at runtime in a concurrent HTTP server.
- **Impact:**
  Any authenticated admin session (or CSRF attack via HIGH-01) can exfiltrate the **plaintext hot-wallet private key / 24-word BIP39 seed** (`CASHBACK_WALLET_SEED`, `NOTIFY_WALLET_SEED`), `MAILTRAP_API_TOKEN`, `ADMIN_PASSWORD`, `ADMIN_TOTP_SECRET`, `ADMIN_BOOTSTRAP_TOKEN`, `CRYPTOREFILLS_WEBHOOK_KEY`, `FORWARDED_HEADER_SECRET`, and platform/cloud tokens (`RAILWAY_*`) in a single `DELETE /api/admin/env/{KEY}` call—or inject persistent security-downgrading environment variables.
- **Rust Remediation Requirement:**
  - Replace the denylist with a **strict compile-time allowlist enum** (`ManagedSettingKey`) covering only explicitly approved operational settings. Reject all unknown keys with `400 Bad Request`.
  - Never snapshot or read arbitrary `std::env::vars()` from HTTP handlers. Treat all secret keys as strictly write-only (never return plaintext; return only a boolean `configured: bool` or last-4 fingerprint if required).
  - Never call `std::env::set_var` / `remove_var` at runtime (which is `unsafe` in Rust 2024 due to POSIX thread-safety UB). Store dynamic operational overrides in a strongly typed, validated `RuntimeSettings` struct behind `Arc<ArcSwap<RuntimeSettings>>`, and run full config validation after applying persisted overrides at boot.

---

## High Findings

### HIGH-01: Complete Absence of CSRF Protection on All Admin Console State-Changing Endpoints

- **Locations:**
  - `internal/handlers/admin_auth_handlers.go:53-84` (`RequireAdminSession`)
  - `internal/handlers/admin_auth_handlers.go:354-369` (`adminCookieSameSite`)
  - `internal/handlers/handlers.go:427-429` (`readJSON`)
  - `cmd/server/main.go:1050-1052, 1074-1163` (`adminOnly` routes)
- **Root Cause:**
  While customer cookie sessions enforce a 3-layer CSRF defense (`SameSite`, `Origin`/`Referer` verification, and double-submit `X-CSRF-Token` in `internal/middleware/session.go`), `RequireAdminSession` performs **no `Origin`/`Referer` check and no CSRF token check**. Additionally:
  - `adminCookieSameSite` (`internal/handlers/admin_auth_handlers.go:360-369`) defaults to `SameSite=Lax` (contradicting its comment claiming `Strict`) and switches to `SameSite=None` whenever `SESSION_COOKIE_SAME_SITE=none` is used for cross-domain deployments.
  - `readJSON` (`internal/handlers/handlers.go:427-429`) unmarshals `ctx.PostBody()` without verifying `Content-Type: application/json`, allowing CORS-simple `text/plain` requests without preflight.
- **Impact:**
  On cross-domain deployments (`SameSite=None`), any malicious page visited by a logged-in operator can forge state-changing requests to `POST /api/admin/reset` (wiping all customer data), `POST /api/admin/env` (injecting settings), `POST /api/admin/settings/cashback` (raising cashback to 20%), `POST /api/admin/orders/{id}/cancel`, or `POST /api/admin/notification/send`.
- **Rust Remediation Requirement:**
  - Enforce both strict `Origin`/`Referer` allowlist verification and a per-session cryptographic CSRF token (`X-Admin-CSRF-Token` bound to the admin session via HMAC or stored with the session) on all non-safe admin methods (`POST`, `PUT`, `PATCH`, `DELETE`).
  - Require `Content-Type: application/json` for all JSON endpoints (enforced automatically by Axum's `Json<T>` extractor).
  - Default the admin session cookie to `SameSite=Strict; HttpOnly; Secure; Path=/api/admin`.

---

### HIGH-02: Hardcoded Third-Party Origin (`https://emrealt34.github.io`) Unconditionally Added to Credentialed CORS and CSRF Allowlists

- **Locations:**
  - `internal/config/config.go:653-673` (`allowedOriginsFromEnv`)
  - `cmd/server/main.go:1422-1436` (`applyCORS`)
  - `internal/middleware/session.go:329-351` (`CSRFVerifier.originAllowed`)
- **Root Cause:**
  `allowedOriginsFromEnv()` unconditionally appends `"https://emrealt34.github.io"` to `cfg.AllowedOrigins` in every deployment—even when `ALLOWED_ORIGINS` is explicitly configured or intentionally left empty for same-origin hosting.
- **Impact:**
  1. **Cross-Origin Credential Exposure:** Every production deployment grants `Access-Control-Allow-Credentials: true` and CSRF origin trust to `https://emrealt34.github.io`. Compromise of that GitHub account, any repository published under it, or an XSS on any page under that origin enables authenticated cross-origin API reads and writes against production users and admins.
  2. **Broken Same-Origin CSRF Fallback:** Because `len(cfg.AllowedOrigins)` is never `0`, the same-origin fallback branch in `internal/middleware/session.go:329` (`if len(v.AllowedOrigins) == 0`) is unreachable dead code, causing same-origin deployments without `ALLOWED_ORIGINS` to reject legitimate requests.
- **Rust Remediation Requirement:**
  - Remove all hardcoded personal/preview origins from configuration loading.
  - Populate `allowed_origins` strictly from explicit `ALLOWED_ORIGINS` (or `FRONTEND_URL`) configuration; when empty, enforce strict same-origin host+scheme matching and emit no `Access-Control-Allow-Origin` header.

---

### HIGH-03: Plaintext `ADMIN_PASSWORD` Mode Enabled in Production Without TOTP MFA, Weak Password Floor, Ephemeral Session Secret, and Username Enumeration Oracle

- **Locations:**
  - `internal/config/config.go:92-108, 798-801, 897-899, 1083-1097`
  - `internal/handlers/admin_auth_handlers.go:131-136, 152-200`
- **Root Cause:**
  1. `ADMIN_USERNAME` + `ADMIN_PASSWORD` is accepted without gating on `TEST_MODE` or `ALLOW_HTTP_LOCAL`, bypasses TOTP 2FA entirely, stores the plaintext password in environment/memory, and permits passwords as short as 1 character (`len(c.AdminPassword) == 0` rejected, `len == 1` accepted at `config.go:1095`).
  2. When `ADMIN_SESSION_SECRET` is omitted in this mode (`config.go:897-899`), the server silently generates an ephemeral per-process secret, invalidating all sessions on restart and allowing operators to run without an explicit secret.
  3. **Username Enumeration:** In `AdminLogin` (`admin_auth_handlers.go:131`), requests with empty/non-6-digit `totp` are immediately rejected *unless* `req.Username == h.Cfg.AdminDevUsername`. For non-matching usernames, the handler returns immediately without DB access or lockout increment (`h.recordAdminFailure("", ...)` passes an empty username); for the real dev username, it performs DB lockout checks/writes and a nanosecond `ConstantTimeCompare` instead of ~50–100 ms Argon2id, creating a clear behavioral and timing oracle.
- **Impact:**
  Production deployments using the documented "simple" mode lose MFA, risk weak plaintext credentials, and expose the admin username to unauthenticated enumeration.
- **Rust Remediation Requirement:**
  - Disallow plaintext `ADMIN_PASSWORD` and TOTP-less login in production builds (at most permit behind `#[cfg(debug_assertions)]` or an explicit non-production dev feature flag that refuses to boot in release mode).
  - Require Argon2id PHC hash + TOTP 2FA + explicit persistent `ADMIN_SESSION_SECRET` (≥32 bytes) for all admin deployments.
  - Enforce identical request validation, lockout accounting, and constant-time Argon2id execution paths regardless of whether the username exists.

---

### HIGH-04: Stateless Login Challenge Replay Within 5-Minute Window on `/api/auth/hub-login`

- **Locations:**
  - `internal/handlers/auth_handlers.go:33-51` (`AuthChallenge`)
  - `internal/handlers/auth_handlers.go:67-164` (`HubLogin`)
  - `internal/auth/auth.go:68, 84-135` (`challengeExpiry = 5 * time.Minute`)
- **Root Cause:**
  Unlike `StakeAddressLink` (which consumes nonces via `AddStakeAddressWithProof` in `internal/handlers/poolstake_link.go:257`), `HubLogin` validates the stateless challenge JWT signature and 5-minute expiry without recording the nonce as spent.
- **Impact:**
  Any intercepted or logged `hub-login` payload (`challenge_token`, `address`, `public_key`, `signature`) can be replayed repeatedly during the 5-minute window—including with `X-Token-Delivery: bearer` to mint an independent 30-day bearer JWT even if the victim logs out.
- **Rust Remediation Requirement:**
  - Include a unique `jti` (or nonce) in every challenge and atomically mark it consumed in a TTL-backed store (e.g., DB or in-memory/Redis set with 5-minute expiry) on first use inside `hub_login`, rejecting any replay with `401 Unauthorized`.

---

### HIGH-05: Admin TOTP Codes Reusable Across 90-Second Window (No Single-Use Time-Step Tracking)

- **Locations:**
  - `internal/auth/admin.go:160-180` (`VerifyTOTP`)
  - `internal/handlers/admin_auth_handlers.go:208` (`AdminLogin`)
- **Root Cause:**
  `VerifyTOTP` validates offsets `{-1, 0, +1}` (a 90-second window) without tracking the last accepted time step (`counter`) for the admin user, violating RFC 6238 §5.2.
- **Impact:**
  An observed or intercepted 6-digit TOTP code can be replayed within 90 seconds to establish a separate 8-hour admin session.
- **Rust Remediation Requirement:**
  - Return the matched `step: i64` from `verify_totp`, and atomically verify and update `last_totp_step` per admin user inside a storage transaction (`matched_step > user.last_totp_step`) before creating the session.

---

### HIGH-06: Non-Revocable 30-Day Customer Session JWTs With Unbounded Sliding Renewal

- **Locations:**
  - `internal/config/config.go:777` (`JWT_EXPIRY_MINS` default = `43200` / 30 days)
  - `internal/auth/auth.go:137-161` (stateless JWT with no `jti` or session ID)
  - `internal/handlers/auth_session.go:101-126` (sliding renewal whenever `< 15 days` remain, with no absolute expiry cap)
  - `internal/handlers/auth_session.go:164-167` (`AuthLogout` only clears the client cookie)
- **Root Cause:**
  Customer sessions are purely stateless 30-day bearer JWTs. `POST /api/auth/logout` only sends an expired `Set-Cookie` header without revoking the token server-side. Additionally, `GET /api/auth/session` renews any valid token with less than half its lifetime remaining without enforcing an absolute maximum session age.
- **Impact:**
  A compromised customer JWT remains valid after the user logs out and can be renewed indefinitely by polling `GET /api/auth/session` every ~16 days.
- **Rust Remediation Requirement:**
  - Replace stateless 30-day JWTs with server-side revocable opaque session tokens (HMAC-hashed in DB, matching the admin session model) or short-lived access JWTs (≤15 min) paired with rotating, revocable refresh tokens.
  - Enforce an immutable `absolute_expires_at` (e.g., 30 days from initial wallet signature) that sliding renewal cannot extend, and immediately revoke the server-side session record on `POST /api/auth/logout`.

---

## Medium Findings

### MED-01: Unauthenticated, Unthrottled `/api/health` Triggers Stop-the-World `runtime.ReadMemStats()` DoS and Leaks Internal Posture

- **Locations:**
  - `cmd/server/main.go:742-802` (`runtimeEnvelope` calling `runtime.ReadMemStats(&ms)` and exposing `badger_dir`, `go_version`, `commit`, memory/cgroup stats)
  - `cmd/server/main.go:1319-1365` (`GET /api/health`)
  - `internal/httpx/admission.go:94-114` (`/api/health` exempt from admission control and global rate limiter)
- **Root Cause:**
  `/api/health` is completely unauthenticated, exempt from both admission shedding and rate limiting, invokes `runtime.ReadMemStats(&ms)` (which triggers a Go stop-the-world pause on every call) plus `h.Store.HealthSnapshot()`, and returns internal filesystem paths (`badger_dir`), exact `commit` SHA, `go_version`, `tunnel_origins` status, queue depths, and per-tier rate-limit rejection counters.
- **Impact:**
  1. **Denial of Service:** Flooding `GET /api/health` bypasses all rate limits and admission control while forcing continuous STW pauses and DB health snapshots.
  2. **Reconnaissance:** Exposes exact build/runtime versions, disk layout, live traffic saturation, and whether `tunnel_origins` is active.
- **Rust Remediation Requirement:**
  - Keep `/api/health` as a minimal, zero-allocation liveness probe (`{"ok":true}`) with no DB/memory/allocator inspection.
  - Move detailed operational telemetry (`runtime`, `store`, `rate_limit`, `cr_queue`, `commit`) to an admin-authenticated endpoint (`GET /api/admin/health`).

---

### MED-02: Missing `Content-Security-Policy` (CSP) Header on All API and `STATIC_DIR` Frontend Responses

- **Locations:**
  - `internal/httpx/headers.go:46-49, 104-145` (`Harden`)
  - `cmd/server/main.go:623-630, 1367-1402` (`STATIC_DIR` static file serving)
- **Root Cause:**
  Although `HeaderConfig.FrameDeny` is documented as setting *"X-Frame-Options: DENY and a matching frame-ancestors CSP hint"* (`headers.go:46-47`), `Harden` never emits a `Content-Security-Policy` header. When `STATIC_DIR` is enabled, the server serves frontend HTML/JS directly without any CSP.
- **Impact:**
  Reduces defense-in-depth against XSS, script injection, and clickjacking on both API and single-binary static frontend deployments.
- **Rust Remediation Requirement:**
  - Set `Content-Security-Policy: default-src 'none'; frame-ancestors 'none'; base-uri 'none'` on all `/api/*` JSON responses, and a strict, explicitly scoped CSP on any static HTML routes.

---

### MED-03: Rate Limiter `O(N)` Eviction Under Lock, Unseeded FNV-1a Sharding, IPv6 `/128` Bypass, and Missing `ClientIPPolicy`

- **Locations:**
  - `internal/middleware/rate_limit.go:79-95, 111-113, 138-151`
  - `internal/httpx/tiers.go:106-121, 152-154, 195-210, 303`
  - `cmd/server/main.go:900, 1311`
- **Root Cause:**
  1. **O(N) Eviction Under Mutex:** Once `maxBuckets` (1M) or `maxPoolBuckets` (2M) is reached, `evictOldest` scans every entry in the shard map linearly while holding the shard mutex on every new IP.
  2. **Unseeded FNV-1a Sharding:** Deterministic FNV-1a allows an attacker with an IPv6 `/64` to precompute addresses that collide onto a single shard, maximizing lock contention and evicting legitimate users.
  3. **IPv6 `/128` Keying:** Full `/128` IPv6 strings are used as rate-limit keys, allowing any single residential `/64` allocation to bypass all per-IP limits (`TierAdminLogin`, `TierLogin`, `TierCheckout`, `TierPromo`).
  4. **Missing Policy in `middleware.RateLimiter`:** `cmd/server/main.go:900, 1311` constructs `RateLimiter` without passing `cfg.ClientIPPolicy()`, relying implicitly on `clientip.Gate` having cached the result earlier in the request lifecycle.
- **Impact:**
  Attackers with IPv6 subnets can bypass per-IP rate limits and degrade latency via shard-targeted eviction scans.
- **Rust Remediation Requirement:**
  - Extract `ResolvedClientIp` once in the outermost trusted-proxy middleware and store it in request extensions; all downstream rate limiters read only that extension.
  - Normalize IPv6 addresses to `/64` (or `/56`) prefixes for rate-limit keys.
  - Use a per-process randomly keyed hasher (`ahash` / `SipHash`) and `O(1)` bounded eviction (e.g., `moka::sync::Cache` or `governor` with bounded LRU/TTL) instead of `O(N)` scans under a mutex.

---

### MED-04: Weak Wildcard Origin Parsing in `applyCORS` and Inconsistent/Scheme-Agnostic Same-Origin Check in `CSRFVerifier`

- **Locations:**
  - `cmd/server/main.go:1438-1454` (`applyCORS` wildcard handling)
  - `internal/middleware/session.go:329-342, 372-380` (`originAllowed` and `hostOnly`)
- **Root Cause:**
  1. `applyCORS` parses `Origin` with `strings.Split(originHost, "/")[0]` and `strings.Split(originHost, ":")[0]` rather than strict RFC 6454 origin parsing, failing to reject userinfo (`@`), query (`?`), fragment (`#`), or path components, and echoing the raw `origin` header verbatim into `Access-Control-Allow-Origin`.
  2. `applyCORS` uses case-sensitive suffix comparison while `session.go` uses case-insensitive comparison.
  3. `CSRFVerifier.originAllowed` (`session.go:329-342`) does not verify `ou.Scheme` (`http` vs `https`) in same-origin mode, and `hostOnly` (`session.go:372-380`) mishandles IPv6 hosts with ports (e.g., `[::1]:8084` becomes `[::1]`, which fails to match `ou.Hostname()` returning `::1`).
- **Impact:**
  Malformed origins can cause inconsistent CORS vs. CSRF behavior or unexpected header reflection; same-origin deployments on IPv6 loopback or mixed HTTP/HTTPS schemes behave inconsistently.
- **Rust Remediation Requirement:**
  - Implement a single shared `OriginPolicy` used by both CORS and CSRF middleware that parses `Origin` strictly as `scheme://host[:port]` (rejecting any path, query, fragment, or userinfo), normalizes hostnames to lowercase, enforces `https` in production, and uses `std::net::SocketAddr` / `http::uri::Authority` for host/port extraction.

---

### MED-05: Unverified `X-Forwarded-Proto` / `CF-Visitor` Trust for HSTS Emission

- **Locations:**
  - `internal/httpx/headers.go:130-132, 150-160` (`requestWasTLS`)
  - `cmd/server/main.go:621-630` (`httpx.Harden` wraps `clientip.Gate`)
- **Root Cause:**
  `requestWasTLS` trusts `X-Forwarded-Proto: https` and `CF-Visitor: {"scheme":"https"}` unconditionally without checking `TrustProxy` or `TrustedProxyCIDRs`, and `Harden` executes outside `clientip.Gate`.
- **Impact:**
  Direct clients on non-proxied or misconfigured deployments can spoof TLS headers to force `Strict-Transport-Security: max-age=63072000; includeSubDomains; preload` onto HTTP responses.
- **Rust Remediation Requirement:**
  - Only trust forwarded scheme headers when the immediate TCP peer is in `TrustedProxyCIDRs` (or emit HSTS unconditionally when configured via an explicit `hsts_enabled` boolean on HTTPS-only production deployments).

---

### MED-06: `clientip.Resolve` Trusts `CF-Ray`/`CF-IPCountry` and `X-Nimshop-Client-Country` Without Shared Secret in `forwarded` Mode

- **Locations:**
  - `internal/clientip/clientip.go:55-57, 88-95` (`CountryHint`, `ClientIPHint`)
  - `internal/clientip/clientip.go:296-319` (`Resolve` fallback country attribution)
- **Root Cause:**
  In `forwarded` mode without `SharedSecret`, `Resolve` accepts `CF-IPCountry` whenever `CF-Ray` is non-empty, or falls back to `X-Nimshop-Client-Country`. A generic reverse proxy (e.g., nginx) does not strip client-supplied `CF-Ray`, `CF-IPCountry`, or `X-Nimshop-Client-Country` headers unless explicitly configured to do so, contradicting the package's own invariant (*"Header presence (including CF-Ray) is NEVER proof that a proxy is trusted"*).
- **Impact:**
  Clients behind a generic proxy without `SharedSecret` can spoof `Cloudflare: true` and arbitrary `Country` values, corrupting geo-based analytics, audit logs, and any downstream country-aware logic.
- **Rust Remediation Requirement:**
  - Trust `CF-Ray`/`CF-IPCountry` only when `HeaderMode == Cloudflare` or when `SharedSecret` is verified via constant-time comparison.
  - Wrap `CountryHint` / `ClientIPHint` in an explicit `UntrustedClientHint` newtype so they cannot be confused with verified edge attribution.

---

### MED-07: Data Race on Mutable Package-Global `allowHTTPLocal` During Config and Runtime Env Validation

- **Locations:**
  - `internal/config/config.go:939, 945, 997` (`var allowHTTPLocal bool`)
  - `internal/config/envoverrides.go:155` (`ValidateEnvValue` calling `httpsURL`)
- **Root Cause:**
  `allowHTTPLocal` is a package-level mutable global written in `Config.Validate()` and read by `httpsURL()`, which is invoked concurrently on HTTP requests via `AdminSetEnv -> config.ValidateEnvValue`.
- **Impact:**
  Causes a data race under concurrent validation/admin env updates and allows stale state across config instances.
- **Rust Remediation Requirement:**
  - Pass `allow_http_local: bool` explicitly into URL validation functions (e.g., `validate_https_url(name, raw, allow_http_local)`). Prohibit mutable global state for security policy flags.

---

### MED-08: Destructive `POST /api/admin/reset` Omits Persistent Immutable Audit Log Entry

- **Locations:**
  - `internal/handlers/admin_reset_handlers.go:78-115` (`AdminReset`)
- **Root Cause:**
  Unlike all other mutating admin handlers, `AdminReset` only writes a `log.Printf` line to stdout/stderr and never calls `h.audit(...)` to persist an `admin.reset` event in the immutable BadgerDB audit log.
- **Impact:**
  The most destructive operation in the API (wiping all customer data, quotes, orders, and cashbacks) leaves no persistent audit trail visible in `/api/admin/audit` after container log rotation or redeploy.
- **Rust Remediation Requirement:**
  - Write an immutable `admin.reset` audit event (operator ID, username, client IP, user-agent, deleted counts) to the persistent audit store as part of `admin_reset`.

---

## Low Findings

### LOW-01: `nimiq.ValidateAddress` Accepts Forbidden Base32 Characters (`I`, `O`, `W`, `Z`) and Silently Ignores Non-Alphanumeric Characters

- **Locations:**
  - `internal/nimiq/address.go:20, 56-68, 87-103`
- **Root Cause:**
  Nimiq's base32 alphabet omits `I`, `O`, `W`, and `Z`. However, `ValidateAddress` only checks `len(norm) == 36`, prefix `"NQ"`, and `iso7064Check`. `iso7064Check` maps all `A-Z` (including `I`, `O`, `W`, `Z`) and silently skips any non-alphanumeric rune in its `switch` block (lines 93–98) rather than rejecting it.
- **Impact:**
  Malformed addresses containing `I`, `O`, `W`, `Z`, or punctuation characters can pass `ValidateAddress` if the 2-digit mod-97 check digits match, causing downstream RPC/payout failures.
- **Rust Remediation Requirement:**
  - Strictly validate that `norm[2..4]` are ASCII digits `0-9`, every byte in `norm[4..36]` belongs to the exact 32-char Nimiq alphabet (`0-9A-HJ-NP-VXY`), decode to 20 raw bytes, and verify the ISO 7064 mod-97-10 checksum.

---

### LOW-02: Vendored Pure-Go `xcrypto/argon2` & `xcrypto/blake2b` Lack SIMD/Zeroization, and `dummyAdminPasswordHash` Parallelism Mismatch Leaks Username Existence

- **Locations:**
  - `internal/xcrypto/argon2/argon2.go:161-260`, `internal/xcrypto/argon2/blamka_ref.go`, `internal/xcrypto/blake2b/blake2b_ref.go`
  - `internal/auth/admin.go:65-70` (`HashArgon2idPassword` uses `m=65536, t=3, p=2`)
  - `internal/handlers/admin_auth_handlers.go:32, 202-207` (`dummyAdminPasswordHash` uses `m=65536, t=3, p=1`)
- **Root Cause:**
  1. `internal/xcrypto/` vendors 2016/2017 pure-Go reference implementations without SIMD acceleration or memory zeroization of Argon2 blocks.
  2. `dummyAdminPasswordHash` uses parallelism `p=1`, whereas `HashArgon2idPassword` uses `p=2`, causing unknown-username logins to take roughly ~1.5–2× longer on multi-core CPUs than real-username logins.
- **Impact:**
  Increases CPU DoS cost per login attempt and introduces a measurable timing side-channel for admin username enumeration.
- **Rust Remediation Requirement:**
  - Use audited RustCrypto crates (`argon2` with `zeroize` enabled, `blake2`).
  - Ensure the dummy Argon2id hash matches the exact `(m, t, p)` parameters of the live admin password hash (ideally generated at startup from the configured hash's parameters).
  - Wrap all secrets and passwords in `secrecy::SecretString` / `zeroize::Zeroizing`.

---

### LOW-03: Non-Strict Ed25519 Verification & UTF-8 Byte Length Assumption in `nimiq.VerifySignedMessage`

- **Locations:**
  - `internal/nimiq/signature.go:19-49`
- **Root Cause:**
  Go's `crypto/ed25519.Verify` accepts malleable signatures / small-order public keys (non-strict RFC 8032). Additionally, line 35 uses Go's `len(message)` (UTF-8 byte length) rather than enforcing ASCII-only messages (JS `message.length` is UTF-16 code units).
- **Impact:**
  Low immediate impact because challenge messages are currently ASCII and public keys are bound to addresses, but non-strict verification and encoding assumptions are fragile across language migrations.
- **Rust Remediation Requirement:**
  - Use `ed25519_dalek::VerifyingKey::verify_strict` over `Sha256::digest(prefixed)`.
  - Enforce `message.is_ascii()` on all Nimiq signed challenge messages so UTF-8 byte length and UTF-16 length are guaranteed identical.

---

### LOW-04: `AdminCookieSecure` Not Cross-Checked Against `SESSION_COOKIE_SAME_SITE=none`, Plus Raw Webhook Key & Error Exposure in Admin Responses

- **Locations:**
  - `internal/config/config.go:1220-1222` (checks `SessionCookieSecure`, omits `AdminCookieSecure`)
  - `internal/handlers/admin_auth_handlers.go:331-332, 360-369`
  - `internal/handlers/admin_api_handlers.go:1588-1593` (`AdminNotificationStatus` returns raw `CRWebhookKey` inside `webhook.url`)
  - `internal/handlers/admin_api_handlers.go:1675, 1763, 1869` (returns raw upstream `err.Error()`)
- **Root Cause:**
  Startup validation allows `SESSION_COOKIE_SAME_SITE=none` with `ADMIN_COOKIE_SECURE=false`, producing an admin cookie browsers silently reject. Separately, `AdminNotificationStatus` returns the full webhook URL containing `CRWebhookKey` in a query parameter, and mail handlers echo raw upstream errors.
- **Impact:**
  Misconfiguration can silently break admin login; webhook secrets in query strings risk leakage in proxy logs/referrers/screenshots.
- **Rust Remediation Requirement:**
  - Validate `if session_cookie_same_site == SameSite::None { ensure!(session_cookie_secure && admin_cookie_secure); }` at startup.
  - Prefer HMAC-header webhook authentication over query-string secrets (or mask `CRWebhookKey` in status responses and scrub query strings from access logs); return generic sanitized error messages to clients while logging full errors server-side via `tracing`.

---

### LOW-05: Unrecovered Goroutine in `AdminAddSupportMessage`, Username Trimming Mismatch, and `admin.User` Serialization Hazard

- **Locations:**
  - `internal/handlers/admin_api_handlers.go:772-778` (raw `go func()` without `safe.Go`)
  - `internal/handlers/admin_auth_handlers.go:131, 136, 384-396` (`validAdminUsername` trims whitespace, but `AdminLogin` compares untrimmed `req.Username` against `AdminDevUsername`)
  - `internal/admin/models.go:19-26` (`PasswordHash` and `TOTPSecret` have JSON tags on the domain model)
- **Root Cause:**
  A panic inside `WalletNotifier.NotifyReason` in `AdminAddSupportMessage` is unrecovered and will terminate the entire server process. `AdminLogin` inconsistently trims usernames between validation, dev comparison, and DB lookup. `admin.User` carries `json:"password_hash"` and `json:"totp_secret"` on the same struct passed around handlers.
- **Impact:**
  Potential process crash from a notification bug; subtle auth inconsistencies with padded usernames; risk of accidental credential leakage if `admin.User` is ever serialized directly.
- **Rust Remediation Requirement:**
  - Run background tasks via `tokio::spawn` with panic-isolated `JoinHandle` error logging.
  - Parse and normalize usernames into a validated `AdminUsername` newtype at the request boundary.
  - Strictly separate persistence records (`AdminUserRecord`, non-`Serialize` for HTTP or using `SecretString`) from API DTOs (`AdminUserPublic`).
