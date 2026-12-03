//! Quote validation, normalization, batch line merging, and deterministic
//! request/purchase fingerprinting (mirrors `quote_handlers.go`,
//! `quote_batch.go`, `quote_batch_guard.go`, `checkout_guard.go`,
//! `lightning_proof.go`, and `test_handlers.go`).

use std::collections::HashMap;

use serde::Serialize;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::models::{
    BatchQuoteItem, BatchQuoteRequest, CASHBACK_DEST_BURN, CASHBACK_DEST_WALLET,
    CreateQuoteRequest, DEFAULT_BATCH_MAX_ITEMS, DEFAULT_BATCH_MAX_UNITS_TOTAL, GIFT_MESSAGE_MAX,
    LightningProofRequest, MAX_FACE_VALUE, PAYMENT_COIN_NIM, PAYMENT_METHOD_NIM,
    PAYMENT_NETWORK_NIM, TestBuyRequest,
};

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum QuoteValidationError {
    #[error("product_id and country are required")]
    MissingProductOrCountry,

    #[error("country must be a 2-letter code")]
    InvalidCountry,

    #[error("invalid quantity (must be 1..={max})")]
    InvalidQuantity { max: usize },

    #[error("payment_method must be nimiq_pay")]
    UnsupportedPaymentMethod,

    #[error("denomination is required (e.g. \"100 USD\" or \"range\")")]
    MissingDenomination,

    #[error("product_value must be positive and below {max} for range products")]
    InvalidRangeValue { max: u64 },

    #[error("a valid email is required (your receipt and the order confirmation are sent to it)")]
    InvalidEmail,

    #[error("phone_number must be a valid E.164 number (e.g. +905551234567)")]
    InvalidPhoneNumber,

    #[error("gift notes are sent by email only — set gift_channel to \"email\" (the shop does not send SMS)")]
    UnsupportedGiftChannel,

    #[error("the gift message is too long — {max} characters is the limit")]
    GiftMessageTooLong { max: usize },

    #[error("items is required")]
    EmptyBatch,

    #[error("a batch checkout is limited to {max} distinct items")]
    BatchTooManyItems { max: usize },

    #[error("a batch checkout is limited to {max} units in total")]
    BatchTooManyUnits { max: usize },

    #[error("{product_id}: quantity above the per-item limit ({max})")]
    BatchItemQuantityExceeded { product_id: String, max: usize },

    #[error("Idempotency-Key is required (16–128 printable characters); reuse it for retries")]
    InvalidIdempotencyKey,

    #[error("only test products (family starts with 'test-') can be used here")]
    NotATestProduct,

    #[error("invalid funding hash or swap_id")]
    InvalidLightningProof,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GiftNote {
    pub channel: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedSingleQuote {
    pub request: CreateQuoteRequest,
    pub request_fingerprint: String,
    pub purchase_fingerprint: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedBatchQuote {
    pub request: BatchQuoteRequest,
    pub total_units: usize,
    pub request_fingerprint: String,
    pub purchase_fingerprint: String,
}

/// Validates and normalizes single, batch, test-buy, and lightning-proof requests.
#[derive(Debug, Clone)]
pub struct QuoteValidator {
    pub max_order_quantity: usize,
    pub batch_max_items: usize,
    pub batch_max_units_total: usize,
}

impl Default for QuoteValidator {
    fn default() -> Self {
        Self {
            max_order_quantity: 10,
            batch_max_items: DEFAULT_BATCH_MAX_ITEMS,
            batch_max_units_total: DEFAULT_BATCH_MAX_UNITS_TOTAL,
        }
    }
}

impl QuoteValidator {
    pub fn new(
        max_order_quantity: usize,
        batch_max_items: usize,
        batch_max_units_total: usize,
    ) -> Self {
        Self {
            max_order_quantity: max_order_quantity.max(1),
            batch_max_items: batch_max_items.max(1),
            batch_max_units_total: batch_max_units_total.max(1),
        }
    }

    /// Validates and canonicalizes a `POST /api/quotes` payload and computes
    /// its deterministic request and purchase fingerprints.
    pub fn validate_single(
        &self,
        mut req: CreateQuoteRequest,
    ) -> Result<NormalizedSingleQuote, QuoteValidationError> {
        req.product_id = req.product_id.trim().to_string();
        req.country = req.country.trim().to_ascii_uppercase();
        req.email = req.email.trim().to_string();
        req.brand = req.brand.trim().to_string();
        req.brand_id = req.brand_id.trim().to_string();
        req.phone_number = req.phone_number.trim().to_string();
        req.cashback_code = req.cashback_code.trim().to_ascii_uppercase();

        if req.product_id.is_empty() || req.country.is_empty() {
            return Err(QuoteValidationError::MissingProductOrCountry);
        }
        if !is_valid_country_code(&req.country) {
            return Err(QuoteValidationError::InvalidCountry);
        }
        if req.quantity < 1 || req.quantity > self.max_order_quantity {
            return Err(QuoteValidationError::InvalidQuantity {
                max: self.max_order_quantity,
            });
        }

        // Only BTC Lightning via Nimiq Pay is accepted.
        let method = req.payment_method.trim().to_ascii_lowercase();
        if !method.is_empty() && method != PAYMENT_METHOD_NIM {
            return Err(QuoteValidationError::UnsupportedPaymentMethod);
        }
        req.payment_method = PAYMENT_METHOD_NIM.to_string();
        req.coin = PAYMENT_COIN_NIM.to_string();
        req.network = PAYMENT_NETWORK_NIM.to_string();

        // Cashback destination: anything other than "burn" defaults to "cashback".
        let dest = req.cashback_destination.trim().to_ascii_lowercase();
        req.cashback_destination = if dest == CASHBACK_DEST_BURN {
            CASHBACK_DEST_BURN.to_string()
        } else {
            CASHBACK_DEST_WALLET.to_string()
        };

        // Gift note canonicalization before fingerprinting.
        let gift = normalize_gift_note_shape(&req.gift_channel, &req.gift_message)?;
        req.gift_channel = gift.channel;
        req.gift_message = gift.message;
        if req.anonymous {
            req.gifter_identicon.clear();
        }

        // Normalize denomination / product_value.
        normalize_quote_selection(&mut req.denomination, &mut req.product_value);
        if req.denomination.is_empty() {
            return Err(QuoteValidationError::MissingDenomination);
        }
        if req.denomination.eq_ignore_ascii_case("range")
            && (!req.product_value.is_finite()
                || req.product_value <= 0.0
                || req.product_value >= MAX_FACE_VALUE)
        {
            return Err(QuoteValidationError::InvalidRangeValue {
                max: MAX_FACE_VALUE as u64,
            });
        }

        if !is_valid_email(&req.email) {
            return Err(QuoteValidationError::InvalidEmail);
        }
        if !req.phone_number.is_empty() && !is_valid_e164(&req.phone_number) {
            return Err(QuoteValidationError::InvalidPhoneNumber);
        }

        let (request_fingerprint, purchase_fingerprint) = single_fingerprints(&req);
        Ok(NormalizedSingleQuote {
            request: req,
            request_fingerprint,
            purchase_fingerprint,
        })
    }

    /// Validates, normalizes, and merges duplicate lines for `POST /api/quotes/batch`.
    pub fn validate_batch(
        &self,
        mut req: BatchQuoteRequest,
    ) -> Result<NormalizedBatchQuote, QuoteValidationError> {
        if req.items.is_empty() {
            return Err(QuoteValidationError::EmptyBatch);
        }
        if req.items.len() > self.batch_max_items {
            return Err(QuoteValidationError::BatchTooManyItems {
                max: self.batch_max_items,
            });
        }

        req.email = req.email.trim().to_string();
        req.cashback_code = req.cashback_code.trim().to_ascii_uppercase();

        let method = req.payment_method.trim().to_ascii_lowercase();
        if !method.is_empty() && method != PAYMENT_METHOD_NIM {
            return Err(QuoteValidationError::UnsupportedPaymentMethod);
        }
        req.payment_method = PAYMENT_METHOD_NIM.to_string();

        let dest = req.cashback_destination.trim().to_ascii_lowercase();
        req.cashback_destination = if dest == CASHBACK_DEST_BURN {
            CASHBACK_DEST_BURN.to_string()
        } else {
            CASHBACK_DEST_WALLET.to_string()
        };

        if !is_valid_email(&req.email) {
            return Err(QuoteValidationError::InvalidEmail);
        }

        let mut total_units = 0usize;
        for item in &mut req.items {
            item.product_id = item.product_id.trim().to_string();
            item.country = item.country.trim().to_ascii_uppercase();
            item.brand = item.brand.trim().to_string();
            item.brand_id = item.brand_id.trim().to_string();
            item.phone_number = item.phone_number.trim().to_string();

            if item.product_id.is_empty() || !is_valid_country_code(&item.country) {
                return Err(QuoteValidationError::MissingProductOrCountry);
            }
            if !item.phone_number.is_empty() && !is_valid_e164(&item.phone_number) {
                return Err(QuoteValidationError::InvalidPhoneNumber);
            }
            if item.quantity == 0 {
                item.quantity = 1;
            }
            if item.quantity > self.max_order_quantity {
                return Err(QuoteValidationError::BatchItemQuantityExceeded {
                    product_id: item.product_id.clone(),
                    max: self.max_order_quantity,
                });
            }

            normalize_quote_selection(&mut item.denomination, &mut item.product_value);
            if item.denomination.is_empty() {
                return Err(QuoteValidationError::MissingDenomination);
            }
            if item.denomination == "range"
                && (!item.product_value.is_finite()
                    || item.product_value <= 0.0
                    || item.product_value >= MAX_FACE_VALUE)
            {
                return Err(QuoteValidationError::InvalidRangeValue {
                    max: MAX_FACE_VALUE as u64,
                });
            }

            // Hoist cart-level gift note from the first row that carries it.
            if !item.gift_channel.is_empty()
                || !item.gift_message.is_empty()
                || !item.gifter_identicon.is_empty()
            {
                let note = normalize_gift_note_shape(&item.gift_channel, &item.gift_message)?;
                if req.gift_channel.is_empty() && !note.channel.is_empty() {
                    req.gift_channel = note.channel;
                    req.gift_message = note.message;
                }
                if req.gifter_identicon.is_empty() && !item.gifter_identicon.is_empty() {
                    req.gifter_identicon = item.gifter_identicon.clone();
                }
                item.gift_channel.clear();
                item.gift_message.clear();
                item.gifter_identicon.clear();
            }

            total_units = total_units.saturating_add(item.quantity);
        }

        if !req.gift_channel.is_empty() || !req.gift_message.is_empty() {
            let note = normalize_gift_note_shape(&req.gift_channel, &req.gift_message)?;
            req.gift_channel = note.channel;
            req.gift_message = note.message;
        }
        if req.anonymous {
            req.gifter_identicon.clear();
        }

        req.items = merge_batch_items(req.items);
        for item in &req.items {
            if item.quantity > self.max_order_quantity {
                return Err(QuoteValidationError::BatchItemQuantityExceeded {
                    product_id: item.product_id.clone(),
                    max: self.max_order_quantity,
                });
            }
        }
        if total_units > self.batch_max_units_total {
            return Err(QuoteValidationError::BatchTooManyUnits {
                max: self.batch_max_units_total,
            });
        }

        let (request_fingerprint, purchase_fingerprint) = batch_fingerprints(&req);
        Ok(NormalizedBatchQuote {
            request: req,
            total_units,
            request_fingerprint,
            purchase_fingerprint,
        })
    }

    /// Validates a `POST /api/test/buy` request and converts it into a normalized
    /// single quote request.
    pub fn validate_test_buy(
        &self,
        mut req: TestBuyRequest,
    ) -> Result<NormalizedSingleQuote, QuoteValidationError> {
        req.product_id = req.product_id.trim().to_string();
        req.country = req.country.trim().to_ascii_uppercase();
        if req.product_id.is_empty() || req.country.is_empty() {
            return Err(QuoteValidationError::MissingProductOrCountry);
        }
        if !req.product_id.starts_with("test-") {
            return Err(QuoteValidationError::NotATestProduct);
        }
        if req.quantity == 0 {
            req.quantity = 1;
        }
        let denomination = if req.denomination.trim().is_empty() && req.product_value > 0.0 {
            "range".to_string()
        } else {
            req.denomination
        };
        let single = CreateQuoteRequest {
            product_id: req.product_id,
            country: req.country,
            denomination,
            product_value: req.product_value,
            quantity: req.quantity,
            email: req.email,
            phone_number: req.phone_number,
            coin: PAYMENT_COIN_NIM.to_string(),
            network: PAYMENT_NETWORK_NIM.to_string(),
            payment_method: PAYMENT_METHOD_NIM.to_string(),
            ..Default::default()
        };
        self.validate_single(single)
    }

    /// Validates `POST /api/quotes/{id}/lightning-proof`.
    pub fn validate_lightning_proof(
        &self,
        req: &LightningProofRequest,
    ) -> Result<(String, String), QuoteValidationError> {
        let funding = req.hash.trim().to_ascii_lowercase();
        let swap_id = req.swap_id.trim().to_string();
        if funding.is_empty() && swap_id.is_empty() {
            return Err(QuoteValidationError::InvalidLightningProof);
        }
        if !funding.is_empty() {
            let hex_part = funding.strip_prefix("0x").unwrap_or(&funding);
            if hex_part.len() != 64 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(QuoteValidationError::InvalidLightningProof);
            }
        }
        if swap_id.len() > 256 || swap_id.chars().any(|c| c.is_control()) {
            return Err(QuoteValidationError::InvalidLightningProof);
        }
        Ok((funding, swap_id))
    }
}

/// Validates an `Idempotency-Key` header value (16–128 printable ASCII chars `33..=126`).
pub fn validate_idempotency_key(key: &str) -> Result<&str, QuoteValidationError> {
    let trimmed = key.trim();
    if trimmed.len() < 16
        || trimmed.len() > 128
        || trimmed.bytes().any(|b| !(33..=126).contains(&b))
    {
        return Err(QuoteValidationError::InvalidIdempotencyKey);
    }
    Ok(trimmed)
}

/// Keeps fixed denominations opaque (`value = 0.0`); canonicalizes `"range"`.
pub fn normalize_quote_selection(denomination: &mut String, value: &mut f64) {
    let trimmed = denomination.trim().to_string();
    if trimmed.eq_ignore_ascii_case("range") {
        *denomination = "range".to_string();
    } else {
        *denomination = trimmed;
        *value = 0.0;
    }
}

/// Canonicalizes gift note fields (`quote_handlers.go`).
pub fn normalize_gift_note_shape(
    channel: &str,
    message: &str,
) -> Result<GiftNote, QuoteValidationError> {
    let ch = channel.trim().to_ascii_lowercase();
    if ch.is_empty() {
        return Ok(GiftNote::default());
    }
    if ch != "email" {
        return Err(QuoteValidationError::UnsupportedGiftChannel);
    }
    let msg = message.trim().to_string();
    if msg.chars().count() > GIFT_MESSAGE_MAX {
        return Err(QuoteValidationError::GiftMessageTooLong {
            max: GIFT_MESSAGE_MAX,
        });
    }
    Ok(GiftNote {
        channel: ch,
        message: msg,
    })
}

/// Identifies an economically identical batch cart line (`quote_batch_guard.go`).
pub fn batch_line_key(it: &BatchQuoteItem) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        it.product_id.trim().to_ascii_lowercase(),
        it.country.trim().to_ascii_uppercase(),
        it.denomination.trim().to_ascii_lowercase(),
        it.product_value,
        it.phone_number.trim()
    )
}

/// Collapses identical lines in a batch checkout, summing their quantities.
pub fn merge_batch_items(items: Vec<BatchQuoteItem>) -> Vec<BatchQuoteItem> {
    let mut out: Vec<BatchQuoteItem> = Vec::with_capacity(items.len());
    let mut idx: HashMap<String, usize> = HashMap::with_capacity(items.len());
    for it in items {
        let key = batch_line_key(&it);
        if let Some(&pos) = idx.get(&key) {
            out[pos].quantity = out[pos].quantity.saturating_add(it.quantity);
        } else {
            idx.insert(key, out.len());
            out.push(it);
        }
    }
    out
}

/// Renders per-currency face totals as display strings (`"106.95 USD"`, `"250 TRY"`),
/// sorted largest value first, then alphabetically by currency code.
pub fn batch_face_totals(face_by_currency: &HashMap<String, f64>) -> Vec<String> {
    let mut pairs: Vec<(&str, f64)> = face_by_currency
        .iter()
        .filter(|(_, &v)| v > 0.0 && v.is_finite())
        .map(|(c, &v)| (c.as_str(), v))
        .collect();
    pairs.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(b.0))
    });
    pairs
        .into_iter()
        .map(|(ccy, val)| {
            let formatted = format!("{val:.2}");
            let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
            format!("{trimmed} {ccy}")
        })
        .collect()
}

fn sha256_json<T: Serialize>(value: &T) -> String {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    hex::encode(digest)
}

/// Computes `(request_fingerprint, purchase_fingerprint)` for a single quote (`checkout_guard.go`).
pub fn single_fingerprints(req: &CreateQuoteRequest) -> (String, String) {
    let mut r = req.clone();
    r.ack_active_checkout = false;
    let request_fp = sha256_json(&r);
    r.cashback_code.clear();
    r.gift_channel.clear();
    r.gift_message.clear();
    r.gifter_identicon.clear();
    let purchase_fp = sha256_json(&r);
    (request_fp, purchase_fp)
}

/// Computes `(request_fingerprint, purchase_fingerprint)` for a batch quote (`checkout_guard.go`).
pub fn batch_fingerprints(req: &BatchQuoteRequest) -> (String, String) {
    let mut r = req.clone();
    r.ack_active_checkout = false;
    r.items.sort_by_key(sha256_json);
    let request_fp = sha256_json(&r);
    r.cashback_code.clear();
    let purchase_fp = sha256_json(&r);
    (request_fp, purchase_fp)
}

fn is_valid_country_code(code: &str) -> bool {
    code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphabetic())
}

fn is_valid_email(email: &str) -> bool {
    let e = email.trim();
    if e.len() < 5 || e.len() > 254 || e.contains(char::is_whitespace) {
        return false;
    }
    let Some((local, domain)) = e.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
}

fn is_valid_e164(phone: &str) -> bool {
    let Some(digits) = phone.strip_prefix('+') else {
        return false;
    };
    (7..=15).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
}
