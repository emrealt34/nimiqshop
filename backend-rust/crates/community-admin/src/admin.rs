//! Admin dashboard KPIs, audit log entry builder (with secret metadata
//! redaction), secret-redacting env var filter for `/api/admin/env`, and safe
//! reset preview/confirmation guard.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::cashback::nim_from_luna;

/// Exact confirmation phrase required to execute a destructive shop data reset.
pub const RESET_CONFIRMATION_PHRASE: &str = "RESET ALL DATA";
/// Redacted placeholder emitted for secret environment variables and audit fields.
pub const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

/// Substrings that identify a secret environment variable or metadata key
/// (matched case-insensitively).
const SECRET_KEY_PATTERNS: &[&str] = &[
    "SECRET",
    "KEY",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "PASS",
    "SEED",
    "PRIVATE",
    "MNEMONIC",
    "CREDENTIAL",
    "AUTH",
    "JWT",
    "SIGNING",
    "CERT",
    "DSN",
    "DATABASE_URL",
    "COOKIE",
    "WEBHOOK",
];

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AdminError {
    #[error("confirmation phrase mismatch: expected exact phrase {expected:?}")]
    InvalidConfirmationPhrase { expected: &'static str },
    #[error("invalid environment variable name: {0}")]
    InvalidEnvKey(String),
    #[error("audit actor_id cannot be empty")]
    EmptyAuditActor,
    #[error("audit action cannot be empty")]
    EmptyAuditAction,
}

/// Operational queue counters shown on the admin dashboard.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueMetrics {
    pub quotes_awaiting_payment: u64,
    pub manual_review: u64,
    pub orders_processing: u64,
    pub open_support_tickets: u64,
    pub supplier_queued: u64,
    pub supplier_queue_actors: u64,
}

/// Customer registration and activity counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayerMetrics {
    pub total_registered: u64,
    pub new_today: u64,
    pub new_this_week: u64,
    pub active_today: u64,
    pub active_this_week: u64,
    pub with_orders: u64,
    pub stakers: u64,
}

/// Cashback payout queue counters and NIM totals.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CashbackQueueMetrics {
    pub pending_count: u64,
    pub pending_luna: u64,
    pub retrying_count: u64,
    pub retrying_luna: u64,
    pub broadcast_count: u64,
    pub broadcast_luna: u64,
    pub paid_count: u64,
    pub paid_luna: u64,
    pub failed_count: u64,
    pub boosted_count: u64,
}

impl CashbackQueueMetrics {
    pub fn sent_count(&self) -> u64 {
        self.broadcast_count.saturating_add(self.paid_count)
    }

    pub fn sent_nim(&self) -> f64 {
        nim_from_luna(self.broadcast_luna.saturating_add(self.paid_luna))
    }

    pub fn in_flight_count(&self) -> u64 {
        self.pending_count.saturating_add(self.retrying_count)
    }

    pub fn in_flight_nim(&self) -> f64 {
        nim_from_luna(self.pending_luna.saturating_add(self.retrying_luna))
    }
}

/// Per-country customer breakdown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CountryMetric {
    pub code: String,
    pub users: u64,
    pub active_today: u64,
    pub active_this_week: u64,
    pub with_orders: u64,
}

/// Complete admin dashboard KPI payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdminDashboardKpis {
    pub total_users: u64,
    pub active_visitors: usize,
    pub queue: QueueMetrics,
    pub players: PlayerMetrics,
    pub cashback_queue: CashbackQueueMetrics,
    pub cashback_sent_nim: f64,
    pub cashback_in_flight_nim: f64,
    pub countries: Vec<CountryMetric>,
    pub placed_country_users: u64,
    pub unknown_country_users: u64,
    pub generated_at: DateTime<Utc>,
}

impl AdminDashboardKpis {
    /// Builds a consistent KPI snapshot with derived rollups.
    pub fn build(
        total_users: u64,
        active_visitors: usize,
        queue: QueueMetrics,
        players: PlayerMetrics,
        cashback_queue: CashbackQueueMetrics,
        countries: Vec<CountryMetric>,
        generated_at: DateTime<Utc>,
    ) -> Self {
        let placed_country_users: u64 = countries.iter().map(|c| c.users).sum();
        let unknown_country_users = total_users.saturating_sub(placed_country_users);
        let cashback_sent_nim = cashback_queue.sent_nim();
        let cashback_in_flight_nim = cashback_queue.in_flight_nim();
        Self {
            total_users,
            active_visitors,
            queue,
            players,
            cashback_queue,
            cashback_sent_nim,
            cashback_in_flight_nim,
            countries,
            placed_country_users,
            unknown_country_users,
            generated_at,
        }
    }
}

/// Immutable operator audit log record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditLogEntry {
    pub actor_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor_username: Option<String>,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip_address: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub created_at: DateTime<Utc>,
}

/// Fluent builder for [`AuditLogEntry`] that automatically redacts any
/// secret-looking metadata keys before persistence.
#[derive(Debug, Default, Clone)]
pub struct AuditLogBuilder {
    actor_id: String,
    actor_username: Option<String>,
    action: String,
    target: Option<String>,
    ip_address: Option<String>,
    metadata: BTreeMap<String, String>,
    created_at: Option<DateTime<Utc>>,
}

impl AuditLogBuilder {
    pub fn new(actor_id: impl Into<String>, action: impl Into<String>) -> Self {
        Self {
            actor_id: actor_id.into(),
            action: action.into(),
            ..Self::default()
        }
    }

    pub fn username(mut self, username: impl Into<String>) -> Self {
        let u = username.into();
        if !u.trim().is_empty() {
            self.actor_username = Some(u.trim().to_string());
        }
        self
    }

    pub fn target(mut self, target: impl Into<String>) -> Self {
        let t = target.into();
        if !t.trim().is_empty() {
            self.target = Some(t.trim().to_string());
        }
        self
    }

    pub fn ip(mut self, ip: impl Into<String>) -> Self {
        let addr = ip.into();
        if !addr.trim().is_empty() {
            self.ip_address = Some(addr.trim().to_string());
        }
        self
    }

    /// Attaches a metadata key/value pair. If `key` matches [`is_secret_env_key`],
    /// its value is automatically replaced with [`REDACTED_PLACEHOLDER`].
    pub fn meta(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        let k = key.into();
        let raw_val = value.into();
        let safe_val = if is_secret_env_key(&k) {
            redact_env_value(&raw_val, true)
        } else {
            raw_val
        };
        self.metadata.insert(k, safe_val);
        self
    }

    pub fn timestamp(mut self, ts: DateTime<Utc>) -> Self {
        self.created_at = Some(ts);
        self
    }

    pub fn build(self) -> Result<AuditLogEntry, AdminError> {
        let actor_id = self.actor_id.trim().to_string();
        if actor_id.is_empty() {
            return Err(AdminError::EmptyAuditActor);
        }
        let action = self.action.trim().to_string();
        if action.is_empty() {
            return Err(AdminError::EmptyAuditAction);
        }
        Ok(AuditLogEntry {
            actor_id,
            actor_username: self.actor_username,
            action,
            target: self.target,
            ip_address: self.ip_address,
            metadata: self.metadata,
            created_at: self.created_at.unwrap_or_else(Utc::now),
        })
    }
}

/// Where an environment variable's active value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvSource {
    Console,
    Host,
    Unset,
}

/// Safe environment variable view returned by `/api/admin/env`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvVarEntry {
    pub key: String,
    pub source: EnvSource,
    pub secret: bool,
    pub is_set: bool,
    /// Redacted (`"[REDACTED]"`) whenever `secret == true` and non-empty.
    pub value: String,
}

/// Returns `true` if `key` matches any sensitive secret pattern (private keys,
/// JWT secrets, wallet seeds, API tokens, passwords, webhook keys, DSNs).
pub fn is_secret_env_key(key: &str) -> bool {
    let upper = key.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return true;
    }
    SECRET_KEY_PATTERNS.iter().any(|pat| upper.contains(pat))
}

/// Validates an environment variable key (`[A-Z][A-Z0-9_]*`, 1..=128 chars).
pub fn validate_env_key(raw: &str) -> Result<String, AdminError> {
    let key = raw.trim();
    if key.is_empty() || key.len() > 128 {
        return Err(AdminError::InvalidEnvKey(raw.to_string()));
    }
    let bytes = key.as_bytes();
    if !bytes[0].is_ascii_uppercase()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
    {
        return Err(AdminError::InvalidEnvKey(raw.to_string()));
    }
    Ok(key.to_string())
}

/// Redacts a secret value so raw private keys, JWT secrets, and API tokens are
/// never returned in `/api/admin/env`.
pub fn redact_env_value(raw: &str, is_secret: bool) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if is_secret {
        REDACTED_PLACEHOLDER.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Filters and sorts environment variables for `/api/admin/env`, redacting
/// every key matched by [`is_secret_env_key`] or listed in `explicit_secret_keys`.
pub fn filter_env_vars<'a, I>(vars: I, explicit_secret_keys: &[&str]) -> Vec<EnvVarEntry>
where
    I: IntoIterator<Item = (&'a str, &'a str, EnvSource)>,
{
    let mut entries: Vec<EnvVarEntry> = vars
        .into_iter()
        .map(|(k, v, source)| {
            let key = k.trim().to_string();
            let secret = is_secret_env_key(&key)
                || explicit_secret_keys
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(&key));
            let trimmed = v.trim();
            let is_set = !trimmed.is_empty();
            let effective_source = if is_set { source } else { EnvSource::Unset };
            EnvVarEntry {
                key,
                source: effective_source,
                secret,
                is_set,
                value: redact_env_value(trimmed, secret),
            }
        })
        .collect();
    entries.sort_by(|a, b| a.key.cmp(&b.key));
    entries
}

/// Single wipeable namespace count in a reset preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetNamespaceCount {
    pub prefix: String,
    pub label: String,
    pub count: u64,
}

/// Read-only preview returned by `GET /api/admin/reset/preview`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetPreview {
    pub namespaces: Vec<ResetNamespaceCount>,
    pub total_records: u64,
    pub confirmation_phrase: String,
    pub kept_resources: Vec<String>,
    pub warning: String,
}

/// Builds the read-only reset preview, omitting zero-count namespaces.
pub fn build_reset_preview(counts: &[ResetNamespaceCount]) -> ResetPreview {
    let namespaces: Vec<ResetNamespaceCount> =
        counts.iter().filter(|n| n.count > 0).cloned().collect();
    let total_records = namespaces.iter().map(|n| n.count).sum();
    ResetPreview {
        namespaces,
        total_records,
        confirmation_phrase: RESET_CONFIRMATION_PHRASE.to_string(),
        kept_resources: vec![
            "Operator accounts and sessions".to_string(),
            "Site settings and meta records".to_string(),
            "Catalog snapshots".to_string(),
        ],
        warning: "Deleting customer data cannot be undone. The operator login you are using now is kept.".to_string(),
    }
}

/// Confirmation guard for `POST /api/admin/reset`. Requires the exact phrase
/// `"RESET ALL DATA"` (trimmed) to prevent accidental or replayed resets.
pub fn verify_reset_confirmation(provided_phrase: &str) -> Result<(), AdminError> {
    if provided_phrase.trim() == RESET_CONFIRMATION_PHRASE {
        Ok(())
    } else {
        Err(AdminError::InvalidConfirmationPhrase {
            expected: RESET_CONFIRMATION_PHRASE,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_filter_redacts_all_secrets_and_preserves_public_vars() {
        let raw = vec![
            ("SITE_HOST", "shop.nimiqbase.com", EnvSource::Host),
            ("JWT_SECRET", "super-secret-jwt-value", EnvSource::Host),
            (
                "CASHBACK_WALLET_SEED",
                "deadbeef0123456789private",
                EnvSource::Host,
            ),
            (
                "MAILTRAP_API_TOKEN",
                "mt_live_secret_token",
                EnvSource::Console,
            ),
            (
                "CRYPTOREFILLS_PARTNER_KEY",
                "cr_partner_xyz",
                EnvSource::Console,
            ),
            ("CUSTOM_SENSITIVE_FIELD", "raw-value", EnvSource::Console),
        ];

        let filtered = filter_env_vars(raw, &["CUSTOM_SENSITIVE_FIELD"]);
        let by_key: BTreeMap<_, _> = filtered.iter().map(|e| (e.key.as_str(), e)).collect();

        assert_eq!(by_key["SITE_HOST"].value, "shop.nimiqbase.com");
        assert!(!by_key["SITE_HOST"].secret);

        for secret_key in [
            "JWT_SECRET",
            "CASHBACK_WALLET_SEED",
            "MAILTRAP_API_TOKEN",
            "CRYPTOREFILLS_PARTNER_KEY",
            "CUSTOM_SENSITIVE_FIELD",
        ] {
            let entry = by_key[secret_key];
            assert!(entry.secret);
            assert!(entry.is_set);
            assert_eq!(entry.value, REDACTED_PLACEHOLDER);
        }
    }

    #[test]
    fn audit_builder_redacts_secret_metadata() {
        let entry = AuditLogBuilder::new("admin-1", "admin.env.set")
            .username("ops")
            .target("MAILTRAP_API_TOKEN")
            .ip("203.0.113.10")
            .meta("api_token", "should-never-appear")
            .meta("env_var_name", "MAILTRAP_API_TOKEN")
            .build()
            .unwrap();

        assert_eq!(entry.metadata["api_token"], REDACTED_PLACEHOLDER);
        assert_eq!(entry.metadata["env_var_name"], "MAILTRAP_API_TOKEN");
    }

    #[test]
    fn reset_preview_and_confirmation_guard() {
        let preview = build_reset_preview(&[
            ResetNamespaceCount {
                prefix: "orders:".into(),
                label: "Orders".into(),
                count: 42,
            },
            ResetNamespaceCount {
                prefix: "empty:".into(),
                label: "Empty".into(),
                count: 0,
            },
        ]);
        assert_eq!(preview.namespaces.len(), 1);
        assert_eq!(preview.total_records, 42);
        assert_eq!(preview.confirmation_phrase, RESET_CONFIRMATION_PHRASE);

        assert!(verify_reset_confirmation("RESET ALL DATA").is_ok());
        assert!(verify_reset_confirmation("  RESET ALL DATA  ").is_ok());
        assert!(verify_reset_confirmation("reset all data").is_err());
        assert!(verify_reset_confirmation("YES").is_err());
        assert!(verify_reset_confirmation("").is_err());
    }

    #[test]
    fn dashboard_kpis_compute_rollups() {
        let kpis = AdminDashboardKpis::build(
            100,
            12,
            QueueMetrics {
                open_support_tickets: 3,
                ..QueueMetrics::default()
            },
            PlayerMetrics {
                total_registered: 100,
                stakers: 25,
                ..PlayerMetrics::default()
            },
            CashbackQueueMetrics {
                pending_count: 2,
                pending_luna: 250_000,
                paid_count: 10,
                paid_luna: 1_500_000,
                ..CashbackQueueMetrics::default()
            },
            vec![CountryMetric {
                code: "TR".into(),
                users: 60,
                active_today: 10,
                active_this_week: 30,
                with_orders: 20,
            }],
            Utc::now(),
        );
        assert_eq!(kpis.placed_country_users, 60);
        assert_eq!(kpis.unknown_country_users, 40);
        assert!((kpis.cashback_sent_nim - 15.0).abs() < 1e-9);
        assert!((kpis.cashback_in_flight_nim - 2.5).abs() < 1e-9);
    }
}
