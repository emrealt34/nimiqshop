//! Hardened HS256 JWT issuance, strict verification, and lock-free revocation denylist.
//!
//! Security guarantees:
//! - Explicit `HS256` algorithm enforcement on both header pre-check and `Validation`
//!   (blocks `alg: none` and RSA/HMAC algorithm confusion).
//! - Strict validation of `iss`, `aud`, `exp`, `nbf`, `iat`, `sub`, and `jti`.
//! - Maximum token byte-length cap (`4096` bytes by default) to prevent base64/JSON DoS.
//! - Lock-free `DashMap` revocation denylist keyed by `jti` with bounded capacity and TTL cleanup.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use jsonwebtoken::{decode, decode_header, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// Minimum allowed HMAC-SHA256 signing secret length (256 bits).
pub const MIN_JWT_SECRET_BYTES: usize = 32;

/// Default maximum token length in bytes before parsing (matches Go's `maxBearerLen`).
pub const DEFAULT_MAX_TOKEN_LEN: usize = 4096;

/// Default bounded capacity for the in-memory revocation denylist.
pub const DEFAULT_DENYLIST_CAPACITY: usize = 500_000;

/// Errors returned by JWT issuance, verification, and revocation operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum JwtError {
    #[error("JWT signing secret must be at least {MIN_JWT_SECRET_BYTES} bytes")]
    WeakSecret,
    #[error("JWT issuer and audience must be non-empty")]
    InvalidConfig,
    #[error("token exceeds maximum allowed length of {max} bytes")]
    TokenTooLarge { max: usize },
    #[error("unexpected or disallowed JWT signing algorithm")]
    InvalidAlgorithm,
    #[error("token has been revoked")]
    TokenRevoked,
    #[error("missing or empty required claim: {0}")]
    MissingClaim(&'static str),
    #[error("invalid or expired token: {0}")]
    InvalidToken(String),
    #[error("failed to encode token: {0}")]
    EncodingFailed(String),
    #[error("system clock error")]
    ClockError,
}

/// Configuration for [`JwtService`].
#[derive(Debug, Clone)]
pub struct JwtConfig {
    /// HS256 shared signing secret (must be >= 32 bytes).
    pub secret: String,
    /// Expected `iss` claim.
    pub issuer: String,
    /// Expected `aud` claim.
    pub audience: String,
    /// Default token lifetime when `issue_session_token` is called with `ttl = None`.
    pub default_ttl: Duration,
    /// Allowed clock skew leeway in seconds for `exp`/`nbf` validation.
    pub leeway_secs: u64,
    /// Maximum accepted raw JWT length in bytes.
    pub max_token_len: usize,
    /// Maximum entries held in the lock-free revocation denylist.
    pub denylist_capacity: usize,
}

impl JwtConfig {
    /// Creates a hardened configuration with sensible production defaults.
    pub fn new(
        secret: impl Into<String>,
        issuer: impl Into<String>,
        audience: impl Into<String>,
    ) -> Self {
        Self {
            secret: secret.into(),
            issuer: issuer.into(),
            audience: audience.into(),
            // 30-day default customer session matching nimiqshop's JWT_EXPIRY_MINS=43200
            default_ttl: Duration::from_secs(30 * 24 * 60 * 60),
            leeway_secs: 5,
            max_token_len: DEFAULT_MAX_TOKEN_LEN,
            denylist_capacity: DEFAULT_DENYLIST_CAPACITY,
        }
    }
}

/// Verified session JWT claims.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionClaims {
    /// Subject (canonical user ID).
    pub sub: String,
    /// Legacy-compatible user ID field matching Go's `uid` claim.
    pub uid: String,
    /// Token issuer.
    pub iss: String,
    /// Token audience.
    pub aud: String,
    /// Expiration timestamp (Unix seconds).
    pub exp: u64,
    /// Issued-at timestamp (Unix seconds).
    pub iat: u64,
    /// Not-before timestamp (Unix seconds).
    pub nbf: u64,
    /// Unique JWT ID used for revocation tracking.
    pub jti: String,
    /// Optional role label (e.g. `"customer"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

/// Lock-free, bounded-capacity token revocation denylist keyed by `jti`.
#[derive(Debug)]
pub struct TokenDenylist {
    entries: DashMap<String, u64>,
    max_entries: usize,
}

impl TokenDenylist {
    /// Creates a new denylist with the given maximum capacity.
    pub fn new(max_entries: usize) -> Self {
        Self {
            entries: DashMap::new(),
            max_entries: max_entries.max(1),
        }
    }

    /// Revokes a token ID (`jti`) until its expiration timestamp (`exp_unix`).
    ///
    /// Already-expired tokens are ignored. If the map is at capacity, expired entries
    /// are swept first; if still full, the soonest-expiring entry is evicted to keep
    /// memory strictly bounded.
    pub fn revoke(&self, jti: impl Into<String>, exp_unix: u64) {
        let now = unix_now().unwrap_or(0);
        if exp_unix <= now {
            return;
        }

        if self.entries.len() >= self.max_entries {
            self.cleanup_expired_at(now);
            if self.entries.len() >= self.max_entries {
                if let Some(evict_key) = self
                    .entries
                    .iter()
                    .min_by_key(|entry| *entry.value())
                    .map(|entry| entry.key().clone())
                {
                    self.entries.remove(&evict_key);
                }
            }
        }

        self.entries.insert(jti.into(), exp_unix);
    }

    /// Returns `true` if the given `jti` is currently revoked and not yet expired.
    pub fn is_revoked(&self, jti: &str) -> bool {
        let now = unix_now().unwrap_or(0);
        if let Some(entry) = self.entries.get(jti) {
            let exp = *entry.value();
            drop(entry);
            if exp <= now {
                self.entries.remove(jti);
                return false;
            }
            return true;
        }
        false
    }

    /// Removes all expired revocation entries and returns the number removed.
    pub fn cleanup_expired(&self) -> usize {
        let now = unix_now().unwrap_or(0);
        self.cleanup_expired_at(now)
    }

    fn cleanup_expired_at(&self, now: u64) -> usize {
        let before = self.entries.len();
        self.entries.retain(|_, exp| *exp > now);
        before.saturating_sub(self.entries.len())
    }

    /// Returns the number of tracked revocations.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no revocations are currently stored.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Hardened HS256 JWT issuer and verifier with integrated revocation denylist.
#[derive(Clone)]
pub struct JwtService {
    config: JwtConfig,
    encoding_key: EncodingKey,
    decoding_key: DecodingKey,
    validation: Validation,
    denylist: Arc<TokenDenylist>,
}

impl std::fmt::Debug for JwtService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JwtService")
            .field("issuer", &self.config.issuer)
            .field("audience", &self.config.audience)
            .field("max_token_len", &self.config.max_token_len)
            .field("denylist_len", &self.denylist.len())
            .finish()
    }
}

impl JwtService {
    /// Builds a new `JwtService`, rejecting weak secrets (< 32 bytes) or empty `iss`/`aud`.
    pub fn new(config: JwtConfig) -> Result<Self, JwtError> {
        if config.secret.len() < MIN_JWT_SECRET_BYTES {
            return Err(JwtError::WeakSecret);
        }
        if config.issuer.trim().is_empty() || config.audience.trim().is_empty() {
            return Err(JwtError::InvalidConfig);
        }

        let encoding_key = EncodingKey::from_secret(config.secret.as_bytes())
            .map_err(|_| JwtError::InvalidConfig)?;
        let decoding_key = DecodingKey::from_secret(config.secret.as_bytes())
            .map_err(|_| JwtError::InvalidConfig)?;

        let mut validation = Validation::new(Algorithm::HS256);
        validation.algorithms = vec![Algorithm::HS256];
        validation.validate_exp = true;
        validation.validate_nbf = true;
        validation.leeway = config.leeway_secs;
        validation.set_issuer(&[config.issuer.as_str()]);
        validation.set_audience(&[config.audience.as_str()]);
        validation.set_required_spec_claims(&["exp", "nbf", "iat", "iss", "aud", "sub", "jti"]);

        let denylist = Arc::new(TokenDenylist::new(config.denylist_capacity));

        Ok(Self {
            config,
            encoding_key,
            decoding_key,
            validation,
            denylist,
        })
    }

    /// Issues a signed HS256 session JWT with strict `iss`/`aud`/`exp`/`nbf`/`iat`/`jti` claims.
    pub fn issue_session_token(
        &self,
        user_id: &str,
        role: Option<String>,
        ttl: Option<Duration>,
    ) -> Result<(String, SessionClaims), JwtError> {
        if user_id.trim().is_empty() {
            return Err(JwtError::MissingClaim("sub"));
        }

        let now = unix_now()?;
        let lifetime = ttl.unwrap_or(self.config.default_ttl);
        let exp = now.saturating_add(lifetime.as_secs().max(1));

        let claims = SessionClaims {
            sub: user_id.to_owned(),
            uid: user_id.to_owned(),
            iss: self.config.issuer.clone(),
            aud: self.config.audience.clone(),
            exp,
            iat: now,
            nbf: now,
            jti: Uuid::new_v4().to_string(),
            role,
        };

        let header = Header::new(Algorithm::HS256);
        let token = encode(&header, &claims, &self.encoding_key)
            .map_err(|e| JwtError::EncodingFailed(e.to_string()))?;

        Ok((token, claims))
    }

    /// Verifies a raw JWT string, enforcing:
    /// 1. Byte-length ceiling (`max_token_len`)
    /// 2. Explicit `HS256` algorithm header (blocks `alg: none` and algorithm confusion)
    /// 3. Cryptographic signature and `iss`/`aud`/`exp`/`nbf`/`iat`/`sub`/`jti` claims
    /// 4. Denylist revocation check
    pub fn verify_session_token(&self, raw_token: &str) -> Result<SessionClaims, JwtError> {
        if raw_token.len() > self.config.max_token_len {
            return Err(JwtError::TokenTooLarge {
                max: self.config.max_token_len,
            });
        }

        let header = decode_header(raw_token).map_err(|e| JwtError::InvalidToken(e.to_string()))?;
        if header.alg != Algorithm::HS256 {
            return Err(JwtError::InvalidAlgorithm);
        }

        let token_data = decode::<SessionClaims>(raw_token, &self.decoding_key, &self.validation)
            .map_err(|e| JwtError::InvalidToken(e.to_string()))?;

        let claims = token_data.claims;
        if claims.sub.trim().is_empty() {
            return Err(JwtError::MissingClaim("sub"));
        }
        if claims.uid.trim().is_empty() || claims.uid != claims.sub {
            return Err(JwtError::MissingClaim("uid"));
        }
        if claims.jti.trim().is_empty() {
            return Err(JwtError::MissingClaim("jti"));
        }
        if self.denylist.is_revoked(&claims.jti) {
            return Err(JwtError::TokenRevoked);
        }

        Ok(claims)
    }

    /// Verifies and revokes a raw token, adding its `jti` to the denylist until `exp`.
    pub fn revoke_token(&self, raw_token: &str) -> Result<SessionClaims, JwtError> {
        let claims = self.verify_session_token(raw_token)?;
        self.denylist.revoke(claims.jti.clone(), claims.exp);
        Ok(claims)
    }

    /// Directly revokes a known `jti` until its `exp_unix` timestamp.
    pub fn revoke_jti(&self, jti: impl Into<String>, exp_unix: u64) {
        self.denylist.revoke(jti, exp_unix);
    }

    /// Returns `true` when less than half of the session's total lifetime remains,
    /// mirroring Go's sliding renewal policy (`sessionNeedsRenewal`).
    pub fn needs_sliding_renewal(&self, claims: &SessionClaims, total_ttl: Duration) -> bool {
        let total_secs = total_ttl.as_secs();
        if total_secs == 0 {
            return false;
        }
        let Ok(now) = unix_now() else {
            return false;
        };
        let remaining = claims.exp.saturating_sub(now);
        remaining < total_secs / 2
    }

    /// Returns a shared reference to the underlying revocation denylist.
    pub fn denylist(&self) -> &TokenDenylist {
        &self.denylist
    }
}

fn unix_now() -> Result<u64, JwtError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| JwtError::ClockError)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    const TEST_SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";

    fn test_service() -> JwtService {
        let mut cfg = JwtConfig::new(TEST_SECRET, "nimiqshop-api", "nimiqshop-web");
        cfg.leeway_secs = 0;
        JwtService::new(cfg).expect("valid config")
    }

    #[test]
    fn rejects_weak_secret() {
        let cfg = JwtConfig::new("short-secret", "iss", "aud");
        assert_eq!(JwtService::new(cfg).unwrap_err(), JwtError::WeakSecret);
    }

    #[test]
    fn issue_and_verify_roundtrip() {
        let svc = test_service();
        let (tok, issued) = svc
            .issue_session_token("user-123", Some("customer".into()), Some(Duration::from_secs(3600)))
            .unwrap();
        let verified = svc.verify_session_token(&tok).unwrap();
        assert_eq!(verified, issued);
        assert_eq!(verified.sub, "user-123");
        assert_eq!(verified.uid, "user-123");
        assert_eq!(verified.iss, "nimiqshop-api");
        assert_eq!(verified.aud, "nimiqshop-web");
    }

    #[test]
    fn rejects_alg_none_attack() {
        let svc = test_service();
        let now = unix_now().unwrap();
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(
            serde_json::json!({
                "sub": "attacker",
                "uid": "attacker",
                "iss": "nimiqshop-api",
                "aud": "nimiqshop-web",
                "exp": now + 3600,
                "iat": now,
                "nbf": now,
                "jti": Uuid::new_v4().to_string(),
            })
            .to_string(),
        );
        let forged = format!("{header}.{payload}.");
        let err = svc.verify_session_token(&forged).unwrap_err();
        assert!(matches!(err, JwtError::InvalidAlgorithm | JwtError::InvalidToken(_)));
    }

    #[test]
    fn rejects_hs512_algorithm_confusion() {
        let svc = test_service();
        let now = unix_now().unwrap();
        let claims = SessionClaims {
            sub: "u1".into(),
            uid: "u1".into(),
            iss: "nimiqshop-api".into(),
            aud: "nimiqshop-web".into(),
            exp: now + 3600,
            iat: now,
            nbf: now,
            jti: Uuid::new_v4().to_string(),
            role: None,
        };
        let tok = encode(
            &Header::new(Algorithm::HS512),
            &claims,
            &EncodingKey::from_secret(TEST_SECRET.as_bytes()).unwrap(),
        )
        .unwrap();
        assert_eq!(svc.verify_session_token(&tok).unwrap_err(), JwtError::InvalidAlgorithm);
    }

    #[test]
    fn rejects_wrong_issuer_and_audience() {
        let svc = test_service();
        let other_cfg = JwtConfig::new(TEST_SECRET, "other-issuer", "nimiqshop-web");
        let other = JwtService::new(other_cfg).unwrap();
        let (tok, _) = other.issue_session_token("u1", None, None).unwrap();
        assert!(matches!(svc.verify_session_token(&tok), Err(JwtError::InvalidToken(_))));

        let other_aud_cfg = JwtConfig::new(TEST_SECRET, "nimiqshop-api", "other-aud");
        let other_aud = JwtService::new(other_aud_cfg).unwrap();
        let (tok2, _) = other_aud.issue_session_token("u1", None, None).unwrap();
        assert!(matches!(svc.verify_session_token(&tok2), Err(JwtError::InvalidToken(_))));
    }

    #[test]
    fn rejects_future_nbf_and_expired_exp() {
        let svc = test_service();
        let now = unix_now().unwrap();
        let future_claims = SessionClaims {
            sub: "u1".into(),
            uid: "u1".into(),
            iss: "nimiqshop-api".into(),
            aud: "nimiqshop-web".into(),
            exp: now + 3600,
            iat: now,
            nbf: now + 600,
            jti: Uuid::new_v4().to_string(),
            role: None,
        };
        let tok = encode(
            &Header::new(Algorithm::HS256),
            &future_claims,
            &EncodingKey::from_secret(TEST_SECRET.as_bytes()).unwrap(),
        )
        .unwrap();
        assert!(matches!(svc.verify_session_token(&tok), Err(JwtError::InvalidToken(_))));

        let expired_claims = SessionClaims {
            exp: now.saturating_sub(10),
            nbf: now.saturating_sub(100),
            iat: now.saturating_sub(100),
            ..future_claims
        };
        let tok_exp = encode(
            &Header::new(Algorithm::HS256),
            &expired_claims,
            &EncodingKey::from_secret(TEST_SECRET.as_bytes()).unwrap(),
        )
        .unwrap();
        assert!(matches!(svc.verify_session_token(&tok_exp), Err(JwtError::InvalidToken(_))));
    }

    #[test]
    fn rejects_oversized_token() {
        let svc = test_service();
        let huge = "a".repeat(DEFAULT_MAX_TOKEN_LEN + 1);
        assert_eq!(
            svc.verify_session_token(&huge).unwrap_err(),
            JwtError::TokenTooLarge {
                max: DEFAULT_MAX_TOKEN_LEN
            }
        );
    }

    #[test]
    fn revocation_denylist_blocks_reused_token_and_bounds_capacity() {
        let mut cfg = JwtConfig::new(TEST_SECRET, "nimiqshop-api", "nimiqshop-web");
        cfg.denylist_capacity = 2;
        let svc = JwtService::new(cfg).unwrap();

        let (tok, claims) = svc
            .issue_session_token("u1", None, Some(Duration::from_secs(3600)))
            .unwrap();
        assert!(svc.verify_session_token(&tok).is_ok());
        svc.revoke_token(&tok).unwrap();
        assert_eq!(svc.verify_session_token(&tok).unwrap_err(), JwtError::TokenRevoked);
        assert!(svc.denylist().is_revoked(&claims.jti));

        // Exceed capacity and verify bounded size.
        let now = unix_now().unwrap();
        svc.revoke_jti("jti-a", now + 100);
        svc.revoke_jti("jti-b", now + 200);
        svc.revoke_jti("jti-c", now + 300);
        assert!(svc.denylist().len() <= 2);
    }
}
