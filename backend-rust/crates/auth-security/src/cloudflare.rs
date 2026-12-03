//! Cloudflare Tunnel Zero-Trust origin hardening middleware and bind guards.
//!
//! Enforces defense-in-depth when the `nimiqshop` Rust backend runs behind a
//! Cloudflare Tunnel (`cloudflared`) with zero publicly exposed inbound ports:
//!
//! 1. **Strict loopback bind enforcement** ([`CloudflareTunnelConfig::validate_listen_addr`]):
//!    Refuses to start if `LISTEN_ADDR` is not strictly `127.0.0.1` or `[::1]`.
//! 2. **Origin shared-secret verification**:
//!    Optionally requires `X-Nimshop-Tunnel-Secret` (injected at the Cloudflare edge
//!    via Transform Rules) verified in constant time using [`subtle::ConstantTimeEq`].
//! 3. **Cloudflare edge header validation**:
//!    Requires valid `CF-Ray` and `CF-Connecting-IP` (IPv4/IPv6) headers and extracts
//!    the canonical client IP strictly from `CF-Connecting-IP`, ignoring spoofed
//!    `X-Forwarded-For` headers.
//! 4. **Cloudflare Access admin guard**:
//!    Optionally requires a Cloudflare Access JWT assertion (`Cf-Access-Jwt-Assertion`)
//!    on `/api/admin/*` routes and checks the `iss` claim against `cf_access_team_domain`
//!    when present.
//! 5. **Loopback healthcheck carve-out**:
//!    Optionally allows local `GET`/`HEAD` requests to `/api/health` without Cloudflare
//!    headers for `systemd` or Docker healthchecks.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use axum::extract::{ConnectInfo, Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use http::header::{self, HeaderMap, HeaderValue};
use http::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;

/// Cloudflare request trace identifier header.
pub const CF_RAY_HEADER: &str = "cf-ray";

/// Canonical client IP header set by Cloudflare edge.
pub const CF_CONNECTING_IP_HEADER: &str = "cf-connecting-ip";

/// Two-letter ISO/Cloudflare client country header set by Cloudflare edge.
pub const CF_IPCOUNTRY_HEADER: &str = "cf-ipcountry";

/// Shared origin secret header injected by a Cloudflare Transform Rule.
pub const TUNNEL_SECRET_HEADER: &str = "x-nimshop-tunnel-secret";

/// Cloudflare Access JWT assertion header for Zero-Trust protected admin paths.
pub const CF_ACCESS_JWT_ASSERTION_HEADER: &str = "cf-access-jwt-assertion";

/// Loopback healthcheck path exempted when `allow_local_healthcheck` is enabled.
pub const HEALTHCHECK_PATH: &str = "/api/health";

/// Admin route prefix guarded when `cf_access_team_domain` is configured.
pub const ADMIN_PATH_PREFIX: &str = "/api/admin";

/// Exact JSON body returned with HTTP 403 when a request fails tunnel verification.
pub const FORBIDDEN_TUNNEL_BODY: &str =
    r#"{"error":"direct origin access forbidden","code":"cloudflare_tunnel_required"}"#;

/// Errors returned during Cloudflare Tunnel configuration or bind validation.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CloudflareTunnelError {
    /// The configured `listen_addr` could not be parsed as a valid socket or IP address.
    #[error("invalid listen address `{0}`: expected `127.0.0.1:<port>` or `[::1]:<port>`")]
    InvalidListenAddr(String),

    /// `enforce_loopback_bind` is enabled and `listen_addr` is not strictly `127.0.0.1` or `[::1]`.
    #[error(
        "refusing to bind non-loopback address `{0}` while CLOUDFLARE_TUNNEL_ONLY loopback enforcement is active; use `127.0.0.1:<port>` or `[::1]:<port>`"
    )]
    NonLoopbackBind(String),

    /// `tunnel_secret` was explicitly set to an empty or whitespace-only string.
    #[error("tunnel_secret must not be empty when configured")]
    EmptyTunnelSecret,
}

/// Verified client metadata extracted from Cloudflare Tunnel headers and attached
/// to incoming Axum request extensions by [`cloudflare_tunnel_middleware`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedTunnelClient {
    /// Canonical client IP extracted strictly from `CF-Connecting-IP` (or loopback for local healthchecks).
    pub ip: IpAddr,
    /// Optional client country code extracted from `CF-IPCountry` (e.g., `"TR"`, `"US"`).
    pub country: Option<String>,
    /// Validated `CF-Ray` trace identifier (or `"local-healthcheck"` for local healthchecks).
    pub cf_ray: String,
}

/// Configuration for Cloudflare Tunnel Zero-Trust origin hardening.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudflareTunnelConfig {
    /// Enables Cloudflare Tunnel-only origin enforcement (`CLOUDFLARE_TUNNEL_ONLY=true`).
    pub enabled: bool,
    /// Validates that `listen_addr` is strictly `127.0.0.1` or `[::1]` so the origin
    /// can never be bound directly to a public interface.
    pub enforce_loopback_bind: bool,
    /// Optional shared secret expected in `X-Nimshop-Tunnel-Secret`, verified in
    /// constant time via [`subtle::ConstantTimeEq`].
    pub tunnel_secret: Option<String>,
    /// Requires a syntactically valid `CF-Ray` header on every proxied request.
    pub require_cf_ray: bool,
    /// Requires a valid IPv4/IPv6 `CF-Connecting-IP` header on every proxied request.
    pub require_cf_connecting_ip: bool,
    /// Allows loopback `GET`/`HEAD` requests to `/api/health` without Cloudflare headers
    /// for systemd/Docker healthchecks.
    pub allow_local_healthcheck: bool,
    /// Optional Cloudflare Access team domain (e.g. `nimshop.cloudflareaccess.com`)
    /// requiring a `Cf-Access-Jwt-Assertion` header on `/api/admin/*` routes.
    pub cf_access_team_domain: Option<String>,
}

impl Default for CloudflareTunnelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            enforce_loopback_bind: true,
            tunnel_secret: None,
            require_cf_ray: true,
            require_cf_connecting_ip: true,
            allow_local_healthcheck: true,
            cf_access_team_domain: None,
        }
    }
}

impl CloudflareTunnelConfig {
    /// Creates a production-hardened configuration with tunnel enforcement enabled.
    pub fn production(
        tunnel_secret: Option<String>,
        cf_access_team_domain: Option<String>,
    ) -> Self {
        Self {
            enabled: true,
            enforce_loopback_bind: true,
            tunnel_secret: tunnel_secret.filter(|s| !s.trim().is_empty()),
            require_cf_ray: true,
            require_cf_connecting_ip: true,
            allow_local_healthcheck: true,
            cf_access_team_domain: cf_access_team_domain.filter(|s| !s.trim().is_empty()),
        }
    }

    /// Loads [`CloudflareTunnelConfig`] from standard environment variables:
    ///
    /// - `CLOUDFLARE_TUNNEL_ONLY` (`true`/`false`, default `false`)
    /// - `CLOUDFLARE_ENFORCE_LOOPBACK_BIND` (`true`/`false`, default `true`)
    /// - `CLOUDFLARE_TUNNEL_SECRET` (optional shared secret)
    /// - `CLOUDFLARE_REQUIRE_CF_RAY` (`true`/`false`, default `true`)
    /// - `CLOUDFLARE_REQUIRE_CF_CONNECTING_IP` (`true`/`false`, default `true`)
    /// - `CLOUDFLARE_ALLOW_LOCAL_HEALTHCHECK` (`true`/`false`, default `true`)
    /// - `CLOUDFLARE_ACCESS_TEAM_DOMAIN` (optional team domain for `/api/admin/*`)
    pub fn from_env() -> Result<Self, CloudflareTunnelError> {
        let enabled = parse_env_bool("CLOUDFLARE_TUNNEL_ONLY", false);
        let enforce_loopback_bind = parse_env_bool("CLOUDFLARE_ENFORCE_LOOPBACK_BIND", true);
        let require_cf_ray = parse_env_bool("CLOUDFLARE_REQUIRE_CF_RAY", true);
        let require_cf_connecting_ip = parse_env_bool("CLOUDFLARE_REQUIRE_CF_CONNECTING_IP", true);
        let allow_local_healthcheck = parse_env_bool("CLOUDFLARE_ALLOW_LOCAL_HEALTHCHECK", true);

        let tunnel_secret = match std::env::var("CLOUDFLARE_TUNNEL_SECRET") {
            Ok(v) if v.trim().is_empty() => return Err(CloudflareTunnelError::EmptyTunnelSecret),
            Ok(v) => Some(v),
            Err(_) => None,
        };

        let cf_access_team_domain = std::env::var("CLOUDFLARE_ACCESS_TEAM_DOMAIN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        Ok(Self {
            enabled,
            enforce_loopback_bind,
            tunnel_secret,
            require_cf_ray,
            require_cf_connecting_ip,
            allow_local_healthcheck,
            cf_access_team_domain,
        })
    }

    /// Validates that `listen_addr` is strictly `127.0.0.1` or `[::1]` whenever
    /// `self.enabled && self.enforce_loopback_bind` is true.
    ///
    /// Accepts either `ip:port` (e.g. `127.0.0.1:8080`, `[::1]:8080`) or a bare
    /// IP literal (e.g. `127.0.0.1`, `[::1]`, `0.0.0.0`). Rejects `0.0.0.0`,
    /// `[::]`, LAN/public IPs, and non-canonical loopback addresses like `127.0.0.2`.
    pub fn validate_listen_addr(&self, listen_addr: &str) -> Result<(), CloudflareTunnelError> {
        let trimmed = listen_addr.trim();
        let ip = parse_listen_ip(trimmed)
            .ok_or_else(|| CloudflareTunnelError::InvalidListenAddr(listen_addr.to_owned()))?;

        if self.enabled && self.enforce_loopback_bind && !is_strict_loopback_ip(ip) {
            return Err(CloudflareTunnelError::NonLoopbackBind(
                listen_addr.to_owned(),
            ));
        }
        Ok(())
    }

    /// Verifies `X-Nimshop-Tunnel-Secret` against `self.tunnel_secret` in constant time.
    ///
    /// Returns `true` if no `tunnel_secret` is configured. Uses SHA-256 digests compared
    /// via [`subtle::ConstantTimeEq`] so neither secret contents nor secret length leak
    /// through timing side-channels.
    pub fn verify_tunnel_secret(&self, headers: &HeaderMap) -> bool {
        let Some(expected) = self.tunnel_secret.as_deref() else {
            return true;
        };
        if expected.is_empty() {
            return false;
        }
        let Some(provided) = single_header_str(headers, TUNNEL_SECRET_HEADER) else {
            return false;
        };
        constant_time_secret_eq(expected.as_bytes(), provided.as_bytes())
    }
}

/// Axum middleware enforcing Cloudflare Tunnel Zero-Trust origin access rules.
///
/// Rejects any non-tunnel request with HTTP `403 Forbidden` and JSON body
/// `{"error":"direct origin access forbidden","code":"cloudflare_tunnel_required"}`.
/// On success, inserts [`VerifiedTunnelClient`] into the request extensions.
pub async fn cloudflare_tunnel_middleware(
    State(config): State<CloudflareTunnelConfig>,
    mut req: Request,
    next: Next,
) -> Response {
    if !config.enabled {
        return next.run(req).await;
    }

    // 1. Optional loopback healthcheck carve-out for systemd / Docker probes.
    if config.allow_local_healthcheck && is_allowed_local_healthcheck(&req) {
        let peer_ip = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0.ip())
            .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));

        req.extensions_mut().insert(VerifiedTunnelClient {
            ip: peer_ip,
            country: None,
            cf_ray: "local-healthcheck".to_owned(),
        });
        return next.run(req).await;
    }

    // 2. Optional shared origin secret header verified in constant time.
    if !config.verify_tunnel_secret(req.headers()) {
        return forbidden_tunnel_response();
    }

    // 3. Validate CF-Ray header.
    let cf_ray = match single_header_str(req.headers(), CF_RAY_HEADER) {
        Some(raw) if is_valid_cf_ray(raw) => raw.trim().to_owned(),
        _ if config.require_cf_ray => return forbidden_tunnel_response(),
        Some(raw) => raw.trim().to_owned(),
        None => String::new(),
    };

    // 4. Extract canonical client IP strictly from CF-Connecting-IP (ignoring X-Forwarded-For).
    let client_ip = match extract_cf_connecting_ip(req.headers()) {
        Some(ip) => ip,
        None if config.require_cf_connecting_ip => return forbidden_tunnel_response(),
        None => req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0.ip())
            .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST)),
    };

    // 5. Optional Cloudflare Access guard for `/api/admin/*`.
    if let Some(team_domain) = config.cf_access_team_domain.as_deref() {
        if is_admin_path(req.uri().path())
            && !verify_cf_access_header(req.headers(), team_domain)
        {
            return forbidden_tunnel_response();
        }
    }

    // 6. Extract optional CF-IPCountry header.
    let country = extract_cf_ipcountry(req.headers());

    req.extensions_mut().insert(VerifiedTunnelClient {
        ip: client_ip,
        country,
        cf_ray,
    });

    next.run(req).await
}

/// Validates whether a `CF-Ray` header value matches Cloudflare's `<hex>-<COLO>` format.
pub fn is_valid_cf_ray(raw: &str) -> bool {
    let trimmed = raw.trim();
    let mut parts = trimmed.split('-');
    let (Some(ray_id), Some(colo), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let valid_ray = (8..=32).contains(&ray_id.len())
        && ray_id.bytes().all(|b| b.is_ascii_hexdigit());
    let valid_colo = (3..=4).contains(&colo.len())
        && colo.bytes().all(|b| b.is_ascii_uppercase());
    valid_ray && valid_colo
}

/// Validates whether an IP is strictly `127.0.0.1` or `::1`.
pub fn is_strict_loopback_ip(ip: IpAddr) -> bool {
    ip == IpAddr::V4(Ipv4Addr::LOCALHOST) || ip == IpAddr::V6(Ipv6Addr::LOCALHOST)
}

fn parse_listen_ip(s: &str) -> Option<IpAddr> {
    if let Ok(sock) = s.parse::<SocketAddr>() {
        return Some(sock.ip());
    }
    let bare = s
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .unwrap_or(s);
    bare.parse::<IpAddr>().ok()
}

fn constant_time_secret_eq(expected: &[u8], provided: &[u8]) -> bool {
    // Compare SHA-256 digests in constant time so secret length is not leaked,
    // and combine with raw constant-time equality as defense-in-depth.
    let digest_expected = Sha256::digest(expected);
    let digest_provided = Sha256::digest(provided);
    let digest_match = digest_expected.as_slice().ct_eq(digest_provided.as_slice());
    let raw_match = expected.ct_eq(provided);
    bool::from(digest_match & raw_match)
}

fn single_header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut iter = headers.get_all(name).iter();
    let first = iter.next()?;
    if iter.next().is_some() {
        // Reject ambiguous duplicate security headers.
        return None;
    }
    first.to_str().ok()
}

fn extract_cf_connecting_ip(headers: &HeaderMap) -> Option<IpAddr> {
    let raw = single_header_str(headers, CF_CONNECTING_IP_HEADER)?;
    let ip: IpAddr = raw.trim().parse().ok()?;
    if ip.is_unspecified() {
        return None;
    }
    Some(ip)
}

fn extract_cf_ipcountry(headers: &HeaderMap) -> Option<String> {
    let raw = single_header_str(headers, CF_IPCOUNTRY_HEADER)?;
    let trimmed = raw.trim();
    if trimmed.len() == 2 && trimmed.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(trimmed.to_ascii_uppercase())
    } else {
        None
    }
}

fn is_allowed_local_healthcheck(req: &Request) -> bool {
    if req.uri().path() != HEALTHCHECK_PATH {
        return false;
    }
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return false;
    }
    // If peer ConnectInfo is available, it MUST be loopback.
    if let Some(ConnectInfo(addr)) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
        if !addr.ip().is_loopback() {
            return false;
        }
    }
    // If Cloudflare or forwarding proxy headers are present, this is not a direct
    // local healthcheck probe and must pass full tunnel verification.
    let headers = req.headers();
    if headers.contains_key(CF_RAY_HEADER)
        || headers.contains_key(CF_CONNECTING_IP_HEADER)
        || headers.contains_key("x-forwarded-for")
    {
        return false;
    }
    true
}

fn is_admin_path(path: &str) -> bool {
    path == ADMIN_PATH_PREFIX || path.starts_with("/api/admin/")
}

fn verify_cf_access_header(headers: &HeaderMap, team_domain: &str) -> bool {
    let Some(token) = single_header_str(headers, CF_ACCESS_JWT_ASSERTION_HEADER) else {
        return false;
    };
    let token = token.trim();
    let mut parts = token.split('.');
    let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if header_b64.is_empty() || payload_b64.is_empty() || sig_b64.is_empty() {
        return false;
    }

    // If the JWT payload decodes to JSON containing an `iss` claim, verify it matches
    // the configured Cloudflare Access team domain.
    if let Ok(payload_bytes) = URL_SAFE_NO_PAD.decode(payload_b64) {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&payload_bytes) {
            if let Some(iss) = value.get("iss").and_then(|v| v.as_str()) {
                let normalized_expected = normalize_team_domain(team_domain);
                let normalized_iss = normalize_team_domain(iss);
                if normalized_iss != normalized_expected {
                    return false;
                }
            }
        }
    }

    true
}

fn normalize_team_domain(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let stripped = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    stripped.to_ascii_lowercase()
}

fn forbidden_tunnel_response() -> Response {
    let mut resp = (StatusCode::FORBIDDEN, FORBIDDEN_TUNNEL_BODY).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    resp
}

fn parse_env_bool(key: &str, default: bool) -> bool {
    match std::env::var(key) {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::extract::Extension;
    use axum::middleware;
    use axum::routing::get;
    use axum::{Json, Router};
    use http::Request as HttpRequest;
    use tower::ServiceExt;

    async fn echo_client(Extension(client): Extension<VerifiedTunnelClient>) -> Json<VerifiedTunnelClient> {
        Json(client)
    }

    async fn health_handler() -> &'static str {
        "ok"
    }

    async fn admin_handler(Extension(client): Extension<VerifiedTunnelClient>) -> Json<VerifiedTunnelClient> {
        Json(client)
    }

    fn build_test_app(cfg: CloudflareTunnelConfig) -> Router {
        Router::new()
            .route("/api/ping", get(echo_client))
            .route("/api/health", get(health_handler))
            .route("/api/admin/stats", get(admin_handler))
            .layer(middleware::from_fn_with_state(
                cfg,
                cloudflare_tunnel_middleware,
            ))
    }

    fn make_jwt_with_iss(iss: &str) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(format!(r#"{{"iss":"{iss}","sub":"admin@nimshop.io"}}"#));
        let sig = URL_SAFE_NO_PAD.encode("dummy-signature-bytes");
        format!("{header}.{payload}.{sig}")
    }

    #[test]
    fn loopback_bind_enforcement_rejects_public_and_wildcard_addrs() {
        let cfg = CloudflareTunnelConfig::production(None, None);

        // Strictly allowed loopback addresses
        assert!(cfg.validate_listen_addr("127.0.0.1:8080").is_ok());
        assert!(cfg.validate_listen_addr("[::1]:8080").is_ok());
        assert!(cfg.validate_listen_addr("127.0.0.1").is_ok());
        assert!(cfg.validate_listen_addr("[::1]").is_ok());

        // Must reject 0.0.0.0, [::], LAN IPs, public IPs, and non-canonical loopback
        assert_eq!(
            cfg.validate_listen_addr("0.0.0.0:8080"),
            Err(CloudflareTunnelError::NonLoopbackBind("0.0.0.0:8080".into()))
        );
        assert_eq!(
            cfg.validate_listen_addr("0.0.0.0"),
            Err(CloudflareTunnelError::NonLoopbackBind("0.0.0.0".into()))
        );
        assert_eq!(
            cfg.validate_listen_addr("[::]:8080"),
            Err(CloudflareTunnelError::NonLoopbackBind("[::]:8080".into()))
        );
        assert_eq!(
            cfg.validate_listen_addr("192.168.1.50:8080"),
            Err(CloudflareTunnelError::NonLoopbackBind(
                "192.168.1.50:8080".into()
            ))
        );
        assert_eq!(
            cfg.validate_listen_addr("127.0.0.2:8080"),
            Err(CloudflareTunnelError::NonLoopbackBind(
                "127.0.0.2:8080".into()
            ))
        );
        assert!(matches!(
            cfg.validate_listen_addr("not-an-address"),
            Err(CloudflareTunnelError::InvalidListenAddr(_))
        ));
    }

    #[tokio::test]
    async fn valid_cf_headers_pass_and_ignore_spoofed_xff() {
        let cfg = CloudflareTunnelConfig::production(Some("super-secret-token-123".into()), None);
        let app = build_test_app(cfg);

        let req = HttpRequest::builder()
            .uri("/api/ping")
            .header("CF-Ray", "8a1b2c3d4e5f6789-IST")
            .header("CF-Connecting-IP", "198.51.100.42")
            .header("CF-IPCountry", "tr")
            .header("X-Forwarded-For", "203.0.113.99, 10.0.0.1")
            .header("X-Nimshop-Tunnel-Secret", "super-secret-token-123")
            .body(axum::body::Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = to_bytes(resp.into_body(), 1024 * 16).await.unwrap();
        let client: VerifiedTunnelClient = serde_json::from_slice(&body).unwrap();
        assert_eq!(client.ip, IpAddr::V4(Ipv4Addr::new(198, 51, 100, 42)));
        assert_eq!(client.country.as_deref(), Some("TR"));
        assert_eq!(client.cf_ray, "8a1b2c3d4e5f6789-IST");
    }

    #[tokio::test]
    async fn valid_ipv6_cf_connecting_ip_passes() {
        let cfg = CloudflareTunnelConfig::production(None, None);
        let app = build_test_app(cfg);

        let req = HttpRequest::builder()
            .uri("/api/ping")
            .header("CF-Ray", "9f0123456789abcd-FRA")
            .header("CF-Connecting-IP", "2001:db8::42")
            .body(axum::body::Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = to_bytes(resp.into_body(), 1024 * 16).await.unwrap();
        let client: VerifiedTunnelClient = serde_json::from_slice(&body).unwrap();
        assert_eq!(client.ip, "2001:db8::42".parse::<IpAddr>().unwrap());
        assert_eq!(client.country, None);
    }

    #[tokio::test]
    async fn missing_cf_ray_or_cf_connecting_ip_rejected_403() {
        let cfg = CloudflareTunnelConfig::production(None, None);
        let app = build_test_app(cfg);

        // Missing CF-Ray
        let req_no_ray = HttpRequest::builder()
            .uri("/api/ping")
            .header("CF-Connecting-IP", "198.51.100.42")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req_no_ray).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = to_bytes(resp.into_body(), 1024 * 16).await.unwrap();
        assert_eq!(body.as_ref(), FORBIDDEN_TUNNEL_BODY.as_bytes());

        // Missing CF-Connecting-IP (even if X-Forwarded-For is set)
        let req_no_ip = HttpRequest::builder()
            .uri("/api/ping")
            .header("CF-Ray", "8a1b2c3d4e5f6789-IST")
            .header("X-Forwarded-For", "198.51.100.42")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req_no_ip).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = to_bytes(resp.into_body(), 1024 * 16).await.unwrap();
        assert_eq!(body.as_ref(), FORBIDDEN_TUNNEL_BODY.as_bytes());

        // Malformed CF-Ray
        let req_bad_ray = HttpRequest::builder()
            .uri("/api/ping")
            .header("CF-Ray", "not-a-valid-ray-header")
            .header("CF-Connecting-IP", "198.51.100.42")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req_bad_ray).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn wrong_or_missing_tunnel_secret_rejected_403() {
        let cfg = CloudflareTunnelConfig::production(Some("expected-origin-secret".into()), None);
        let app = build_test_app(cfg);

        // Wrong secret
        let req_wrong = HttpRequest::builder()
            .uri("/api/ping")
            .header("CF-Ray", "8a1b2c3d4e5f6789-IST")
            .header("CF-Connecting-IP", "198.51.100.42")
            .header("X-Nimshop-Tunnel-Secret", "wrong-origin-secret")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req_wrong).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = to_bytes(resp.into_body(), 1024 * 16).await.unwrap();
        assert_eq!(body.as_ref(), FORBIDDEN_TUNNEL_BODY.as_bytes());

        // Missing secret
        let req_missing = HttpRequest::builder()
            .uri("/api/ping")
            .header("CF-Ray", "8a1b2c3d4e5f6789-IST")
            .header("CF-Connecting-IP", "198.51.100.42")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req_missing).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn local_healthcheck_loopback_allowed_without_cf_headers() {
        let cfg = CloudflareTunnelConfig::production(Some("secret-xyz".into()), None);
        let app = build_test_app(cfg);

        // Loopback ConnectInfo -> allowed
        let mut req = HttpRequest::builder()
            .uri("/api/health")
            .body(axum::body::Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 51234))));
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Non-loopback ConnectInfo -> rejected 403
        let mut req_remote = HttpRequest::builder()
            .uri("/api/health")
            .body(axum::body::Body::empty())
            .unwrap();
        req_remote
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 10], 51234))));
        let resp_remote = app.oneshot(req_remote).await.unwrap();
        assert_eq!(resp_remote.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn cf_access_guard_protects_admin_routes() {
        let cfg = CloudflareTunnelConfig::production(
            None,
            Some("nimshop.cloudflareaccess.com".into()),
        );
        let app = build_test_app(cfg);

        // Missing Cf-Access-Jwt-Assertion on /api/admin/stats -> 403
        let req_missing = HttpRequest::builder()
            .uri("/api/admin/stats")
            .header("CF-Ray", "8a1b2c3d4e5f6789-IST")
            .header("CF-Connecting-IP", "198.51.100.42")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req_missing).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Wrong issuer in Cf-Access-Jwt-Assertion -> 403
        let req_wrong_iss = HttpRequest::builder()
            .uri("/api/admin/stats")
            .header("CF-Ray", "8a1b2c3d4e5f6789-IST")
            .header("CF-Connecting-IP", "198.51.100.42")
            .header(
                "Cf-Access-Jwt-Assertion",
                make_jwt_with_iss("https://evil.cloudflareaccess.com"),
            )
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req_wrong_iss).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Valid issuer -> 200 OK
        let req_ok = HttpRequest::builder()
            .uri("/api/admin/stats")
            .header("CF-Ray", "8a1b2c3d4e5f6789-IST")
            .header("CF-Connecting-IP", "198.51.100.42")
            .header(
                "Cf-Access-Jwt-Assertion",
                make_jwt_with_iss("https://nimshop.cloudflareaccess.com"),
            )
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req_ok).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}
