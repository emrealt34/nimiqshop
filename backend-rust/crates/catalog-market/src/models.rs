//! Wire-compatible data models and policy rules matching the `nimiqshop` Go backend.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Product kind constants matching `internal/catalog/rules.go`.
pub const KIND_GIFTCARD: &str = "giftcard";
pub const KIND_MOBILE_RECHARGE: &str = "mobile_recharge";
pub const KIND_ESIM: &str = "esim";
pub const CATEGORY_ESIM: &str = "e-sim";

/// Reason string emitted in `RangeCap` when clamped by the supplier's Lightning limit.
pub const RANGE_CAP_SUPPLIER_ORDER_LIMIT: &str = "supplier_order_limit";

/// Hard-hidden family substrings (e-money exclusion across all countries).
const HARD_HIDDEN_FAMILIES: [&str; 3] = ["emoney", "e-money", "e money"];

/// Errors returned by `CatalogEngine` operations.
#[derive(Debug, Error)]
pub enum CatalogError {
    #[error("country must be a 2-letter code")]
    InvalidCountry,
    #[error("kind must be giftcard, mobile_recharge or esim")]
    InvalidKind,
    #[error("family is required")]
    MissingFamily,
    #[error("q is required (1-100 chars)")]
    InvalidSearchQuery,
    #[error("product not found")]
    ProductNotFound,
    #[error("brand catalog is temporarily unavailable; please retry")]
    CatalogUnavailable,
    #[error("invalid phone number: {0}")]
    InvalidPhone(#[from] PhoneError),
    #[error("I/O error loading catalog: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON parse error loading catalog: {0}")]
    Json(#[from] serde_json::Error),
}

/// Errors returned by `MarketEngine` operations.
#[derive(Debug, Error)]
pub enum MarketError {
    #[error("price feed is warming up — retry in a few seconds")]
    WarmingUp,
    #[error("brand_name, country_code and a finite positive face_value are required")]
    InvalidPriceParameters,
    #[error("invalid rate value: {0}")]
    InvalidRate(&'static str),
    #[error("fx feed rejected: {0}")]
    FxRejected(String),
    #[error("JSON parse error in FX feed: {0}")]
    Json(#[from] serde_json::Error),
}

/// Errors returned by `PhoneValidator`.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PhoneError {
    #[error("phone_number is required (E.164, e.g. +905551234567)")]
    Required,
    #[error("phone_number contains invalid characters — only digits, separators (space . - ( ) /) and a leading + are allowed, e.g. +905551234567")]
    InvalidChars,
    #[error("phone_number must be in E.164 format, e.g. +905551234567 (leading +, country code, 8-15 digits)")]
    InvalidE164,
    #[error("phone_number must include the country code — use the international format with leading +, e.g. +905551234567")]
    NeedCountryCode,
}

/// Errors returned by `GeoService`.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum GeoError {
    #[error("invalid TCP peer")]
    InvalidPeer,
    #[error("untrusted proxy peer")]
    UntrustedProxy,
    #[error("unverified private proxy hop")]
    UnverifiedProxyHop,
    #[error("invalid IP header")]
    InvalidIpHeader,
    #[error("invalid forwarding chain")]
    InvalidForwardingChain,
    #[error("forwarding chain too long")]
    ForwardingChainTooLong,
    #[error("missing or repeated forwarding header")]
    MissingOrRepeatedHeader,
    #[error("real IPv6 missing behind Pseudo IPv4")]
    MissingRealIpv6,
    #[error("cross-zone Worker does not provide the original visitor IP")]
    CrossZoneWorker,
    #[error("inconsistent normalized Cloudflare identity")]
    InconsistentCloudflareIdentity,
}

/* ============================= Catalog Models ============================ */

/// Manifest file shape (`public/data/catalog/manifest.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogManifest {
    #[serde(default)]
    pub generated_at: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub countries: HashMap<String, usize>,
}

/// One purchasable brand/family card (`GET /api/catalog/brands`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Brand {
    pub family: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub brand_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub logo_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub logo_base_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bg_color: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub min: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub max: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default)]
    pub is_out_of_stock: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub country_code: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub product_type: String,
}

/// Brand category grouping inside `BrandsResponse`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BrandCategory {
    pub kind: String,
    pub category: String,
    #[serde(default)]
    pub brands: Vec<Brand>,
}

/// Response shape for `GET /api/catalog/brands` (unfiltered by kind).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BrandsResponse {
    pub country_code: String,
    #[serde(default)]
    pub categories: Vec<BrandCategory>,
}

/// Response shape for `GET /api/catalog/brands?kind=...`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FilteredBrandsResponse {
    pub categories: Vec<BrandCategory>,
}

/// Shop-side explanation when a dynamic range was clamped by an order ceiling.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RangeCap {
    pub reason: String,
    pub total_eur: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub daily_eur: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub monthly_eur: f64,
    pub supplier_max: f64,
}

/// Dynamic (open-value) product range.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ValueRange {
    pub min: f64,
    pub max: f64,
    pub currency: String,
    pub step_size: f64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub default: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap: Option<RangeCap>,
}

/// One purchasable SKU under a `Family` (fixed denomination or dynamic range).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Product {
    pub product_id: String,
    #[serde(default)]
    pub is_dynamic: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<ValueRange>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub coin: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub coin_amount: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub original_coin_amount: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub payment_method: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub delivery_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub points: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub product_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub denomination: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub localized_denomination: String,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub amount: f64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub currency_code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub face_value: Option<serde_json::Value>,
}

/// Supplier per-brand rich HTML description block.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct RichDescription {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub markup: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub how_to_redeem: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub term_and_conditions: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub country_code: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub locale: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub redeem_geo: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub brand_tagline: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub brand_use_case: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub brand_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub brand_alt_names: String,
    #[serde(default, rename = "sizeInBytes", skip_serializing_if = "is_zero_usize")]
    pub size_in_bytes: usize,
}

/// Family catalog entry returned by `GET /api/catalog/products` and `GET /api/catalog/products/{productId}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Family {
    pub country_code: String,
    pub category: String,
    #[serde(default)]
    pub additional_categories: Vec<String>,
    pub kind: String,
    #[serde(default)]
    pub default_denomination: String,
    #[serde(default)]
    pub products: Vec<Product>,
    pub family: String,
    #[serde(default)]
    pub brand_id: String,
    #[serde(default)]
    pub brand: String,
    #[serde(default)]
    pub is_out_of_stock: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub logo_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub logo_base_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bg_color: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub product_tc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rich_description: Option<RichDescription>,
}

/// Response shape for `GET /api/catalog/price`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PriceQuote {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mock: bool,
    pub price_checked_at: DateTime<Utc>,
    pub price_expires_at: DateTime<Utc>,
    pub price_source: String,
    pub product_id: String,
    pub is_dynamic: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<ValueRange>,
    pub coin_amount: String,
    pub coin: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub original_coin_amount: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub payment_method: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub delivery_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub points: String,
}

/// Atomic quote price breakdown computed by `MarketEngine::compute_quote_price`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotePriceCalculation {
    pub brand_name: String,
    pub country_code: String,
    pub face_value: f64,
    pub currency: String,
    pub face_value_usd: f64,
    pub margin_pct: f64,
    pub total_usd: f64,
    pub total_eur: f64,
    pub btc_amount: f64,
    pub btc_amount_str: String,
    pub nim_amount: f64,
    pub estimated_nim: u64,
    pub usd_per_btc: f64,
    pub usd_per_nim: f64,
    pub usd_per_eur: f64,
    pub stale: bool,
    pub price_quote: PriceQuote,
}

/// Network option inside `CurrencyVia`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Network {
    pub name: String,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub chain_id: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_token: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub threshold: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub logo_url: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_suspended: bool,
}

/// Coin option inside `PaymentVia`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CurrencyVia {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub threshold: String,
    #[serde(default)]
    pub networks: Vec<Network>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_suspended: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub logo_url: String,
}

/// Payment rail entry returned by `GET /api/catalog/payment-vias`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PaymentVia {
    pub name: String,
    #[serde(default)]
    pub currencies: Vec<CurrencyVia>,
    pub available: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub logo_url: String,
}

/// Flat row returned by `GET /api/catalog/search`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchResultRow {
    pub family: String,
    pub kind: String,
    pub category: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub country_code: String,
}

/// Response shape for `GET /api/catalog/unavailable`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnavailableResponse {
    pub country: String,
    pub families: Vec<String>,
}

/// Inner payload of `GET /api/catalog/limits`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SupplierOrderLimitPayload {
    pub enabled: bool,
    pub currency: String,
    pub total_eur: f64,
    pub daily_eur: f64,
    pub monthly_eur: f64,
    pub margin_pct: f64,
    pub face_caps: BTreeMap<String, f64>,
    pub unpaid_orders_count: bool,
    pub scope: String,
}

/// Response shape for `GET /api/catalog/limits`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CatalogLimitsResponse {
    pub supplier_order_limit: SupplierOrderLimitPayload,
}

/// Operator entry in `GET /api/catalog/check-phone`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PhoneOperator {
    pub id: String,
    pub name: String,
}

/// Response shape for `GET /api/catalog/check-phone`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckPhoneResponse {
    pub phone_number: String,
    pub operators: Vec<PhoneOperator>,
    pub supported: bool,
    pub note: String,
}

/* ============================== Market Models ============================ */

/// Response shape for `GET /api/market/nim-rate`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NimRateResponse {
    pub usd_per_nim: f64,
    pub observed_at: DateTime<Utc>,
    pub sources: u32,
    pub cached: bool,
    pub age_seconds: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd_per_btc: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub btc_observed_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub btc_sources: Option<u32>,
}

/// Response shape for `GET /api/market/fx`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FxRatesResponse {
    pub base: String,
    pub usd_per_unit: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_observed_at: Option<String>,
    pub live_source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_currencies: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_age_seconds: Option<i64>,
}

/// External ER-API response shape (`open.er-api.com/v6/latest/USD`).
#[derive(Debug, Clone, Deserialize)]
pub struct ErApiRatesPayload {
    #[serde(default)]
    pub result: String,
    #[serde(default)]
    pub base_code: String,
    #[serde(default)]
    pub time_last_update_unix: Option<i64>,
    #[serde(default)]
    pub rates: HashMap<String, f64>,
}

/* =========================== Geo & Site Models =========================== */

/// Response shape for `GET /api/geo`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GeoResponse {
    pub ip: String,
    pub country: String,
    pub cloudflare: bool,
    pub country_hint: String,
    pub ip_hint: String,
}

/// Response shape for `GET /api/site`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SiteResponse {
    pub host: String,
    pub name: String,
    pub url: String,
}

/// Response shape for `GET /api/site-config`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SiteConfigResponse {
    pub site_host: String,
    pub site_name: String,
    pub burn_nim_address: String,
}

/* ========================= Rules & Order Limits ========================== */

/// Supplier per-order ceiling mirrored by the shop (`internal/catalog/orderlimit.go`).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct OrderLimit {
    pub total_eur: f64,
    pub daily_eur: f64,
    pub monthly_eur: f64,
    pub margin_pct: f64,
}

impl OrderLimit {
    /// Default Lightning limit mirrored from CryptoRefills (100 EUR / order, 100 EUR daily, 300 EUR monthly, 5% margin floor).
    pub fn default_lightning() -> Self {
        Self {
            total_eur: 100.0,
            daily_eur: 100.0,
            monthly_eur: 300.0,
            margin_pct: 5.0,
        }
    }

    pub fn enabled(&self) -> bool {
        self.total_eur > 0.0 && self.total_eur.is_finite()
    }

    /// Largest EUR face value whose total (face + margin) fits under `total_eur`.
    pub fn face_cap_eur(&self) -> f64 {
        if !self.enabled() {
            return 0.0;
        }
        let m = if self.margin_pct.is_finite() && self.margin_pct >= 0.0 {
            self.margin_pct
        } else {
            0.0
        };
        self.total_eur / (1.0 + m / 100.0)
    }

    /// Face cap converted to USD using the supplied `eur_usd` rate (USD per 1 EUR).
    pub fn face_cap_usd(&self, eur_usd: f64) -> f64 {
        if !self.enabled() || !eur_usd.is_finite() || eur_usd <= 0.0 {
            return 0.0;
        }
        self.face_cap_eur() * eur_usd
    }

    /// Largest whole face value in `currency` given `eur_usd` and `usd_per_unit(currency)`.
    pub fn face_cap_in(&self, currency: &str, eur_usd: f64, usd_per_currency: Option<f64>) -> f64 {
        if !self.enabled() {
            return 0.0;
        }
        let code = currency.trim().to_ascii_uppercase();
        if code == "EUR" {
            return self.face_cap_eur().floor();
        }
        match usd_per_currency {
            Some(rate) if rate.is_finite() && rate > 0.0 => {
                (self.face_cap_usd(eur_usd) / rate).floor()
            }
            _ => 0.0,
        }
    }

    /// Tightens `margin_pct` if an observed supplier fee is higher than the configured floor.
    pub fn with_margin_floor(&self, observed_pct: f64) -> Self {
        if !observed_pct.is_finite() || observed_pct <= self.margin_pct {
            return *self;
        }
        Self {
            margin_pct: observed_pct,
            ..*self
        }
    }

    /// Folds this ceiling into `rules.max_face_value_usd` if tighter.
    pub fn apply(&self, rules: &mut CatalogRules, eur_usd: f64) -> bool {
        let cap_usd = self.face_cap_usd(eur_usd);
        if cap_usd <= 0.0 {
            return false;
        }
        if rules.max_face_value_usd > 0.0 && rules.max_face_value_usd <= cap_usd {
            return false;
        }
        rules.max_face_value_usd = cap_usd;
        rules.active_order_limit = Some(*self);
        true
    }

    /// Constructs a `RangeCap` annotation for a clamped dynamic range.
    pub fn range_cap(&self, original_max: f64) -> Option<RangeCap> {
        if !self.enabled() {
            return None;
        }
        Some(RangeCap {
            reason: RANGE_CAP_SUPPLIER_ORDER_LIMIT.to_string(),
            total_eur: self.total_eur,
            daily_eur: self.daily_eur,
            monthly_eur: self.monthly_eur,
            supplier_max: original_max,
        })
    }
}

/// Operator-controlled catalog visibility policy (`internal/catalog/rules.go`).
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
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub out_of_stock_policy: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub updated_by: String,
    /// Ephemeral process-level order limit folded in per request (never serialized).
    #[serde(skip)]
    pub active_order_limit: Option<OrderLimit>,
}

impl CatalogRules {
    /// Normalizes lists (trimmed, case-folded, deduplicated) and policy defaults.
    pub fn normalize(&mut self) {
        self.hidden_families = clean_set(&self.hidden_families, false);
        self.banned_categories = clean_set(&self.banned_categories, false);
        self.banned_kinds = clean_set(&self.banned_kinds, false);
        self.hidden_countries = clean_set(&self.hidden_countries, true);
        self.visible_countries = clean_set(&self.visible_countries, true);
        if self.max_face_value_usd < 0.0 || !self.max_face_value_usd.is_finite() {
            self.max_face_value_usd = 0.0;
        }
        let p = self.out_of_stock_policy.trim().to_ascii_lowercase();
        self.out_of_stock_policy = if p == "hide" {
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
        if contains_fold(&self.hidden_countries, &c) {
            return false;
        }
        if !self.visible_countries.is_empty() && !contains_fold(&self.visible_countries, &c) {
            return false;
        }
        true
    }

    pub fn is_family_hidden(&self, family: &str) -> bool {
        let lf = family.trim().to_lowercase();
        if !lf.is_empty() {
            for h in HARD_HIDDEN_FAMILIES {
                if lf.contains(h) {
                    return true;
                }
            }
        }
        contains_fold(&self.hidden_families, family)
    }

    pub fn is_category_banned(&self, category: &str) -> bool {
        if category.is_empty() {
            return false;
        }
        if is_emoney_category(category) {
            return true;
        }
        contains_fold(&self.banned_categories, category)
    }

    pub fn any_category_banned(&self, categories: &[&str]) -> bool {
        categories.iter().any(|c| self.is_category_banned(c))
    }

    pub fn is_kind_banned(&self, kind: &str) -> bool {
        contains_fold(&self.banned_kinds, kind)
    }

    pub fn hide_out_of_stock(&self) -> bool {
        self.out_of_stock_policy.eq_ignore_ascii_case("hide")
    }

    pub fn denomination_visible(&self, face_usd: f64) -> bool {
        if self.max_face_value_usd <= 0.0 || face_usd <= 0.0 {
            return true;
        }
        face_usd <= self.max_face_value_usd
    }
}

/// Returns true if a category string normalizes to `"emoney"` (ignoring whitespace, `-`, `_`).
pub fn is_emoney_category(category: &str) -> bool {
    let normalized: String = category
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
        .flat_map(|c| c.to_lowercase())
        .collect();
    normalized == "emoney"
}

fn contains_fold(list: &[String], needle: &str) -> bool {
    let n = needle.trim().to_lowercase();
    if n.is_empty() {
        return false;
    }
    list.iter().any(|s| s.trim().to_lowercase() == n)
}

fn clean_set(input: &[String], uppercase: bool) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(input.len());
    for raw in input {
        let cleaned: String = raw
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        let folded = if uppercase {
            cleaned.to_uppercase()
        } else {
            cleaned.to_lowercase()
        };
        if !folded.is_empty() && seen.insert(folded.clone()) {
            out.push(folded);
        }
    }
    out
}

fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}
