//! Lock-free `MarketEngine` (`ArcSwap`) for NIM/EUR/USD/BTC rates, FX table, quote pricing,
//! margin application, and staleness tracking.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use arc_swap::ArcSwap;
use chrono::{DateTime, Duration, Utc};

use crate::models::{
    ErApiRatesPayload, FxRatesResponse, MarketError, NimRateResponse, PriceQuote,
    QuotePriceCalculation,
};

const FX_RATE_MIN: f64 = 1e-10;
const FX_RATE_MAX: f64 = 100_000.0;
const MIN_LIVE_FX_CURRENCIES: usize = 50;
const DEFAULT_STALE_AFTER_SECS: i64 = 300;
const DEFAULT_MARGIN_PCT: f64 = 5.0;

/// Immutable snapshot of NIM/USD, BTC/USD, and EUR/USD market rates.
#[derive(Debug, Clone)]
pub struct MarketSnapshot {
    pub nim_usd: f64,
    pub btc_usd: f64,
    pub eur_usd: f64,
    pub nim_observed_at: DateTime<Utc>,
    pub btc_observed_at: DateTime<Utc>,
    pub nim_sources: u32,
    pub btc_sources: u32,
    pub updated_at: DateTime<Utc>,
    pub fetched: bool,
}

impl Default for MarketSnapshot {
    fn default() -> Self {
        let epoch = DateTime::<Utc>::UNIX_EPOCH;
        Self {
            nim_usd: 0.0,
            btc_usd: 0.0,
            eur_usd: 1.08,
            nim_observed_at: epoch,
            btc_observed_at: epoch,
            nim_sources: 0,
            btc_sources: 0,
            updated_at: epoch,
            fetched: false,
        }
    }
}

/// Immutable FX table snapshot (`USD per 1 unit of currency`).
#[derive(Debug, Clone)]
pub struct FxSnapshot {
    pub usd_per_unit: HashMap<String, f64>,
    pub live_observed_at: Option<DateTime<Utc>>,
    pub live_source: String,
    pub live_currencies: usize,
}

impl FxSnapshot {
    pub fn embedded() -> Self {
        let base = embedded_usd_per_unit();
        let len = base.len();
        Self {
            usd_per_unit: base,
            live_observed_at: None,
            live_source: "embedded".to_string(),
            live_currencies: len,
        }
    }
}

/// Lock-free market & FX pricing engine backed by `ArcSwap`.
#[derive(Debug)]
pub struct MarketEngine {
    rates: ArcSwap<MarketSnapshot>,
    fx: ArcSwap<FxSnapshot>,
    stale_after_secs: i64,
    default_margin_pct: f64,
}

impl Default for MarketEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl MarketEngine {
    /// Creates a cold `MarketEngine` with the embedded FX baseline (no oracle rates fetched yet).
    pub fn new() -> Self {
        Self {
            rates: ArcSwap::from_pointee(MarketSnapshot::default()),
            fx: ArcSwap::from_pointee(FxSnapshot::embedded()),
            stale_after_secs: DEFAULT_STALE_AFTER_SECS,
            default_margin_pct: DEFAULT_MARGIN_PCT,
        }
    }

    /// Creates a warm `MarketEngine` pre-seeded with realistic NIM/BTC/EUR rates for tests and dev mode.
    pub fn new_with_seed() -> Self {
        let engine = Self::new();
        let now = Utc::now();
        let _ = engine.update_rates(0.00125, 95_000.0, 3, 3, now);
        engine
    }

    /// Configures the staleness threshold in seconds (default: 300s).
    pub fn with_stale_threshold_secs(mut self, secs: i64) -> Self {
        self.stale_after_secs = secs.max(1);
        self
    }

    /// Configures the default margin percentage applied by `compute_quote_price` when none is passed.
    pub fn with_default_margin_pct(mut self, margin_pct: f64) -> Self {
        if margin_pct.is_finite() && margin_pct >= 0.0 {
            self.default_margin_pct = margin_pct;
        }
        self
    }

    /// Atomically updates NIM/USD and BTC/USD oracle rates while keeping the latest EUR/USD rate.
    pub fn update_rates(
        &self,
        nim_usd: f64,
        btc_usd: f64,
        nim_sources: u32,
        btc_sources: u32,
        observed_at: DateTime<Utc>,
    ) -> Result<(), MarketError> {
        if !nim_usd.is_finite() || nim_usd <= 0.0 {
            return Err(MarketError::InvalidRate("nim_usd must be finite and positive"));
        }
        if !btc_usd.is_finite() || btc_usd <= 0.0 {
            return Err(MarketError::InvalidRate("btc_usd must be finite and positive"));
        }
        let eur_usd = self.usd_per_unit("EUR").unwrap_or(1.08);
        let snap = MarketSnapshot {
            nim_usd,
            btc_usd,
            eur_usd,
            nim_observed_at: observed_at,
            btc_observed_at: observed_at,
            nim_sources,
            btc_sources,
            updated_at: Utc::now(),
            fetched: true,
        };
        self.rates.store(Arc::new(snap));
        Ok(())
    }

    /// Atomically installs a custom `MarketSnapshot` (useful for testing staleness or warm restarts).
    pub fn swap_market_snapshot(&self, snap: MarketSnapshot) {
        self.rates.store(Arc::new(snap));
    }

    /// Returns the current lock-free `MarketSnapshot`.
    pub fn market_snapshot(&self) -> Arc<MarketSnapshot> {
        self.rates.load_full()
    }

    /// Returns whether the NIM/BTC rate snapshot is unfetched or older than `stale_after_secs`.
    pub fn is_stale(&self) -> bool {
        let snap = self.rates.load();
        if !snap.fetched || snap.nim_usd <= 0.0 {
            return true;
        }
        Utc::now().signed_duration_since(snap.updated_at).num_seconds() > self.stale_after_secs
    }

    /// Returns the age in seconds of the current rate snapshot, or `None` if unfetched.
    pub fn age_seconds(&self) -> Option<i64> {
        let snap = self.rates.load();
        if !snap.fetched {
            return None;
        }
        Some(
            Utc::now()
                .signed_duration_since(snap.updated_at)
                .num_seconds()
                .max(0),
        )
    }

    /// Returns NIM price expressed in EUR (`usd_per_nim / usd_per_eur`).
    pub fn nim_eur(&self) -> Option<f64> {
        let snap = self.rates.load();
        if !snap.fetched || snap.nim_usd <= 0.0 {
            return None;
        }
        let eur_usd = self.usd_per_unit("EUR").unwrap_or(snap.eur_usd);
        if eur_usd <= 0.0 || !eur_usd.is_finite() {
            return None;
        }
        Some(snap.nim_usd / eur_usd)
    }

    /// Builds the exact `GET /api/market/nim-rate` response, or `MarketError::WarmingUp` on cold start.
    pub fn nim_rate_response(&self) -> Result<NimRateResponse, MarketError> {
        let snap = self.rates.load();
        if !snap.fetched || snap.nim_usd <= 0.0 {
            return Err(MarketError::WarmingUp);
        }
        let age_seconds = Utc::now()
            .signed_duration_since(snap.updated_at)
            .num_seconds()
            .max(0);
        let (usd_per_btc, btc_observed_at, btc_sources) = if snap.btc_usd > 0.0 {
            (
                Some(snap.btc_usd),
                Some(snap.btc_observed_at),
                Some(snap.btc_sources),
            )
        } else {
            (None, None, None)
        };
        Ok(NimRateResponse {
            usd_per_nim: snap.nim_usd,
            observed_at: snap.nim_observed_at,
            sources: snap.nim_sources,
            cached: true,
            age_seconds,
            usd_per_btc,
            btc_observed_at,
            btc_sources,
        })
    }

    /// Parses an ER-API JSON payload (`units per 1 USD`), inverts each rate to `USD per 1 unit`,
    /// runs sanity checks (`USD == 1.0`, `>= 50` currencies), and atomically swaps the FX table.
    pub fn update_fx_from_er_api_json(
        &self,
        body: &[u8],
        source: &str,
    ) -> Result<usize, MarketError> {
        let payload: ErApiRatesPayload = serde_json::from_slice(body)?;
        if !payload.result.is_empty() && !payload.result.eq_ignore_ascii_case("success") {
            return Err(MarketError::FxRejected(format!(
                "result={:?}",
                payload.result
            )));
        }
        if !payload.base_code.is_empty() && !payload.base_code.eq_ignore_ascii_case("USD") {
            return Err(MarketError::FxRejected(format!(
                "base_code={:?} (need USD)",
                payload.base_code
            )));
        }
        if payload.rates.is_empty() {
            return Err(MarketError::FxRejected("no rates in payload".to_string()));
        }

        let mut inverted = HashMap::with_capacity(payload.rates.len());
        for (code, per_usd) in payload.rates {
            if !per_usd.is_finite() || per_usd <= 0.0 {
                continue;
            }
            inverted.insert(code.trim().to_ascii_uppercase(), 1.0 / per_usd);
        }
        if inverted.is_empty() {
            return Err(MarketError::FxRejected(
                "every rate was non-positive".to_string(),
            ));
        }

        let observed_at = payload
            .time_last_update_unix
            .and_then(|u| {
                if u <= 0 {
                    return None;
                }
                let dt = DateTime::<Utc>::from_timestamp(u, 0)?;
                if dt > Utc::now() + Duration::hours(24) {
                    return None;
                }
                Some(dt)
            })
            .unwrap_or_else(Utc::now);

        self.update_fx_rates(inverted, source, observed_at)
    }

    /// Validates and atomically swaps a `USD per 1 unit` FX table merged over the embedded baseline.
    pub fn update_fx_rates(
        &self,
        usd_per_unit: HashMap<String, f64>,
        source: &str,
        observed_at: DateTime<Utc>,
    ) -> Result<usize, MarketError> {
        let mut clean = HashMap::with_capacity(usd_per_unit.len());
        for (code, rate) in usd_per_unit {
            let code = code.trim().to_ascii_uppercase();
            if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_uppercase()) {
                continue;
            }
            if !rate.is_finite() || !(FX_RATE_MIN..=FX_RATE_MAX).contains(&rate) {
                continue;
            }
            clean.insert(code, rate);
        }

        match clean.get("USD") {
            Some(&usd) if (usd - 1.0).abs() <= 1e-9 => {}
            _ => {
                return Err(MarketError::FxRejected(
                    "missing or non-unit USD base rate".to_string(),
                ));
            }
        }
        if clean.len() < MIN_LIVE_FX_CURRENCIES {
            return Err(MarketError::FxRejected(format!(
                "only {} currencies accepted (minimum {})",
                clean.len(),
                MIN_LIVE_FX_CURRENCIES
            )));
        }

        let live_count = clean.len();
        let mut merged = embedded_usd_per_unit();
        for (k, v) in clean {
            merged.insert(k, v);
        }

        let eur_usd = merged.get("EUR").copied().unwrap_or(1.08);
        self.fx.store(Arc::new(FxSnapshot {
            usd_per_unit: merged,
            live_observed_at: Some(observed_at),
            live_source: source.to_string(),
            live_currencies: live_count,
        }));

        // Keep `eur_usd` in MarketSnapshot synchronized.
        let cur = self.rates.load_full();
        if (cur.eur_usd - eur_usd).abs() > 1e-12 {
            let mut next = (*cur).clone();
            next.eur_usd = eur_usd;
            self.rates.store(Arc::new(next));
        }

        Ok(live_count)
    }

    /// Builds the exact `GET /api/market/fx` response.
    pub fn fx_rates_response(&self) -> FxRatesResponse {
        let snap = self.fx.load();
        let usd_per_unit: BTreeMap<String, f64> = snap
            .usd_per_unit
            .iter()
            .map(|(k, &v)| (k.clone(), v))
            .collect();
        match snap.live_observed_at {
            Some(at) => FxRatesResponse {
                base: "USD".to_string(),
                usd_per_unit,
                live_observed_at: Some(at.to_rfc3339()),
                live_source: snap.live_source.clone(),
                live_currencies: Some(snap.live_currencies),
                live_age_seconds: Some(Utc::now().signed_duration_since(at).num_seconds().max(0)),
            },
            None => FxRatesResponse {
                base: "USD".to_string(),
                usd_per_unit,
                live_observed_at: None,
                live_source: snap.live_source.clone(),
                live_currencies: None,
                live_age_seconds: None,
            },
        }
    }

    /// Returns `USD per 1 unit` for an ISO-4217 currency code.
    pub fn usd_per_unit(&self, code: &str) -> Option<f64> {
        let code = code.trim().to_ascii_uppercase();
        self.fx.load().usd_per_unit.get(&code).copied()
    }

    /// Reports whether `code` exists in the active FX table.
    pub fn currency_known(&self, code: &str) -> bool {
        self.usd_per_unit(code).is_some()
    }

    /// Converts `amount` in `currency` to USD. Unknown codes fall back to 1:1 (matching `catalog.ToUSD`).
    pub fn to_usd(&self, amount: f64, currency: &str) -> f64 {
        match self.usd_per_unit(currency) {
            Some(rate) => amount * rate,
            None => amount,
        }
    }

    /// Converts a USD amount to local currency units (`usd / usd_per_unit`).
    pub fn usd_to_local(&self, usd: f64, currency: &str) -> Option<f64> {
        let rate = self.usd_per_unit(currency)?;
        if rate <= 0.0 || !rate.is_finite() {
            return None;
        }
        Some(usd / rate)
    }

    /// Returns a cloned copy of the active FX table (`USD per 1 unit`).
    pub fn fx_table(&self) -> HashMap<String, f64> {
        self.fx.load().usd_per_unit.clone()
    }

    /// Atomic quote price calculation: converts a product's local face value to USD/EUR,
    /// applies the configured/overridden supplier margin, and computes exact BTC & NIM amounts
    /// plus a wire-compatible `PriceQuote` (`GET /api/catalog/price`).
    pub fn compute_quote_price(
        &self,
        brand_name: &str,
        country_code: &str,
        face_value: f64,
        currency: &str,
        margin_pct: Option<f64>,
        mock: bool,
    ) -> Result<QuotePriceCalculation, MarketError> {
        let brand = brand_name.trim();
        let country = country_code.trim().to_ascii_uppercase();
        if brand.is_empty()
            || country.len() != 2
            || !face_value.is_finite()
            || face_value <= 0.0
            || face_value >= 100_000_000.0
        {
            return Err(MarketError::InvalidPriceParameters);
        }

        // Single atomic snapshot loads so all derived numbers are mutually consistent.
        let mkt = self.rates.load_full();
        let fx = self.fx.load_full();

        if !mkt.fetched || mkt.nim_usd <= 0.0 || mkt.btc_usd <= 0.0 {
            return Err(MarketError::WarmingUp);
        }

        let cur = currency.trim().to_ascii_uppercase();
        let rate_usd = fx.usd_per_unit.get(&cur).copied().unwrap_or(1.0);
        let usd_per_eur = fx.usd_per_unit.get("EUR").copied().unwrap_or(mkt.eur_usd);
        if usd_per_eur <= 0.0 || !usd_per_eur.is_finite() {
            return Err(MarketError::InvalidRate("eur_usd must be positive"));
        }

        let applied_margin = match margin_pct {
            Some(m) if m.is_finite() && m >= 0.0 => m,
            _ => self.default_margin_pct,
        };

        let face_value_usd = face_value * rate_usd;
        let total_usd = face_value_usd * (1.0 + applied_margin / 100.0);
        let total_eur = total_usd / usd_per_eur;
        let btc_amount = total_usd / mkt.btc_usd;
        let btc_amount_str = format_plain_btc(btc_amount);
        let nim_amount = total_usd / mkt.nim_usd;
        let estimated_nim = nim_amount.ceil().max(1.0) as u64;

        let now = Utc::now();
        let stale = now.signed_duration_since(mkt.updated_at).num_seconds() > self.stale_after_secs;

        let slug = brand
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>();
        let product_id = format!("{}-{}-{}", slug, country.to_lowercase(), face_value as u64);

        let price_quote = PriceQuote {
            mock,
            price_checked_at: now,
            price_expires_at: now + Duration::seconds(15),
            price_source: "/v4/products/price".to_string(),
            product_id,
            is_dynamic: true,
            range: None,
            coin_amount: btc_amount_str.clone(),
            coin: "BTC".to_string(),
            original_coin_amount: btc_amount_str.clone(),
            payment_method: "USER_WALLET".to_string(),
            delivery_type: "INSTANT".to_string(),
            points: String::new(),
        };

        Ok(QuotePriceCalculation {
            brand_name: brand.to_string(),
            country_code: country,
            face_value,
            currency: cur,
            face_value_usd,
            margin_pct: applied_margin,
            total_usd,
            total_eur,
            btc_amount,
            btc_amount_str,
            nim_amount,
            estimated_nim,
            usd_per_btc: mkt.btc_usd,
            usd_per_nim: mkt.nim_usd,
            usd_per_eur,
            stale,
            price_quote,
        })
    }
}

/// Formats a BTC amount in plain decimal (8 satoshi digits, trimmed trailing zeros, never scientific notation).
pub fn format_plain_btc(btc: f64) -> String {
    let s = format!("{btc:.8}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Curated baseline FX table (`USD per 1 unit`) ported verbatim from `internal/catalog/fx.go`.
pub fn embedded_usd_per_unit() -> HashMap<String, f64> {
    const ENTRIES: &[(&str, f64)] = &[
        ("AED", 0.272), ("AFN", 0.014), ("ALL", 0.011), ("AMD", 0.0026), ("ANG", 0.555),
        ("AOA", 0.0011), ("ARS", 0.0006565614), ("AUD", 0.65), ("AWG", 0.555), ("AZN", 0.588),
        ("BAM", 0.555), ("BBD", 0.5), ("BDT", 0.0085), ("BGN", 0.555), ("BHD", 2.65),
        ("BIF", 0.00034), ("BMD", 1.0), ("BND", 0.74), ("BOB", 0.08309521), ("BRL", 0.185),
        ("BSD", 1.0), ("BTN", 0.01037614), ("BWP", 0.073), ("BYN", 0.30), ("BZD", 0.497),
        ("CAD", 0.73), ("CDF", 0.000432955), ("CHF", 1.13), ("CLP", 0.00105), ("CNY", 0.138),
        ("COP", 0.0003019391), ("CRC", 0.0019), ("CUP", 0.037), ("CVE", 0.0104), ("CZK", 0.044),
        ("DJF", 0.0056), ("DKK", 0.146), ("DOP", 0.0165), ("DZD", 0.0075), ("EGP", 0.0205),
        ("ERN", 0.0667), ("ETB", 0.006141066), ("EUR", 1.08), ("FJD", 0.445), ("FKP", 1.27),
        ("GBP", 1.27), ("GEL", 0.37), ("GHS", 0.0862349), ("GIP", 1.27), ("GMD", 0.014),
        ("GNF", 0.000115), ("GTQ", 0.128), ("GYD", 0.0048), ("HKD", 0.128), ("HNL", 0.0395),
        ("HRK", 0.143), ("HTG", 0.0076), ("HUF", 0.00275), ("IDR", 0.000062), ("ILS", 0.3274182),
        ("INR", 0.0118), ("IQD", 0.00076), ("IRR", 0.000001288239), ("ISK", 0.0073),
        ("JMD", 0.0063), ("JOD", 1.41), ("JPY", 0.0066), ("KES", 0.0077), ("KGS", 0.0114),
        ("KHR", 0.000245), ("KMF", 0.0022), ("KRW", 0.00073), ("KWD", 3.25), ("KYD", 1.2),
        ("KZT", 0.0021), ("LAK", 0.000046), ("LBP", 0.0000112), ("LKR", 0.0034),
        ("LRD", 0.0052), ("LSL", 0.055), ("LYD", 0.1563888), ("MAD", 0.10), ("MDL", 0.057),
        ("MGA", 0.00022), ("MKD", 0.0178), ("MMK", 0.00048), ("MNT", 0.00029),
        ("MOP", 0.132), ("MRU", 0.025), ("MUR", 0.0215), ("MVR", 0.065), ("MWK", 0.00058),
        ("MXN", 0.055), ("MYR", 0.225), ("MZN", 0.0156), ("NAD", 0.055), ("NGN", 0.00065),
        ("NIO", 0.027), ("NOK", 0.093), ("NPR", 0.0074), ("NZD", 0.60), ("OMR", 2.60),
        ("PAB", 1.0), ("PEN", 0.27), ("PGK", 0.25), ("PHP", 0.0175), ("PKR", 0.0036),
        ("PLN", 0.25), ("PYG", 0.0001712849), ("QAR", 0.274), ("RON", 0.217), ("RSD", 0.0093),
        ("RUB", 0.0105), ("RWF", 0.00073), ("SAR", 0.266), ("SBD", 0.12), ("SCR", 0.07),
        ("SDG", 0.0017), ("SEK", 0.095), ("SGD", 0.74), ("SHP", 1.27), ("SLE", 0.04056061),
        ("SLL", 0.00004056061), ("SOS", 0.00175), ("SRD", 0.028), ("SSP", 0.0001767697),
        ("STN", 0.04592538), ("SVC", 0.114), ("SYP", 0.008209578), ("SZL", 0.055), ("THB", 0.029),
        ("TJS", 0.1083966), ("TMT", 0.286), ("TND", 0.32), ("TOP", 0.42), ("TRY", 0.02035214),
        ("TTD", 0.147), ("TWD", 0.031), ("TZS", 0.00038), ("UAH", 0.024), ("UGX", 0.00027),
        ("USD", 1.0), ("UYU", 0.025), ("UZS", 0.00008), ("VES", 0.00114762), ("VND", 0.0000395),
        ("VUV", 0.0084), ("WST", 0.36), ("XAF", 0.00165), ("XCD", 0.37), ("XOF", 0.00165),
        ("XPF", 0.0084), ("YER", 0.004), ("ZAR", 0.055), ("ZMW", 0.05076607), ("ZWL", 0.03736181),
    ];
    ENTRIES.iter().map(|&(k, v)| (k.to_string(), v)).collect()
}
