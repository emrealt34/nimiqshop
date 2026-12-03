//! Self-contained authentication, cryptography, rate-limiting, and HTTP security
//! primitives for the `nimiqshop` Rust backend.
//!
//! This crate intentionally has zero dependencies on domain or storage crates so
//! it can be compiled, audited, and tested in complete isolation.

pub mod challenge;
pub mod client_ip;
pub mod cloudflare;
pub mod headers;
pub mod jwt;
pub mod nimiq_sig;
pub mod password;
pub mod rate_limit;

pub use challenge::{
    ChallengeConfig, ChallengeError, ChallengePurpose, ChallengeStore, IssuedChallenge,
};
pub use client_ip::{
    resolve_client_ip, ClientIpError, ClientIpInfo, ClientIpSource, ProxyHeaderMode, ProxyPolicy,
    PROXY_SECRET_HEADER,
};
pub use cloudflare::{
    cloudflare_tunnel_middleware, is_strict_loopback_ip, is_valid_cf_ray,
    CloudflareTunnelConfig, CloudflareTunnelError, VerifiedTunnelClient, ADMIN_PATH_PREFIX,
    CF_ACCESS_JWT_ASSERTION_HEADER, CF_CONNECTING_IP_HEADER, CF_IPCOUNTRY_HEADER, CF_RAY_HEADER,
    FORBIDDEN_TUNNEL_BODY, HEALTHCHECK_PATH, TUNNEL_SECRET_HEADER,
};
pub use headers::{
    private_no_store_middleware, security_headers_middleware, sign_webhook_hmac_sha256,
    verify_webhook_hmac_sha256, verify_webhook_shared_secret, SecurityHeadersConfig, WebhookError,
};
pub use jwt::{JwtConfig, JwtError, JwtService, SessionClaims, TokenDenylist};
pub use nimiq_sig::{
    address_from_public_key, decode_flexible_bytes, hash_public_key, login_challenge_message,
    normalize_address, pretty_address, signed_message_digest, validate_address,
    verify_signed_message, NimiqSigError, NIMIQ_SIGNED_MESSAGE_PREFIX,
};
pub use password::{
    constant_time_eq, hash_password, hash_password_with_policy, totp_provisioning_uri,
    validate_argon2id_phc, validate_argon2id_phc_with_policy, validate_totp_secret,
    verify_password, verify_password_or_dummy, verify_totp_sha256, Argon2Policy, ParsedArgon2Phc,
    PasswordError, DUMMY_ADMIN_PASSWORD_HASH,
};
pub use rate_limit::{
    RateLimitDecision, RateLimitTier, RateLimiterConfig, TierConfig, TieredRateLimiter,
};
