//! Fixed-point integer money arithmetic for USD (`Micros`, `Cents`) and NIM (`Lunas`).
//!
//! Replaces floating-point currency math to guarantee zero float drift on order totals,
//! daily/monthly spend limits, cashback payouts, and NIM quote rounding.

use std::fmt;
use std::ops::{Add, AddAssign, Neg, Sub, SubAssign};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Decimal places kept in [`Micros`] (matching SQL `NUMERIC(18,6)` and Go `money.Scale`).
pub const MICROS_SCALE: usize = 6;
/// 1 USD = 1,000,000 micro-USD.
pub const MICROS_PER_USD: i64 = 1_000_000;
/// 1 cent = 10,000 micro-USD.
pub const MICROS_PER_CENT: i64 = 10_000;
/// 1 USD = 100 cents.
pub const CENTS_PER_USD: i64 = 100;
/// 1 NIM = 100,000 Lunas.
pub const LUNAS_PER_NIM: i64 = 100_000;
/// Maximum margin in basis points (50.00%).
pub const MAX_MARGIN_BPS: u32 = 5_000;
/// Basis-points denominator (100.00%).
pub const BPS_DENOMINATOR: i128 = 10_000;

/// Largest whole-USD value whose product with `MICROS_PER_USD` fits in `i64`.
const MAX_WHOLE_USD: i64 = i64::MAX / MICROS_PER_USD - 1;
/// Largest whole-NIM value whose product with `LUNAS_PER_NIM` fits in `i64`.
const MAX_WHOLE_NIM: i64 = i64::MAX / LUNAS_PER_NIM - 1;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MoneyError {
    #[error("money: empty amount")]
    Empty,
    #[error("money: malformed amount {0:?}")]
    Malformed(String),
    #[error("money: {0:?} has more than {1} decimal places")]
    TooManyDecimals(String, usize),
    #[error("money: amount exceeds representable range")]
    Overflow,
    #[error("money: invalid quote inputs")]
    InvalidQuoteInputs,
    #[error("money: invalid margin bps (must be 0..={MAX_MARGIN_BPS})")]
    InvalidMargin,
}

/// Fixed-point USD amount in millionths of a dollar (1 USD = 1,000,000 micros).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Micros(pub i64);

/// Fixed-point USD amount in cents (1 USD = 100 cents).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Cents(pub i64);

/// Fixed-point Nimiq amount in Lunas (1 NIM = 100,000 Lunas).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Lunas(pub i64);

impl Micros {
    pub const ZERO: Self = Self(0);

    pub const fn from_raw(micros: i64) -> Self {
        Self(micros)
    }

    pub const fn raw(self) -> i64 {
        self.0
    }

    pub fn from_dollars(dollars: i64) -> Result<Self, MoneyError> {
        dollars
            .checked_mul(MICROS_PER_USD)
            .map(Self)
            .ok_or(MoneyError::Overflow)
    }

    pub fn from_cents(cents: i64) -> Result<Self, MoneyError> {
        cents
            .checked_mul(MICROS_PER_CENT)
            .map(Self)
            .ok_or(MoneyError::Overflow)
    }

    /// Strictly parses a decimal USD string (e.g. `"12.50"`, `"-0.000001"`, `"3"`) into `Micros`.
    /// Rejects non-zero digits beyond 6 decimal places, embedded signs, and overflow.
    pub fn parse(input: &str) -> Result<Self, MoneyError> {
        parse_fixed(input, MICROS_SCALE, MICROS_PER_USD, MAX_WHOLE_USD).map(Self)
    }

    /// Converts a finite `f64` USD amount into `Micros`, rounding half away from zero.
    pub fn from_f64_rounded(f: f64) -> Result<Self, MoneyError> {
        if !f.is_finite() {
            return Err(MoneyError::Malformed(f.to_string()));
        }
        let scaled = f * (MICROS_PER_USD as f64);
        let rounded = if scaled < 0.0 {
            (scaled - 0.5).trunc()
        } else {
            (scaled + 0.5).trunc()
        };
        if rounded > (i64::MAX as f64) || rounded < (i64::MIN as f64) {
            return Err(MoneyError::Overflow);
        }
        Ok(Self(rounded as i64))
    }

    /// Converts to `f64` for display or external API payloads only.
    pub fn to_f64(self) -> f64 {
        (self.0 as f64) / (MICROS_PER_USD as f64)
    }

    pub const fn is_positive(self) -> bool {
        self.0 > 0
    }

    pub const fn is_negative(self) -> bool {
        self.0 < 0
    }

    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    pub fn checked_add(self, rhs: Self) -> Result<Self, MoneyError> {
        self.0
            .checked_add(rhs.0)
            .map(Self)
            .ok_or(MoneyError::Overflow)
    }

    pub fn checked_sub(self, rhs: Self) -> Result<Self, MoneyError> {
        self.0
            .checked_sub(rhs.0)
            .map(Self)
            .ok_or(MoneyError::Overflow)
    }

    pub fn checked_mul(self, qty: i64) -> Result<Self, MoneyError> {
        self.0
            .checked_mul(qty)
            .map(Self)
            .ok_or(MoneyError::Overflow)
    }

    /// Converts to [`Cents`], rounding half away from zero.
    pub fn to_cents_rounded(self) -> Cents {
        let v = self.0 as i128;
        let half = (MICROS_PER_CENT as i128) / 2;
        let rounded = if v >= 0 {
            (v + half) / (MICROS_PER_CENT as i128)
        } else {
            (v - half) / (MICROS_PER_CENT as i128)
        };
        Cents(rounded as i64)
    }

    /// Computes `floor(self * bps / 10_000)` using exact `i128` arithmetic (for non-negative amounts).
    pub fn apply_bps_floor(self, bps: u32) -> Result<Self, MoneyError> {
        if self.0 < 0 {
            return Err(MoneyError::InvalidQuoteInputs);
        }
        let num = (self.0 as i128) * (bps as i128);
        let res = num / BPS_DENOMINATOR;
        i64::try_from(res).map(Self).map_err(|_| MoneyError::Overflow)
    }

    /// Computes `ceil(self * bps / 10_000)` using exact `i128` arithmetic (for non-negative amounts).
    pub fn apply_bps_ceil(self, bps: u32) -> Result<Self, MoneyError> {
        if self.0 < 0 {
            return Err(MoneyError::InvalidQuoteInputs);
        }
        let num = (self.0 as i128) * (bps as i128);
        let res = ceil_div_i128(num, BPS_DENOMINATOR);
        i64::try_from(res).map(Self).map_err(|_| MoneyError::Overflow)
    }
}

impl fmt::Display for Micros {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        format_fixed(f, self.0, MICROS_PER_USD, MICROS_SCALE)
    }
}

impl Add for Micros {
    type Output = Self;
    fn add(self, rhs: Self) -> Self::Output {
        Self(self.0.saturating_add(rhs.0))
    }
}

impl AddAssign for Micros {
    fn add_assign(&mut self, rhs: Self) {
        self.0 = self.0.saturating_add(rhs.0);
    }
}

impl Sub for Micros {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self::Output {
        Self(self.0.saturating_sub(rhs.0))
    }
}

impl SubAssign for Micros {
    fn sub_assign(&mut self, rhs: Self) {
        self.0 = self.0.saturating_sub(rhs.0);
    }
}

impl Neg for Micros {
    type Output = Self;
    fn neg(self) -> Self::Output {
        Self(self.0.saturating_neg())
    }
}

impl Cents {
    pub const ZERO: Self = Self(0);

    pub const fn from_raw(cents: i64) -> Self {
        Self(cents)
    }

    pub const fn raw(self) -> i64 {
        self.0
    }

    pub fn to_micros(self) -> Result<Micros, MoneyError> {
        Micros::from_cents(self.0)
    }

    pub fn parse(input: &str) -> Result<Self, MoneyError> {
        parse_fixed(input, 2, CENTS_PER_USD, i64::MAX / CENTS_PER_USD - 1).map(Self)
    }
}

impl fmt::Display for Cents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        format_fixed(f, self.0, CENTS_PER_USD, 2)
    }
}

impl Lunas {
    pub const ZERO: Self = Self(0);

    pub const fn from_raw(lunas: i64) -> Self {
        Self(lunas)
    }

    pub const fn raw(self) -> i64 {
        self.0
    }

    pub fn from_nim(nim: i64) -> Result<Self, MoneyError> {
        nim.checked_mul(LUNAS_PER_NIM)
            .map(Self)
            .ok_or(MoneyError::Overflow)
    }

    /// Parses a decimal NIM string (up to 5 decimal places, e.g. `"1.25000"`) into `Lunas`.
    pub fn parse_nim(input: &str) -> Result<Self, MoneyError> {
        parse_fixed(input, 5, LUNAS_PER_NIM, MAX_WHOLE_NIM).map(Self)
    }

    pub fn to_nim_f64(self) -> f64 {
        (self.0 as f64) / (LUNAS_PER_NIM as f64)
    }

    pub const fn is_positive(self) -> bool {
        self.0 > 0
    }

    pub fn checked_add(self, rhs: Self) -> Result<Self, MoneyError> {
        self.0
            .checked_add(rhs.0)
            .map(Self)
            .ok_or(MoneyError::Overflow)
    }

    pub fn checked_sub(self, rhs: Self) -> Result<Self, MoneyError> {
        self.0
            .checked_sub(rhs.0)
            .map(Self)
            .ok_or(MoneyError::Overflow)
    }

    /// Computes `floor(self * bps / 10_000)` using exact `i128` arithmetic.
    pub fn apply_bps_floor(self, bps: u32) -> Result<Self, MoneyError> {
        if self.0 < 0 {
            return Err(MoneyError::InvalidQuoteInputs);
        }
        let res = ((self.0 as i128) * (bps as i128)) / BPS_DENOMINATOR;
        i64::try_from(res).map(Self).map_err(|_| MoneyError::Overflow)
    }
}

impl fmt::Display for Lunas {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        format_fixed(f, self.0, LUNAS_PER_NIM, 5)
    }
}

impl Add for Lunas {
    type Output = Self;
    fn add(self, rhs: Self) -> Self::Output {
        Self(self.0.saturating_add(rhs.0))
    }
}

impl Sub for Lunas {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self::Output {
        Self(self.0.saturating_sub(rhs.0))
    }
}

/// Integer-Luna quote rounded strictly upward so floating-point precision can never
/// undercharge an accepted quote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NimQuote {
    pub product_usd: Micros,
    /// Oracle rate expressed in micro-USD per 1 NIM (e.g. $0.001500/NIM = 1500).
    pub oracle_usd_per_nim_micros: Micros,
    pub margin_bps: u32,
    pub required_lunas: Lunas,
}

/// Computes the exact integer [`Lunas`] required to cover `product_usd` with `margin_bps`,
/// given `oracle_usd_per_nim_micros` (micro-USD per 1 NIM). Always rounds UP (ceiling).
///
/// Exact formula:
/// `required_lunas = ceil( product_usd_micros * (10_000 + margin_bps) * 100_000 / (oracle_usd_per_nim_micros * 10_000) )`
/// Notice `1_000_000` (USD micros) cancels between numerator and denominator!
pub fn quote_nim(
    product_usd: Micros,
    oracle_usd_per_nim_micros: Micros,
    margin_bps: u32,
) -> Result<NimQuote, MoneyError> {
    if product_usd.0 <= 0 || oracle_usd_per_nim_micros.0 <= 0 {
        return Err(MoneyError::InvalidQuoteInputs);
    }
    if margin_bps > MAX_MARGIN_BPS {
        return Err(MoneyError::InvalidMargin);
    }

    let numerator = (product_usd.0 as i128)
        .checked_mul(BPS_DENOMINATOR + (margin_bps as i128))
        .and_then(|v| v.checked_mul(LUNAS_PER_NIM as i128))
        .ok_or(MoneyError::Overflow)?;
    let denominator = (oracle_usd_per_nim_micros.0 as i128)
        .checked_mul(BPS_DENOMINATOR)
        .ok_or(MoneyError::Overflow)?;

    let required = ceil_div_i128(numerator, denominator);
    let required_i64 = i64::try_from(required).map_err(|_| MoneyError::Overflow)?;

    Ok(NimQuote {
        product_usd,
        oracle_usd_per_nim_micros,
        margin_bps,
        required_lunas: Lunas(required_i64),
    })
}

/// Convenience helper that parses a decimal oracle USD/NIM rate string (up to 6 decimals)
/// and delegates to [`quote_nim`].
pub fn quote_nim_from_rate_str(
    product_usd: Micros,
    oracle_usd_per_nim: &str,
    margin_bps: u32,
) -> Result<NimQuote, MoneyError> {
    let rate = Micros::parse(oracle_usd_per_nim)?;
    quote_nim(product_usd, rate, margin_bps)
}

fn ceil_div_i128(num: i128, den: i128) -> i128 {
    debug_assert!(num >= 0 && den > 0);
    (num + den - 1) / den
}

fn parse_fixed(input: &str, scale: usize, unit: i64, max_whole: i64) -> Result<i64, MoneyError> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err(MoneyError::Empty);
    }

    let (neg, s) = match raw.as_bytes()[0] {
        b'+' => (false, &raw[1..]),
        b'-' => (true, &raw[1..]),
        _ => (false, raw),
    };
    if s.is_empty() {
        return Err(MoneyError::Malformed(input.to_string()));
    }

    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => {
            if f.contains('.') {
                return Err(MoneyError::Malformed(input.to_string()));
            }
            (if i.is_empty() { "0" } else { i }, f)
        }
        None => (s, ""),
    };

    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(MoneyError::Malformed(input.to_string()));
    }

    let trimmed_frac = if frac_part.len() > scale {
        let extra = &frac_part[scale..];
        if extra.bytes().any(|b| b != b'0') {
            return Err(MoneyError::TooManyDecimals(input.to_string(), scale));
        }
        &frac_part[..scale]
    } else {
        frac_part
    };

    let whole: i64 = int_part
        .parse()
        .map_err(|_| MoneyError::Overflow)?;
    if whole > max_whole {
        return Err(MoneyError::Overflow);
    }

    let frac: i64 = if trimmed_frac.is_empty() {
        0
    } else {
        let mut padded = String::with_capacity(scale);
        padded.push_str(trimmed_frac);
        for _ in trimmed_frac.len()..scale {
            padded.push('0');
        }
        padded
            .parse()
            .map_err(|_| MoneyError::Malformed(input.to_string()))?
    };

    let total = whole
        .checked_mul(unit)
        .and_then(|v| v.checked_add(frac))
        .ok_or(MoneyError::Overflow)?;

    Ok(if neg { -total } else { total })
}

fn format_fixed(f: &mut fmt::Formatter<'_>, val: i64, unit: i64, scale: usize) -> fmt::Result {
    let neg = val < 0;
    let abs = (val as i128).unsigned_abs();
    let u = unit as u128;
    let whole = abs / u;
    let frac = abs % u;
    if neg {
        write!(f, "-{whole}.{frac:0width$}", width = scale)
    } else {
        write!(f, "{whole}.{frac:0width$}", width = scale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_micros_exact() {
        assert_eq!(Micros::parse("12.50").unwrap(), Micros(12_500_000));
        assert_eq!(Micros::parse("12.50").unwrap().to_string(), "12.500000");
        assert_eq!(Micros::parse("-0.000001").unwrap(), Micros(-1));
        assert_eq!(Micros::parse("-0.000001").unwrap().to_string(), "-0.000001");
        assert_eq!(Micros::parse("3").unwrap(), Micros(3_000_000));
        assert_eq!(Micros::parse("1.50000000").unwrap(), Micros(1_500_000));
    }

    #[test]
    fn parse_micros_rejects_hostile_and_overflow_inputs() {
        assert!(Micros::parse("").is_err());
        assert!(Micros::parse("1.-2").is_err());
        assert!(Micros::parse(".-1").is_err());
        assert!(Micros::parse("0.0000001").is_err());
        assert!(Micros::parse("10000000000000").is_err());
    }

    #[test]
    fn cents_and_bps_no_float_drift() {
        let a = Cents::parse("0.10").unwrap().to_micros().unwrap();
        let b = Cents::parse("0.20").unwrap().to_micros().unwrap();
        let c = Cents::parse("0.30").unwrap().to_micros().unwrap();
        assert_eq!(a.checked_add(b).unwrap(), c);
        assert_eq!(c.to_cents_rounded(), Cents(30));

        // 1% of $100.00 = $1.00 exact
        let hundred = Micros::from_dollars(100).unwrap();
        assert_eq!(hundred.apply_bps_floor(100).unwrap(), Micros::from_dollars(1).unwrap());
    }

    #[test]
    fn quote_nim_rounds_upward_exact() {
        // $10.00 at $0.002000/NIM with 0 bps => 5000 NIM = 500_000_000 Lunas
        let q = quote_nim_from_rate_str(Micros::from_dollars(10).unwrap(), "0.002000", 0).unwrap();
        assert_eq!(q.required_lunas, Lunas(500_000_000));

        // $1.00 at $0.003000/NIM with 0 bps => 333.333333... NIM => ceil = 33_333_334 Lunas
        let q2 = quote_nim_from_rate_str(Micros::from_dollars(1).unwrap(), "0.003000", 0).unwrap();
        assert_eq!(q2.required_lunas, Lunas(33_333_334));

        // Margin > 5000 bps rejected
        assert!(quote_nim_from_rate_str(Micros::from_dollars(1).unwrap(), "0.003", 5001).is_err());
    }
}
