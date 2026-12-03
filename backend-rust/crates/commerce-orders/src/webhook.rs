//! Mandatory HMAC-SHA256 webhook signature and replay-timestamp verification
//! for `POST /api/webhooks/cryptorefills`.

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use thiserror::Error;

use crate::models::WebhookPayload;

type HmacSha256 = Hmac<Sha256>;

/// Default allowed clock skew / replay window in seconds (5 minutes).
pub const DEFAULT_MAX_TIMESTAMP_SKEW_SECS: i64 = 300;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookConfig {
    /// Shared HMAC-SHA256 signing secret.
    pub secret: String,
    /// Maximum allowed difference between webhook timestamp and current UTC time.
    pub max_timestamp_skew_secs: i64,
    /// When `true` (default / production), missing or invalid signatures are
    /// always rejected.
    pub require_signature: bool,
}

impl WebhookConfig {
    /// Production configuration: enforces non-empty secret, mandatory signature,
    /// and a 300-second replay window.
    pub fn production(secret: impl Into<String>) -> Self {
        Self {
            secret: secret.into(),
            max_timestamp_skew_secs: DEFAULT_MAX_TIMESTAMP_SKEW_SECS,
            require_signature: true,
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum WebhookError {
    #[error("webhooks are not configured")]
    NotConfigured,

    #[error("missing webhook signature header")]
    MissingSignature,

    #[error("invalid webhook signature")]
    InvalidSignature,

    #[error("missing webhook timestamp header")]
    MissingTimestamp,

    #[error("invalid webhook timestamp header")]
    InvalidTimestamp,

    #[error("webhook timestamp outside allowed replay window ({skew_secs}s > {max_skew_secs}s)")]
    TimestampOutOfRange { skew_secs: i64, max_skew_secs: i64 },

    #[error("invalid webhook payload")]
    InvalidPayload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedWebhook {
    pub payload: WebhookPayload,
    pub timestamp: i64,
}

/// Verifies inbound Cryptorefills webhooks using constant-time HMAC-SHA256
/// over `"{timestamp}.{raw_body}"` and enforces a bounded replay window.
#[derive(Debug, Clone)]
pub struct WebhookVerifier {
    config: WebhookConfig,
}

impl WebhookVerifier {
    pub fn new(config: WebhookConfig) -> Self {
        Self { config }
    }

    pub fn production(secret: impl Into<String>) -> Self {
        Self::new(WebhookConfig::production(secret))
    }

    /// Computes the lowercase hex HMAC-SHA256 signature for `"{timestamp}.{body}"`.
    pub fn compute_signature(secret: &str, timestamp: i64, body: &[u8]) -> String {
        let mut mac =
            HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
        mac.update(timestamp.to_string().as_bytes());
        mac.update(b".");
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    /// Verifies signature, replay timestamp, and parses the JSON payload.
    ///
    /// Accepts raw lowercase/uppercase hex or `"sha256=<hex>"` in `signature_header`.
    pub fn verify(
        &self,
        signature_header: Option<&str>,
        timestamp_header: Option<&str>,
        body: &[u8],
        now: DateTime<Utc>,
    ) -> Result<VerifiedWebhook, WebhookError> {
        if self.config.secret.is_empty() {
            return Err(WebhookError::NotConfigured);
        }

        let ts_raw = timestamp_header
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(WebhookError::MissingTimestamp)?;
        let timestamp: i64 = ts_raw
            .parse()
            .map_err(|_| WebhookError::InvalidTimestamp)?;

        if timestamp <= 0 {
            return Err(WebhookError::InvalidTimestamp);
        }
        let skew_u64 = now.timestamp().abs_diff(timestamp);
        let skew = i64::try_from(skew_u64).unwrap_or(i64::MAX);
        if skew > self.config.max_timestamp_skew_secs {
            return Err(WebhookError::TimestampOutOfRange {
                skew_secs: skew,
                max_skew_secs: self.config.max_timestamp_skew_secs,
            });
        }

        let sig_raw = signature_header
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if self.config.require_signature || sig_raw.is_some() {
            let sig_str = sig_raw.ok_or(WebhookError::MissingSignature)?;
            let sig_hex = sig_str
                .strip_prefix("sha256=")
                .or_else(|| sig_str.strip_prefix("SHA256="))
                .unwrap_or(sig_str);
            let provided_bytes =
                hex::decode(sig_hex).map_err(|_| WebhookError::InvalidSignature)?;
            let expected_hex = Self::compute_signature(&self.config.secret, timestamp, body);
            let expected_bytes =
                hex::decode(expected_hex).expect("hex from finalize is always valid");

            if provided_bytes.len() != expected_bytes.len()
                || !bool::from(provided_bytes.ct_eq(&expected_bytes))
            {
                return Err(WebhookError::InvalidSignature);
            }
        }

        let payload = parse_webhook_payload(body).ok_or(WebhookError::InvalidPayload)?;
        Ok(VerifiedWebhook { payload, timestamp })
    }

    /// Constant-time comparison helper for legacy shared-key header/query fallback.
    pub fn verify_shared_key(&self, candidate: &str) -> bool {
        if self.config.secret.is_empty() {
            return false;
        }
        let a = candidate.as_bytes();
        let b = self.config.secret.as_bytes();
        a.len() == b.len() && bool::from(a.ct_eq(b))
    }
}

/// Defensively parses Cryptorefills webhook payloads, accepting documented field
/// names and common aliases (`order_id`/`orderId`/`id`/`reference_id`,
/// `status`/`state`/`order_status`), matching Go `cryptorefills.ParseWebhookPayload`.
pub fn parse_webhook_payload(raw: &[u8]) -> Option<WebhookPayload> {
    let obj: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(raw).ok()?;
    let peek = |keys: &[&str]| -> Option<String> {
        for &k in keys {
            if let Some(serde_json::Value::String(s)) = obj.get(k) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
        None
    };
    let order_id = peek(&["order_id", "orderId", "id", "reference_id"])?;
    let status = peek(&["status", "state", "order_status"]).unwrap_or_default();
    Some(WebhookPayload { order_id, status })
}

#[cfg(test)]
mod r2_overflow_tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn test_webhook_extreme_timestamp_no_overflow() {
        let v = WebhookVerifier::production("secret-key-at-least-32-bytes-long-2026");
        let body = br#"{"orderId":"X","order_status":"DONE"}"#;
        let now = Utc::now();
        assert!(v.verify(Some("00"), Some(&i64::MIN.to_string()), body, now).is_err());
        assert!(v.verify(Some("00"), Some(&i64::MAX.to_string()), body, now).is_err());
    }
}
