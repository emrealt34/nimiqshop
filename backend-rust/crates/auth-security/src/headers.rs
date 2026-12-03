//! Axum security-headers middleware and constant-time HMAC-SHA-256 webhook verifier.
//!
//! Security headers applied by [`security_headers_middleware`]:
//! - `X-Content-Type-Options: nosniff`
//! - `X-Frame-Options: DENY`
//! - `Referrer-Policy: strict-origin-when-cross-origin`
//! - `Permissions-Policy: camera=(), microphone=(), geolocation=(), payment=(), usb=()`
//! - `Strict-Transport-Security: max-age=63072000; includeSubDomains; preload` (when HTTPS/TLS or forced)
//! - `Cache-Control: no-store` (for private routes or when no explicit `Cache-Control` was set)

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use hmac::{Hmac, Mac};
use http::header::{self, HeaderName, HeaderValue};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use thiserror::Error;

type HmacSha256 = Hmac<Sha256>;

/// Default `Permissions-Policy` denying sensitive browser APIs on API responses.
pub const DEFAULT_PERMISSIONS_POLICY: &str =
    "camera=(), microphone=(), geolocation=(), payment=(), usb=()";

/// Default `Referrer-Policy`.
pub const DEFAULT_REFERRER_POLICY: &str = "strict-origin-when-cross-origin";

/// Default HSTS max-age (2 years).
pub const DEFAULT_HSTS_MAX_AGE_SECS: u64 = 63_072_000;

/// Configuration for [`security_headers_middleware`].
#[derive(Debug, Clone)]
pub struct SecurityHeadersConfig {
    /// Enables `Strict-Transport-Security`.
    pub hsts_enabled: bool,
    /// If `true`, emits HSTS even when the inner hop is plain HTTP without `X-Forwarded-Proto: https`.
    pub hsts_always: bool,
    /// `max-age` directive value in seconds.
    pub hsts_max_age_secs: u64,
    /// Includes `includeSubDomains` in HSTS.
    pub hsts_include_subdomains: bool,
    /// Includes `preload` in HSTS.
    pub hsts_preload: bool,
    /// Sets `Cache-Control: no-store` when the downstream handler did not set one.
    pub default_no_store: bool,
    /// Sets `Cache-Control: no-store` unconditionally (use on private/authenticated routers).
    pub force_no_store: bool,
    /// `Permissions-Policy` header value.
    pub permissions_policy: String,
    /// `Referrer-Policy` header value.
    pub referrer_policy: String,
}

impl Default for SecurityHeadersConfig {
    fn default() -> Self {
        Self {
            hsts_enabled: true,
            hsts_always: false,
            hsts_max_age_secs: DEFAULT_HSTS_MAX_AGE_SECS,
            hsts_include_subdomains: true,
            hsts_preload: true,
            default_no_store: true,
            force_no_store: false,
            permissions_policy: DEFAULT_PERMISSIONS_POLICY.to_owned(),
            referrer_policy: DEFAULT_REFERRER_POLICY.to_owned(),
        }
    }
}

impl SecurityHeadersConfig {
    /// Builds the rendered `Strict-Transport-Security` header value if enabled.
    pub fn hsts_header_value(&self) -> Option<HeaderValue> {
        if !self.hsts_enabled {
            return None;
        }
        let max_age = if self.hsts_max_age_secs == 0 {
            DEFAULT_HSTS_MAX_AGE_SECS
        } else {
            self.hsts_max_age_secs
        };
        let mut v = format!("max-age={max_age}");
        if self.hsts_include_subdomains {
            v.push_str("; includeSubDomains");
        }
        if self.hsts_preload {
            v.push_str("; preload");
        }
        HeaderValue::from_str(&v).ok()
    }
}

/// Axum middleware that stamps hardened HTTP security headers onto every response.
///
/// Mount with `axum::middleware::from_fn_with_state(config, security_headers_middleware)`.
pub async fn security_headers_middleware(
    State(config): State<SecurityHeadersConfig>,
    request: Request,
    next: Next,
) -> Response {
    let is_https = request_was_https(&request);
    let mut response = next.run(request).await;
    let headers = response.headers_mut();

    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"));
    headers.insert(http::header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'; base-uri 'none'"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));

    if let Ok(rp) = HeaderValue::from_str(&config.referrer_policy) {
        headers.insert(header::REFERRER_POLICY, rp);
    }
    if let Ok(pp) = HeaderValue::from_str(&config.permissions_policy) {
        headers.insert(HeaderName::from_static("permissions-policy"), pp);
    }

    if config.hsts_enabled && (config.hsts_always || is_https) {
        if let Some(hsts) = config.hsts_header_value() {
            headers.insert(header::STRICT_TRANSPORT_SECURITY, hsts);
        }
    }

    if config.force_no_store || (config.default_no_store && !headers.contains_key(header::CACHE_CONTROL)) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }

    response
}

/// Axum middleware for private/authenticated route groups that unconditionally forces
/// `Cache-Control: no-store` and `CDN-Cache-Control: private, no-store`.
pub async fn private_no_store_middleware(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        HeaderName::from_static("cdn-cache-control"),
        HeaderValue::from_static("private, no-store"),
    );
    response
}

fn request_was_https(request: &Request) -> bool {
    if request
        .uri()
        .scheme_str()
        .map(|s| s.eq_ignore_ascii_case("https"))
        .unwrap_or(false)
    {
        return true;
    }
    if let Some(proto) = request
        .headers()
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
    {
        if proto.trim().eq_ignore_ascii_case("https") {
            return true;
        }
    }
    if let Some(cf_visitor) = request
        .headers()
        .get("cf-visitor")
        .and_then(|v| v.to_str().ok())
    {
        if cf_visitor.trim().eq_ignore_ascii_case(r#"{"scheme":"https"}"#) {
            return true;
        }
    }
    false
}

/// Errors returned by HMAC webhook signature signing/verification.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum WebhookError {
    #[error("webhook secret must not be empty")]
    EmptySecret,
    #[error("invalid webhook signature encoding")]
    InvalidSignatureEncoding,
    #[error("webhook signature mismatch")]
    SignatureMismatch,
}

/// Computes a lowercase hex HMAC-SHA-256 signature for `payload` using `secret`.
pub fn sign_webhook_hmac_sha256(secret: &[u8], payload: &[u8]) -> Result<String, WebhookError> {
    if secret.is_empty() {
        return Err(WebhookError::EmptySecret);
    }
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any non-empty key");
    mac.update(payload);
    Ok(hex::encode(mac.finalize().into_bytes()))
}

/// Verifies an HMAC-SHA-256 webhook signature in constant time using `hmac` + `sha2` + `subtle`.
///
/// Accepts raw lowercase/uppercase hex, optional `sha256=` prefix, or standard/URL-safe base64.
pub fn verify_webhook_hmac_sha256(
    secret: &[u8],
    payload: &[u8],
    provided_signature: &str,
) -> Result<(), WebhookError> {
    if secret.is_empty() {
        return Err(WebhookError::EmptySecret);
    }
    let trimmed = provided_signature.trim();
    let stripped = trimmed
        .strip_prefix("sha256=")
        .or_else(|| trimmed.strip_prefix("SHA256="))
        .unwrap_or(trimmed);

    let provided_bytes = hex::decode(stripped)
        .or_else(|_| STANDARD.decode(stripped))
        .or_else(|_| URL_SAFE_NO_PAD.decode(stripped))
        .map_err(|_| WebhookError::InvalidSignatureEncoding)?;

    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any non-empty key");
    mac.update(payload);
    let expected = mac.finalize().into_bytes();

    if provided_bytes.len() != expected.len() {
        return Err(WebhookError::SignatureMismatch);
    }

    if bool::from(expected.as_slice().ct_eq(provided_bytes.as_slice())) {
        Ok(())
    } else {
        Err(WebhookError::SignatureMismatch)
    }
}

/// Constant-time shared-secret verification for header or query webhook keys
/// (mirrors Go's `CryptoRefillsWebhook`, evaluating both candidates without short-circuiting).
pub fn verify_webhook_shared_secret(
    expected_secret: &str,
    header_candidate: Option<&str>,
    query_candidate: Option<&str>,
) -> bool {
    if expected_secret.is_empty() {
        return false;
    }
    let want = expected_secret.as_bytes();
    let check = |cand: Option<&str>| -> u8 {
        match cand {
            Some(s) if s.as_bytes().len() == want.len() => s.as_bytes().ct_eq(want).unwrap_u8(),
            _ => 0,
        }
    };
    let ok_header = check(header_candidate);
    let ok_query = check(query_candidate);
    (ok_header | ok_query) == 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::middleware::{from_fn, from_fn_with_state};
    use axum::routing::get;
    use axum::Router;
    use http::StatusCode;
    use tower::ServiceExt;

    #[tokio::test]
    async fn middleware_sets_all_strict_security_headers() {
        let cfg = SecurityHeadersConfig::default();
        let app = Router::new()
            .route("/private", get(|| async { "secret" }))
            .route(
                "/public",
                get(|| async {
                    (
                        [(header::CACHE_CONTROL, "public, max-age=300")],
                        "catalog",
                    )
                }),
            )
            .layer(from_fn_with_state(cfg, security_headers_middleware));

        let req = Request::builder()
            .uri("/private")
            .header("x-forwarded-proto", "https")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let h = resp.headers();
        assert_eq!(h.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
        assert_eq!(h.get(header::X_FRAME_OPTIONS).unwrap(), "DENY");
        assert_eq!(
            h.get(header::REFERRER_POLICY).unwrap(),
            "strict-origin-when-cross-origin"
        );
        assert_eq!(
            h.get("permissions-policy").unwrap(),
            DEFAULT_PERMISSIONS_POLICY
        );
        assert_eq!(
            h.get(header::STRICT_TRANSPORT_SECURITY).unwrap(),
            "max-age=63072000; includeSubDomains; preload"
        );
        assert_eq!(h.get(header::CACHE_CONTROL).unwrap(), "no-store");

        // Public route keeps its explicit Cache-Control header.
        let req_pub = Request::builder().uri("/public").body(Body::empty()).unwrap();
        let resp_pub = app.oneshot(req_pub).await.unwrap();
        assert_eq!(
            resp_pub.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=300"
        );
        // Plain HTTP without X-Forwarded-Proto omits HSTS.
        assert!(resp_pub
            .headers()
            .get(header::STRICT_TRANSPORT_SECURITY)
            .is_none());
    }

    #[tokio::test]
    async fn private_no_store_middleware_overrides_cache_control() {
        let app = Router::new()
            .route(
                "/me",
                get(|| async { ([(header::CACHE_CONTROL, "public, max-age=60")], "me") }),
            )
            .layer(from_fn(private_no_store_middleware));

        let resp = app
            .oneshot(Request::builder().uri("/me").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.headers().get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(
            resp.headers().get("cdn-cache-control").unwrap(),
            "private, no-store"
        );
    }

    #[test]
    fn webhook_hmac_verification_is_constant_time_and_rejects_tampering() {
        let secret = b"super-secret-webhook-signing-key";
        let payload = br#"{"order_id":"ord_123","status":"fulfilled"}"#;
        let hex_sig = sign_webhook_hmac_sha256(secret, payload).unwrap();

        assert!(verify_webhook_hmac_sha256(secret, payload, &hex_sig).is_ok());
        assert!(verify_webhook_hmac_sha256(secret, payload, &format!("sha256={hex_sig}")).is_ok());

        // Tampered payload fails.
        assert_eq!(
            verify_webhook_hmac_sha256(secret, br#"{"order_id":"ord_999"}"#, &hex_sig),
            Err(WebhookError::SignatureMismatch)
        );
        // Wrong secret fails.
        assert_eq!(
            verify_webhook_hmac_sha256(b"other-secret", payload, &hex_sig),
            Err(WebhookError::SignatureMismatch)
        );
    }

    #[test]
    fn webhook_shared_secret_checks_header_and_query() {
        assert!(verify_webhook_shared_secret("sec123", Some("sec123"), None));
        assert!(verify_webhook_shared_secret("sec123", None, Some("sec123")));
        assert!(!verify_webhook_shared_secret("sec123", Some("wrong"), Some("nope")));
        assert!(!verify_webhook_shared_secret("", Some(""), None));
    }
}
