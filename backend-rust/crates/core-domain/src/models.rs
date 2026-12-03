//! Core domain models for `nimiqshop`.
//!
//! Mirrors the Go backend domain entities with strong Rust types, exact fixed-point
//! [`Micros`] and [`Lunas`] amounts, and serde JSON compatibility.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::money::{Lunas, Micros};
use crate::validation::normalize_nimiq_address;

pub const SIMULATED_SUPPLIER_PREFIX: &str = "TESTSIM-";
pub const MAX_LINKED_STAKE_ADDRESSES: usize = 5;
pub const CASHBACK_DEST_WALLET: &str = "cashback";
pub const CASHBACK_DEST_BURN: &str = "burn";
pub const BURN_NIM_ADDRESS: &str = "NQ07 0000 0000 0000 0000 0000 0000 0000 0000";

/// Core customer identity keyed by Nimiq wallet address.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct User {
    pub id: String,
    pub nimiq_address: String,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stake_addresses: Vec<PoolStakeLink>,
}

impl User {
    /// Returns the sign-in address followed by all linked staking addresses (deduplicated).
    pub fn earning_stake_addresses(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.stake_addresses.len() + 1);
        let own_norm = normalize_nimiq_address(&self.nimiq_address);
        if !own_norm.is_empty() {
            out.push(self.nimiq_address.clone());
        }
        let mut seen = vec![own_norm];
        for link in &self.stake_addresses {
            let norm = normalize_nimiq_address(&link.stake_address);
            if !norm.is_empty() && !seen.contains(&norm) {
                seen.push(norm);
                out.push(link.stake_address.clone());
            }
        }
        out
    }

    /// Primary earning wallet: first linked stake wallet if present, else sign-in address.
    pub fn effective_stake_address(&self) -> &str {
        self.stake_addresses
            .first()
            .map(|l| l.stake_address.as_str())
            .unwrap_or(&self.nimiq_address)
    }
}

/// Extra staking wallet linked to a user account to boost cashback.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PoolStakeLink {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    pub stake_address: String,
    pub linked_at: DateTime<Utc>,
}

/// Invite link for pool-staking referrals or onboarding.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PoolStakeInvite {
    pub code: String,
    pub inviter_user_id: String,
    pub stake_address: String,
    pub max_uses: u32,
    pub uses: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// Auth session record (customer or admin). Only stores the token hash, never the raw token.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Session {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_id: Option<String>,
    /// `"user"` or `"admin"`.
    pub kind: String,
    #[serde(skip_serializing)]
    pub token_hash: String,
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub user_agent: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<DateTime<Utc>>,
}

/// Single-use cryptographic challenge (login or stake-address linking).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Challenge {
    pub nonce: String,
    /// e.g. `"login"` or `"stake_link"`.
    pub purpose: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nimiq_address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consumed_at: Option<DateTime<Utc>>,
}

/// One cart line inside a [`Quote`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuoteLine {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_value: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_currency: Option<String>,
    pub product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denomination: Option<String>,
    pub quantity: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub face_label: Option<String>,
}

/// Chain-verified Lightning funding / HTLC proof.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LightningChainProof {
    pub funding_tx: String,
    pub contract: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settlement_tx: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preimage: Option<String>,
}

/// Cryptorefills-backed purchase quote across its full lifecycle.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Quote {
    pub id: String,
    pub user_id: String,
    pub product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denomination: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_currency: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_value: Option<f64>,
    pub quantity: u32,
    pub product_usd: Micros,
    pub status: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purchase_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplier_request: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplier_order_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplier_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplier_cancel_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplier_commission_rate: Option<f64>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub customer_email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub beneficiary_account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gift_channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gift_message: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coin_amount: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallet_address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_coin_amount: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lightning_payment_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lightning_swap_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lightning_chain_proof: Option<LightningChainProof>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cashback_code: Option<String>,
    #[serde(default)]
    pub cashback_code_bps: u32,
    #[serde(default)]
    pub cashback_code_max_usd: Micros,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cashback_destination: Option<String>,

    #[serde(default)]
    pub is_batch: bool,
    #[serde(default)]
    pub batch_items: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<QuoteLine>,

    #[serde(default)]
    pub test_mode: bool,
    #[serde(default)]
    pub anonymous: bool,
    #[serde(default)]
    pub payment_observed: bool,
    #[serde(default)]
    pub payment_blocked: bool,
    #[serde(default)]
    pub order_attempts: u32,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nim_usd_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_nim: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fulfillment: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refund: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refund_reason: Option<String>,

    #[serde(default)]
    pub rating: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rated_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating_tx: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating_comment: Option<String>,
    #[serde(default)]
    pub rating_comment_hidden: bool,
    #[serde(default)]
    pub rating_edits: u32,

    pub expires_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paid_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Quote {
    pub fn simulated_supplier(&self) -> bool {
        self.supplier_order_id
            .as_deref()
            .is_some_and(|id| id.starts_with(SIMULATED_SUPPLIER_PREFIX))
    }

    pub fn real_supplier_order(&self) -> bool {
        self.supplier_order_id
            .as_deref()
            .is_some_and(|id| !id.is_empty() && !id.starts_with(SIMULATED_SUPPLIER_PREFIX))
    }

    pub fn never_payable(&self) -> bool {
        self.simulated_supplier() || (self.test_mode && !self.real_supplier_order())
    }

    /// Exact predicate matching Go `countsAgainstDailyBudget`.
    pub fn counts_against_daily_budget(&self, since: DateTime<Utc>) -> bool {
        if self.test_mode || self.created_at < since {
            return false;
        }
        !matches!(
            self.status.as_str(),
            "refunded"
                | "failed"
                | "expired"
                | "manual_review"
                | "order_creating"
                | "awaiting_payment"
                | "payment_started"
        )
    }
}

/// Legacy/direct order record.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Order {
    pub id: String,
    pub user_id: String,
    #[serde(default)]
    pub anonymous: bool,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplier_order_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplier_invoice_id: Option<String>,
    pub category_id: String,
    pub product_id: String,
    pub quantity: u32,
    pub price_usd: Micros,
    pub status: String,
    pub idempotency_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fulfillment: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nim_usd_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refund: Option<Value>,
    #[serde(default)]
    pub rating: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rated_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating_tx: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating_comment: Option<String>,
    #[serde(default)]
    pub rating_comment_hidden: bool,
    #[serde(default)]
    pub rating_edits: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paid_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<DateTime<Utc>>,
}

impl Order {
    pub fn is_delivered(&self) -> bool {
        matches!(self.status.as_str(), "delivered" | "fulfilled" | "completed")
    }
}

/// On-chain verified purchase rating record.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Rating {
    pub id: String,
    /// `"order"` or `"quote"`.
    pub kind: String,
    pub target_id: String,
    pub user_id: String,
    pub stars: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    pub tx_hash: String,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub test_mode: bool,
    #[serde(default)]
    pub anonymous: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Running star-rating summary across delivered purchases.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RatingAggregate {
    pub count: u64,
    pub sum: u64,
    /// 1-indexed star counts (`dist[1..=5]`, `dist[0]` unused).
    pub dist: [u64; 6],
}

impl RatingAggregate {
    pub fn average(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            (self.sum as f64) / (self.count as f64)
        }
    }
}

/// Pending on-chain rating intent reservation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RatingIntent {
    pub intent_key: String,
    pub kind: String,
    pub target_id: String,
    pub user_id: String,
    pub buyer: String,
    pub recipient: String,
    pub created_at: DateTime<Utc>,
}

/// Public or account-scoped activity feed item.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ActivityItem {
    pub id: String,
    pub user_id: String,
    /// e.g. `"quote"`, `"order"`, `"cashback"`, `"rating"`.
    pub kind: String,
    pub ref_id: String,
    pub product_id: String,
    pub amount_usd: Micros,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_nim: Option<f64>,
    pub status: String,
    #[serde(default)]
    pub anonymous: bool,
    #[serde(default)]
    pub test_mode: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

/// Retired signed payout bytes and finalized expiry proof for cashback auditability.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExpiredPayoutAttempt {
    pub signed_tx_hex: String,
    pub proof_block_number: u32,
    pub retired_at: DateTime<Utc>,
}

/// One-shot NIM cashback payout record tied uniquely to a fulfilled quote.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CashbackRecord {
    pub id: String,
    pub quote_id: String,
    pub user_id: String,
    pub recipient: String,
    pub product_id: String,
    pub bps: u32,
    pub product_nim: f64,
    pub amount_luna: Lunas,
    pub memo: String,
    /// `queued | sending | broadcast | paid | skipped`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_hash: Option<String>,
    #[serde(default)]
    pub boosted: bool,
    #[serde(default)]
    pub stake_luna: Lunas,
    #[serde(default)]
    pub tier_min_stake_luna: Lunas,
    #[serde(default)]
    pub boost_luna: Lunas,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cashback_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cashback_code: Option<String>,
    #[serde(default)]
    pub test_mode: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cashback_destination: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_tx_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expired_attempts: Vec<ExpiredPayoutAttempt>,
    #[serde(default)]
    pub validity_start: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default)]
    pub stake_reconciled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sending_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paid_at: Option<DateTime<Utc>>,
}

/// Promo/redeem cashback code configuration and atomic usage accounting.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CashbackCode {
    pub code: String,
    pub cashback_bps: u32,
    /// 0 = no per-order USD cap.
    #[serde(default)]
    pub max_order_usd: Micros,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub only_categories: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub only_kinds: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub only_countries: Vec<String>,
    /// 0 = unlimited total uses.
    #[serde(default)]
    pub max_uses_total: u32,
    /// 0 = unlimited uses per user.
    #[serde(default)]
    pub max_uses_per_user: u32,
    /// 0 = unlimited total USD cashback payout.
    #[serde(default)]
    pub max_total_cashback_usd: Micros,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub committed: u32,
    #[serde(default)]
    pub reserved: u32,
    #[serde(default)]
    pub paid_usd: Micros,
    #[serde(default)]
    pub reserved_usd: Micros,
    pub updated_at: DateTime<Utc>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuizText {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuizQuestionText {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuizQuestion {
    pub id: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default)]
    pub correct_index: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default)]
    pub min: i32,
    #[serde(default)]
    pub max: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correct_value: Option<i32>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub translations: HashMap<String, QuizQuestionText>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuizPrize {
    pub title: String,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub image_url: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub translations: HashMap<String, QuizText>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuizPayoutConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub pool_nim: i64,
    #[serde(default)]
    pub per_winner_nim: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuizAward {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Admin-authored quiz competition.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Quiz {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub prize: QuizPrize,
    #[serde(default)]
    pub payout: QuizPayoutConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tie_break: Option<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub translations: HashMap<String, QuizText>,
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    pub status: String,
    #[serde(default)]
    pub questions: Vec<QuizQuestion>,
    #[serde(default)]
    pub participants: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winner_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winner_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub winner_user_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub awards: HashMap<String, QuizAward>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One user's single transactional attempt in a [`Quiz`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuizEntry {
    pub competition_id: String,
    pub user_id: String,
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub answers: Vec<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub score: i32,
    /// Millionths of a point to avoid floating-point tie decisions.
    #[serde(default)]
    pub points_micros: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prize_email: Option<String>,
}

/// Customer support inquiry tied optionally to an order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupportTicket {
    pub id: String,
    pub user_id: String,
    pub user_address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_id: Option<String>,
    pub subject: String,
    /// `open | waiting_user | waiting_admin | resolved | closed`.
    pub status: String,
    pub last_message_snippet: String,
    /// `user | admin`.
    pub last_message_by: String,
    pub message_count: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Single message inside a [`SupportTicket`] thread.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupportMessage {
    pub id: String,
    pub ticket_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// `user | admin | admin_note`.
    pub sender: String,
    pub sender_id: String,
    pub message: String,
    pub created_at: DateTime<Utc>,
}

/// Per-user wallet & email notification preferences.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NotificationPrefs {
    pub user_id: String,
    #[serde(default = "default_true")]
    pub wallet_notify_enabled: bool,
    #[serde(default = "default_true")]
    pub email_notify_enabled: bool,
    pub updated_at: DateTime<Utc>,
}

/// Operations-console administrator identity.
/// `password_hash` and `totp_secret` are never serialized into HTTP JSON responses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdminUser {
    pub id: String,
    pub username: String,
    #[serde(skip_serializing, default)]
    pub password_hash: String,
    #[serde(skip_serializing, default)]
    pub totp_secret: String,
    #[serde(default)]
    pub disabled: bool,
    pub created_at: DateTime<Utc>,
}

/// Append-only administrative audit log entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuditEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_id: Option<String>,
    pub action: String,
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub user_agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Operator-managed environment variable override persisted in storage.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EnvSetting {
    pub key: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<String>,
}

/// Operator-managed catalog visibility rules.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CatalogRules {
    #[serde(default)]
    pub max_face_value_usd: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_families: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub banned_categories: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub banned_kinds: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_countries: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visible_countries: Vec<String>,
    #[serde(default)]
    pub out_of_stock_policy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<String>,
}

impl CatalogRules {
    pub fn normalize(&mut self) {
        self.hidden_families = clean_set(
            self.hidden_families
                .iter()
                .map(|s| s.trim().to_ascii_lowercase()),
        );
        self.banned_categories = clean_set(
            self.banned_categories
                .iter()
                .map(|s| s.trim().to_ascii_lowercase()),
        );
        self.banned_kinds = clean_set(
            self.banned_kinds
                .iter()
                .map(|s| s.trim().to_ascii_lowercase()),
        );
        self.hidden_countries = clean_set(
            self.hidden_countries
                .iter()
                .map(|s| s.trim().to_ascii_uppercase()),
        );
        self.visible_countries = clean_set(
            self.visible_countries
                .iter()
                .map(|s| s.trim().to_ascii_uppercase()),
        );
        if !self.max_face_value_usd.is_finite() || self.max_face_value_usd < 0.0 {
            self.max_face_value_usd = 0.0;
        }
        let policy = self.out_of_stock_policy.trim().to_ascii_lowercase();
        self.out_of_stock_policy = if policy == "hide" {
            "hide".to_string()
        } else {
            "show".to_string()
        };
    }

    pub fn country_visible(&self, country: &str) -> bool {
        let c = country.trim().to_ascii_uppercase();
        if c.is_empty() {
            return true;
        }
        if self
            .hidden_countries
            .iter()
            .any(|h| h.eq_ignore_ascii_case(&c))
        {
            return false;
        }
        if !self.visible_countries.is_empty()
            && !self
                .visible_countries
                .iter()
                .any(|v| v.eq_ignore_ascii_case(&c))
        {
            return false;
        }
        true
    }

    pub fn is_family_hidden(&self, family: &str) -> bool {
        let lf = family.trim().to_ascii_lowercase();
        if lf.contains("emoney") || lf.contains("e-money") || lf.contains("e money") {
            return true;
        }
        self.hidden_families
            .iter()
            .any(|h| h.eq_ignore_ascii_case(&lf))
    }

    pub fn is_category_banned(&self, category: &str) -> bool {
        let compact: String = category
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if compact == "emoney" {
            return true;
        }
        let lc = category.trim().to_ascii_lowercase();
        self.banned_categories
            .iter()
            .any(|b| b.eq_ignore_ascii_case(&lc))
    }

    pub fn is_kind_banned(&self, kind: &str) -> bool {
        let lk = kind.trim().to_ascii_lowercase();
        self.banned_kinds
            .iter()
            .any(|b| b.eq_ignore_ascii_case(&lk))
    }

    pub fn denomination_visible(&self, face_usd: f64) -> bool {
        if self.max_face_value_usd <= 0.0 || face_usd <= 0.0 {
            return true;
        }
        face_usd <= self.max_face_value_usd
    }
}

fn clean_set(iter: impl Iterator<Item = String>) -> Vec<String> {
    let mut out = Vec::new();
    for raw in iter {
        let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
        let trimmed = cleaned.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing: &String| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Wallet allowed to run test-mode checkouts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TestAccount {
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub added_at: DateTime<Utc>,
}

/// Rolling usage summary for purchase limit enforcement.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DailyUsage {
    pub order_count: u32,
    pub spend_usd: Micros,
    pub quote_attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_at: Option<DateTime<Utc>>,
}

/// Full budget status returned to callers and error responses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DailyBudget {
    pub usage: DailyUsage,
    pub max_orders: u32,
    pub max_spend_usd: Micros,
    pub order_limit_hit: bool,
    pub remaining_usd: Micros,
    /// `None` when the count ceiling is disabled (`max_orders == 0`).
    pub remaining_orders: Option<u32>,
    pub resets_at: DateTime<Utc>,
}
