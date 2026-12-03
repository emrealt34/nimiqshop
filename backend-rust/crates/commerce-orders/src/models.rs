//! Request/response DTOs matching the `nimiqshop` Go API and fixed-point
//! integer money representation (`Micros` / `MicroCents`).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::ops::{Add, AddAssign, Sub, SubAssign};
use thiserror::Error;

// ---------------------------------------------------------------------------
// Payment rail, cashback, batch, and error-code constants
// ---------------------------------------------------------------------------

pub const PAYMENT_COIN_NIM: &str = "BTC";
pub const PAYMENT_NETWORK_NIM: &str = "Lightning";
pub const PAYMENT_METHOD_NIM: &str = "nimiq_pay";

/// Legacy rail identifiers kept read-only for historical records.
pub const PAYMENT_COIN_USDT: &str = "USDT";
pub const PAYMENT_NETWORK_STABLE: &str = "Polygon (Matic)";
pub const PAYMENT_METHOD_USDT: &str = "usdt_polygon";

pub const CASHBACK_DEST_WALLET: &str = "cashback";
pub const CASHBACK_DEST_BURN: &str = "burn";

pub const SIMULATED_SUPPLIER_PREFIX: &str = "TESTSIM-";
pub const GIFT_MESSAGE_MAX: usize = 2000;
pub const DEFAULT_BATCH_MAX_ITEMS: usize = 10;
pub const DEFAULT_BATCH_MAX_UNITS_TOTAL: usize = 40;
pub const MAX_FACE_VALUE: f64 = 100_000_000.0;

pub const CODE_DAILY_LIMIT: &str = "DAILY_LIMIT_EXCEEDED";
pub const CODE_MONTHLY_LIMIT: &str = "MONTHLY_LIMIT_EXCEEDED";
pub const CODE_QUOTE_ATTEMPT_LIMIT: &str = "QUOTE_ATTEMPT_LIMIT";
pub const CODE_ACTIVE_CHECKOUT: &str = "ACTIVE_CHECKOUT";
pub const CODE_IDEMPOTENCY_MISMATCH: &str = "IDEMPOTENCY_MISMATCH";
pub const CODE_TEST_ORDER: &str = "TEST_ORDER";
pub const CODE_PAYMENT_NOT_PAYABLE: &str = "PAYMENT_NOT_PAYABLE";
pub const CODE_ORDER_OUTCOME_UNKNOWN: &str = "ORDER_OUTCOME_UNKNOWN";
pub const CODE_INVOICE_NOT_PAYABLE: &str = "INVOICE_NOT_PAYABLE";

// ---------------------------------------------------------------------------
// Fixed-point integer money: Micros / MicroCents (1 USD = 1_000_000 units)
// Matches Go `internal/money.Micros` (NUMERIC(18,6)) with zero float drift.
// ---------------------------------------------------------------------------

/// Scale matching Postgres `NUMERIC(18,6)` and Go `money.Scale`.
pub const MONEY_SCALE: usize = 6;
/// 1 USD = 1_000_000 micro-USD (1 cent = 10_000 micro-USD).
pub const MICROS_PER_USD: i64 = 1_000_000;
pub const MICROS_PER_CENT: i64 = 10_000;

/// Alias emphasizing integer micro-cent / micro-USD precision without float drift.
pub type MicroCents = Micros;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum MoneyError {
    #[error("money: empty amount")]
    Empty,
    #[error("money: malformed amount '{0}'")]
    Malformed(String),
    #[error("money: '{0}' has more than 6 decimal places")]
    TooManyDecimals(String),
    #[error("money: '{0}' exceeds representable range")]
    Overflow(String),
}

/// Fixed-point USD amount stored as signed 64-bit integer millionths of a dollar.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Micros(pub i64);

impl Micros {
    pub const ZERO: Self = Self(0);

    pub const fn from_raw(raw: i64) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> i64 {
        self.0
    }

    pub const fn from_usd(dollars: i64) -> Option<Self> {
        match dollars.checked_mul(MICROS_PER_USD) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    pub const fn from_cents(cents: i64) -> Option<Self> {
        match cents.checked_mul(MICROS_PER_CENT) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    /// Converts a `f64` USD amount into exact fixed-point `Micros`,
    /// rounding half away from zero at the 6th decimal place (matches Go `money.FromFloat`).
    pub fn from_f64_usd(f: f64) -> Self {
        if !f.is_finite() {
            return Self::ZERO;
        }
        let scaled = f * (MICROS_PER_USD as f64);
        if scaled < 0.0 {
            Self((scaled - 0.5) as i64)
        } else {
            Self((scaled + 0.5) as i64)
        }
    }

    /// Returns the amount as `f64` USD for display or JSON fields requiring a float.
    pub fn to_f64_usd(self) -> f64 {
        (self.0 as f64) / (MICROS_PER_USD as f64)
    }

    pub const fn is_positive(self) -> bool {
        self.0 > 0
    }

    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    pub const fn checked_add(self, rhs: Self) -> Option<Self> {
        match self.0.checked_add(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    pub const fn saturating_sub(self, rhs: Self) -> Self {
        Self(self.0.saturating_sub(rhs.0))
    }

    /// Parses a decimal USD string (e.g. `"12.50"`, `"-0.000001"`, `"3"`) strictly.
    pub fn parse_usd(input: &str) -> Result<Self, MoneyError> {
        let mut s = input.trim();
        if s.is_empty() {
            return Err(MoneyError::Empty);
        }
        let mut neg = false;
        if let Some(rest) = s.strip_prefix('+') {
            s = rest;
        } else if let Some(rest) = s.strip_prefix('-') {
            neg = true;
            s = rest;
        }
        if s.is_empty() {
            return Err(MoneyError::Malformed(input.to_string()));
        }

        let (int_part_raw, frac_part_raw) = match s.split_once('.') {
            Some((i, f)) => (i, Some(f)),
            None => (s, None),
        };
        let int_part = if int_part_raw.is_empty() {
            "0"
        } else {
            int_part_raw
        };

        let mut frac_part = frac_part_raw.unwrap_or("");
        if frac_part.len() > MONEY_SCALE {
            let extra = &frac_part[MONEY_SCALE..];
            if extra.bytes().any(|b| b != b'0') {
                return Err(MoneyError::TooManyDecimals(input.to_string()));
            }
            frac_part = &frac_part[..MONEY_SCALE];
        }

        if !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(MoneyError::Malformed(input.to_string()));
        }

        let whole: i64 = int_part
            .parse()
            .map_err(|_| MoneyError::Overflow(input.to_string()))?;
        const MAX_WHOLE: i64 = i64::MAX / MICROS_PER_USD - 1;
        if whole > MAX_WHOLE {
            return Err(MoneyError::Overflow(input.to_string()));
        }

        let frac: i64 = if frac_part.is_empty() {
            0
        } else {
            let mut padded = String::with_capacity(MONEY_SCALE);
            padded.push_str(frac_part);
            for _ in frac_part.len()..MONEY_SCALE {
                padded.push('0');
            }
            padded
                .parse()
                .map_err(|_| MoneyError::Malformed(input.to_string()))?
        };

        let total = whole * MICROS_PER_USD + frac;
        Ok(Self(if neg { -total } else { total }))
    }

    /// Formats with 6 decimal places (e.g. `"12.500000"`), matching Go `money.Micros.String()`.
    pub fn to_usd_string(self) -> String {
        let neg = self.0 < 0;
        let abs = self.0.unsigned_abs();
        let whole = abs / (MICROS_PER_USD as u64);
        let frac = abs % (MICROS_PER_USD as u64);
        if neg {
            format!("-{whole}.{frac:06}")
        } else {
            format!("{whole}.{frac:06}")
        }
    }

    /// Short human USD string (`"50"`, `"12.34"`, `"0"`), matching Go `usdShort`.
    pub fn to_short_usd(self) -> String {
        let s = format!("{:.2}", self.to_f64_usd());
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        if trimmed == "-0" || trimmed.is_empty() {
            "0".to_string()
        } else {
            trimmed.to_string()
        }
    }
}

impl fmt::Display for Micros {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_usd_string())
    }
}

impl Add for Micros {
    type Output = Self;
    fn add(self, rhs: Self) -> Self::Output {
        Self(self.0 + rhs.0)
    }
}

impl AddAssign for Micros {
    fn add_assign(&mut self, rhs: Self) {
        self.0 += rhs.0;
    }
}

impl Sub for Micros {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self::Output {
        Self(self.0 - rhs.0)
    }
}

impl SubAssign for Micros {
    fn sub_assign(&mut self, rhs: Self) {
        self.0 -= rhs.0;
    }
}

impl Serialize for Micros {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_i64(self.0)
    }
}

impl<'de> Deserialize<'de> for Micros {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = i64::deserialize(deserializer)?;
        Ok(Self(raw))
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

// ---------------------------------------------------------------------------
// POST /api/quotes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CreateQuoteRequest {
    #[serde(default, skip_serializing_if = "is_false")]
    pub ack_active_checkout: bool,
    pub product_id: String,
    pub country: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub brand: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub brand_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub denomination: String,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub product_value: f64,
    #[serde(default)]
    pub quantity: usize,
    #[serde(default)]
    pub email: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phone_number: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub coin: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub network: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub payment_method: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cashback_destination: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub anonymous: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub gift_channel: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub gift_message: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub gifter_identicon: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cashback_code: String,
}

// ---------------------------------------------------------------------------
// POST /api/quotes/batch
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BatchQuoteItem {
    pub product_id: String,
    pub country: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub brand: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub brand_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub denomination: String,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub product_value: f64,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub quantity: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phone_number: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub gift_channel: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub gift_message: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub gifter_identicon: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BatchQuoteRequest {
    #[serde(default, skip_serializing_if = "is_false")]
    pub ack_active_checkout: bool,
    pub items: Vec<BatchQuoteItem>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub email: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub gift_channel: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub gift_message: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub gifter_identicon: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cashback_code: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub payment_method: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cashback_destination: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub anonymous: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlockedBatchItem {
    pub index: usize,
    pub product_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BatchBlockedResponse {
    pub error: String,
    pub detail: String,
    pub blocked_items: Vec<BlockedBatchItem>,
    pub removable: bool,
    pub remaining: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

// ---------------------------------------------------------------------------
// Quote records & responses (GET /api/quotes, GET /api/quotes/{id},
// POST /api/quotes/{id}/refresh, POST /api/quotes/{id}/payment-launch)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct QuoteLine {
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub product_value: f64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub product_currency: String,
    pub product_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub country: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub denomination: String,
    pub quantity: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub delivery_channel: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub delivery_target: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub face_label: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LightningChainProof {
    pub funding_tx: String,
    pub contract: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub settlement_tx: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub preimage: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuoteRecord {
    pub id: String,
    pub user_id: String,
    pub product_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub product_country: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub denomination: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub product_currency: String,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub product_value: f64,
    pub quantity: usize,
    pub product_usd: Micros,
    pub status: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_batch: bool,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub batch_items: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub face_value_totals: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<QuoteLine>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub idempotency_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub request_fingerprint: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub purchase_fingerprint: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub customer_email: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phone_number: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub beneficiary_account: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lang: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub gift_channel: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub gift_message: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub test_mode: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub coin: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub network: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub coin_amount: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub wallet_address: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub payment_method: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cashback_destination: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub anonymous: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub supplier_order_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub supplier_status: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub payment_observed: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub payment_blocked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment_handoff_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment_expiry: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lightning_swap_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lightning_funding_hint: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lightning_payment_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lightning_chain_proof: Option<LightningChainProof>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fulfillment: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refund: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub refund_reason: String,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub nim_usd_rate: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub estimated_nim: f64,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paid_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<DateTime<Utc>>,
}

impl QuoteRecord {
    pub fn is_simulated_supplier(&self) -> bool {
        self.supplier_order_id.starts_with(SIMULATED_SUPPLIER_PREFIX)
    }

    pub fn is_real_supplier_order(&self) -> bool {
        !self.supplier_order_id.is_empty() && !self.is_simulated_supplier()
    }

    pub fn is_never_payable(&self) -> bool {
        self.is_simulated_supplier() || (self.test_mode && !self.is_real_supplier_order())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuoteCreatedResponse {
    pub test_mode: bool,
    pub test_pay: bool,
    pub quote_id: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment_handoff_at: Option<DateTime<Utc>>,
    pub can_pay: bool,
    pub supplier_status: String,
    pub supplier_order_id: String,
    pub customer_email: String,
    pub phone_number: String,
    pub beneficiary_account: String,
    pub gift_channel: String,
    pub gift_message: String,
    pub coin: String,
    pub coin_amount: String,
    pub network: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment_expires_at: Option<DateTime<Utc>>,
    pub payment_observed: bool,
    pub payment_blocked: bool,
    pub payment_method: String,
    pub powered_by: String,
    pub product_id: String,
    pub country: String,
    pub product_value: f64,
    pub product_currency: String,
    pub denomination: String,
    pub quantity: usize,
    pub expires_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_batch: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_items: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub face_value_totals: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallet_address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lightning_invoice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_nim: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulated_payment: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cashback: Option<CashbackSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CashbackSummary {
    pub status: String,
    pub amount_nim: f64,
    pub amount_luna: i64,
    pub bps: i32,
    pub memo: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tx_hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub skip_reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paid_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cashback_source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cashback_code: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuoteRefundView {
    pub status: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplier_refund: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GetQuoteResponse {
    pub test_mode: bool,
    pub test_pay: bool,
    pub quote: QuoteRecord,
    pub can_pay: bool,
    pub checkout_settled: bool,
    #[serde(default)]
    pub fulfillment: Option<serde_json::Value>,
    #[serde(default)]
    pub refund: Option<QuoteRefundView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cashback: Option<CashbackSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PaymentLaunchErrorResponse {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_id: Option<String>,
    pub detail: String,
}

// ---------------------------------------------------------------------------
// POST /api/quotes/{id}/lightning-proof & GET /api/track/{id}/lightning-proof
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LightningProofRequest {
    #[serde(default)]
    pub hash: String,
    #[serde(default)]
    pub swap_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LightningProofSavedResponse {
    pub saved: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LightningProofResponse {
    pub chain_proof: Option<LightningChainProof>,
}

// ---------------------------------------------------------------------------
// POST /api/quotes/{id}/test-pay
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserTestPayRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UserTestPayResponse {
    pub quote_id: String,
    pub status: String,
    pub supplier_status: String,
    #[serde(default)]
    pub applied_steps: Vec<String>,
    pub simulated_payment: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<QuoteRecord>,
}

// ---------------------------------------------------------------------------
// GET /api/orders, GET /api/orders/{id}, POST /api/orders/{id}/refresh,
// GET /api/orders/{id}/support
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StageInfo {
    pub id: String,
    pub title: String,
    pub description: String,
    /// `completed` | `in_progress` | `pending` | `failed`
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub timestamp: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupportTicketDto {
    pub id: String,
    pub user_id: String,
    pub user_address: String,
    pub order_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub order_kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub product_id: String,
    pub subject: String,
    pub status: String,
    pub last_message_snippet: String,
    pub last_message_by: String,
    pub message_count: usize,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupportMessageDto {
    pub id: String,
    pub ticket_id: String,
    pub order_id: String,
    pub sender: String,
    pub sender_id: String,
    pub message: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OrderRow {
    pub id: String,
    pub kind: String,
    pub category_id: String,
    pub product_id: String,
    pub quantity: usize,
    pub price_usd: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplier_order_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplier_invoice_id: Option<String>,
    pub has_fulfillment: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refund: Option<serde_json::Value>,
    pub has_ticket: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ticket_status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paid_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<DateTime<Utc>>,
    pub stages: Vec<StageInfo>,
    pub current_stage: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub rating: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rated_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rating_tx: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rating_comment: String,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub rating_edits: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GetOrderResponse {
    pub id: String,
    pub user_id: String,
    pub kind: String,
    pub category_id: String,
    pub product_id: String,
    pub quantity: usize,
    pub price_usd: String,
    pub status: String,
    pub supplier_order_id: Option<String>,
    pub supplier_invoice_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub payload: serde_json::Value,
    pub fulfillment: serde_json::Value,
    pub stages: Vec<StageInfo>,
    pub current_stage: usize,
    pub refund: Option<serde_json::Value>,
    pub support_ticket: Option<SupportTicketDto>,
    pub support_messages: Vec<SupportMessageDto>,
    pub rating: i32,
    pub rated_at: Option<DateTime<Utc>>,
    pub rating_tx: String,
    pub rating_comment: String,
    pub rating_edits: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub customer_email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub beneficiary_account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gift_channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gift_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RefreshOrderResponse {
    pub id: String,
    pub status: String,
    pub supplier_order_id: Option<String>,
    pub supplier_invoice_id: Option<String>,
    pub updated_at: DateTime<Utc>,
    pub stages: Vec<StageInfo>,
    pub current_stage: usize,
    pub fulfillment: serde_json::Value,
    pub support_ticket: Option<SupportTicketDto>,
    pub support_messages: Vec<SupportMessageDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OrderSupportResponse {
    pub ticket: Option<SupportTicketDto>,
    pub messages: Vec<SupportMessageDto>,
}

// ---------------------------------------------------------------------------
// GET /api/track/{id}
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrackRatingDto {
    pub stars: i32,
    pub comment: String,
    pub at: Option<DateTime<Utc>>,
    pub tx: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TrackStatusResponse {
    pub id: String,
    #[serde(rename = "type")]
    pub record_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_activity_visible: Option<bool>,
    pub anonymous: bool,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub title: String,
    pub country: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantity: Option<usize>,
    pub usd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nim: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub stages: Vec<StageInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_stage: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub face_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub face_value_totals: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paid_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<QuoteLine>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transactions: Option<Vec<serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lightning_receipt: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<TrackRatingDto>,
}

// ---------------------------------------------------------------------------
// POST /api/test/buy
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TestBuyRequest {
    pub product_id: String,
    pub country: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub denomination: String,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub product_value: f64,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub quantity: usize,
    #[serde(default)]
    pub email: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phone_number: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub coin: String,
}

// ---------------------------------------------------------------------------
// POST /api/webhooks/cryptorefills
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebhookPayload {
    pub order_id: String,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebhookAckResponse {
    pub ok: bool,
}

// ---------------------------------------------------------------------------
// Limit error responses (daily_limit.go, monthly_limit.go, email_limit.go)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DailyLimitErrorResponse {
    pub error: String,
    pub detail: String,
    pub code: String,
    /// `"orders"` or `"spend"`
    pub limit_reason: String,
    pub attempted_usd: String,
    pub used_orders: usize,
    pub max_orders: usize,
    pub remaining_orders: i64,
    pub used_usd: String,
    pub max_usd: f64,
    pub remaining_usd: String,
    pub resets_at: DateTime<Utc>,
    pub server_now: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MonthlyLimitErrorResponse {
    pub error: String,
    pub detail: String,
    pub code: String,
    pub limit_reason: String,
    pub limit_period: String,
    pub attempted_usd: String,
    pub used_usd: String,
    pub max_usd: f64,
    pub remaining_usd: String,
    pub max_orders: usize,
    pub remaining_orders: i64,
    pub resets_at: DateTime<Utc>,
    pub server_now: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EmailBudgetOrder {
    pub quote_id: String,
    pub product_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub country: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub denomination: String,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub product_value: f64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub product_currency: String,
    pub quantity: usize,
    pub status: String,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment_expiry: Option<DateTime<Utc>>,
    pub total_usd: f64,
    pub pending: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EmailBudgetView {
    pub email: String,
    /// `"per_order"` | `"daily"` | `"monthly"`
    pub period: String,
    pub orders: Vec<EmailBudgetOrder>,
    pub pending_count: usize,
    pub counted_total_usd: f64,
}
