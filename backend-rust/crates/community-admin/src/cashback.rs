//! Tiered cashback calculation with integer bps/luna precision, leaderboard
//! ranking, and promo/cashback code validation with expiration & usage limits.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Protocol constant: 1 NIM = 100,000 Luna.
pub const LUNA_PER_NIM: u64 = 100_000;
/// Basis points denominator (10,000 bps = 100%).
pub const BPS_DENOMINATOR: u64 = 10_000;
/// Maximum allowed cashback rate in basis points (20%).
pub const MAX_CASHBACK_BPS: u32 = 2_000;
/// Default universal non-staker base rate (0 bps).
pub const DEFAULT_BASE_BPS: u32 = 0;
/// Default staker base rate (100 bps = 1%).
pub const DEFAULT_STAKER_BASE_BPS: u32 = 100;
/// Hard ceiling on staker ledger boost (1000 bps = 10%).
pub const MAX_BOOST_BPS: u32 = 1_000;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CashbackError {
    #[error("cashback code is invalid: {0}")]
    InvalidCode(String),
    #[error("cashback code {0:?} is invalid or expired")]
    CodeNotFound(String),
    #[error("cashback code {0:?} has expired")]
    CodeExpired(String),
    #[error("cashback code {0:?} has reached its redemption limit")]
    UsageLimitReached(String),
    #[error("you have already used cashback code {0:?}")]
    PerUserLimitReached(String),
    #[error("cashback code {0:?} has reached its total cashback budget")]
    BudgetExhausted(String),
    #[error("cashback bps {0} must be within 0..={MAX_CASHBACK_BPS}")]
    InvalidBps(u32),
    #[error("complete the quiz to unlock cashback code {0:?}")]
    QuizCodeLocked(String),
}

/// Source that determined a purchase's cashback rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CashbackSource {
    Base,
    Staker,
    Tiered,
    Ledger,
    Code,
}

/// Optional staking tier definition for tiered cashback schedules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CashbackTier {
    pub label: String,
    pub min_stake_luna: u64,
    pub bonus_bps: u32,
}

/// Full breakdown of a calculated cashback amount in integer bps and Luna.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CashbackCalculation {
    pub base_bps: u32,
    pub tier_bps: u32,
    pub boost_bps: u32,
    pub effective_bps: u32,
    pub source: CashbackSource,
    pub order_luna: u64,
    pub cashback_luna: u64,
}

/// Exact integer-precision cashback calculation in Luna using `u128` arithmetic
/// with half-up rounding (`(amount_luna * bps + 5_000) / 10_000`).
pub fn calculate_cashback_luna(order_luna: u64, bps: u32) -> u64 {
    if order_luna == 0 || bps == 0 {
        return 0;
    }
    let num = (order_luna as u128)
        .saturating_mul(bps as u128)
        .saturating_add((BPS_DENOMINATOR / 2) as u128);
    (num / (BPS_DENOMINATOR as u128)) as u64
}

/// Converts Luna to display NIM (`luna / 100_000.0`).
pub fn nim_from_luna(luna: u64) -> f64 {
    luna as f64 / LUNA_PER_NIM as f64
}

/// Converts a non-negative finite NIM amount to whole Luna (half-up).
pub fn luna_from_nim(nim: f64) -> u64 {
    if !nim.is_finite() || nim <= 0.0 {
        return 0;
    }
    (nim * LUNA_PER_NIM as f64).round() as u64
}

/// Resolves tiered + staker + ledger cashback rate and computes exact Luna payout.
///
/// Rules:
/// - Any positive stake earns `max(operator_base_bps, staker_base_bps)` as base.
/// - Highest qualifying tier (`stake_luna >= tier.min_stake_luna`) adds `tier.bonus_bps`.
/// - `ledger_boost_bps` is clamped to `max_boost_bps` (default `MAX_BOOST_BPS`).
/// - Total `effective_bps` is capped at `MAX_CASHBACK_BPS`.
pub fn calculate_tiered_cashback(
    order_luna: u64,
    stake_luna: u64,
    operator_base_bps: u32,
    staker_base_bps: u32,
    ledger_boost_bps: u32,
    tiers: &[CashbackTier],
    max_boost_bps: u32,
) -> CashbackCalculation {
    let staked = stake_luna > 0;
    let base_bps = if staked {
        operator_base_bps.max(staker_base_bps)
    } else {
        operator_base_bps
    };

    let tier_bps = tiers
        .iter()
        .filter(|t| stake_luna >= t.min_stake_luna)
        .map(|t| t.bonus_bps)
        .max()
        .unwrap_or(0);

    let boost_cap = max_boost_bps.min(MAX_BOOST_BPS);
    let boost_bps = ledger_boost_bps.min(boost_cap);

    let effective_bps = base_bps
        .saturating_add(tier_bps)
        .saturating_add(boost_bps)
        .min(MAX_CASHBACK_BPS);

    let source = if boost_bps > 0 {
        CashbackSource::Ledger
    } else if tier_bps > 0 {
        CashbackSource::Tiered
    } else if staked && staker_base_bps > operator_base_bps {
        CashbackSource::Staker
    } else {
        CashbackSource::Base
    };

    let cashback_luna = calculate_cashback_luna(order_luna, effective_bps);
    CashbackCalculation {
        base_bps,
        tier_bps,
        boost_bps,
        effective_bps,
        source,
        order_luna,
        cashback_luna,
    }
}

/// Leaderboard aggregation bucket (`all`, `week:YYYYWww`, `month:YYYY-MM`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaderboardBucket {
    All,
    Week(String),
    Month(String),
}

/// Single entry on the public cashback leaderboard.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeaderboardEntry {
    pub rank: usize,
    pub user_id: String,
    pub display_address: String,
    pub total_luna: u64,
    pub total_nim: f64,
    pub order_count: u64,
    pub boosted_count: u64,
}

/// Deterministically ranks cashback leaderboard entries by `total_luna DESC`,
/// `order_count DESC`, and `user_id ASC`, assigning 1-based ranks and truncating
/// to `limit`.
pub fn rank_leaderboard(mut entries: Vec<LeaderboardEntry>, limit: usize) -> Vec<LeaderboardEntry> {
    entries.sort_by(|a, b| {
        b.total_luna
            .cmp(&a.total_luna)
            .then_with(|| b.order_count.cmp(&a.order_count))
            .then_with(|| a.user_id.cmp(&b.user_id))
    });
    entries.truncate(limit);
    for (idx, entry) in entries.iter_mut().enumerate() {
        entry.rank = idx + 1;
        entry.total_nim = nim_from_luna(entry.total_luna);
    }
    entries
}

/// Promo / cashback code rule configured by the operator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CashbackCodeRule {
    pub code: String,
    pub cashback_bps: u32,
    /// Optional cap on the USD cents of an order eligible for the promo rate (0 = uncapped).
    pub max_order_usd_cents: u64,
    /// Optional global redemption limit (0 = unlimited).
    pub max_uses_total: u64,
    /// Optional per-user redemption limit (0 = unlimited).
    pub max_uses_per_user: u64,
    /// Optional total cashback USD cents budget (0 = unlimited).
    pub max_total_cashback_usd_cents: u64,
    /// Optional UTC expiration timestamp.
    pub expires_at: Option<DateTime<Utc>>,
    /// Whether this promo replaces loyalty/staker cashback on the order.
    pub exclusive: bool,
}

/// Observed redemption usage for a cashback code.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeUsageSnapshot {
    pub total_uses: u64,
    pub user_uses: u64,
    pub paid_usd_cents: u64,
}

/// Result of validating a promo/cashback code against an order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeValidationResult {
    pub code: String,
    pub cashback_bps: u32,
    pub exclusive: bool,
    pub promo_cap_usd_cents: u64,
    pub remainder_usd_cents: u64,
    pub partial_cap: bool,
    pub uses_left: Option<u64>,
}

/// Normalizes a buyer-entered cashback code (trimmed uppercase).
pub fn normalize_code(raw: &str) -> String {
    raw.trim().to_ascii_uppercase()
}

/// Validates cashback code syntax: 2..=40 characters from `[A-Z0-9_-]`.
pub fn validate_code_format(raw: &str) -> Result<String, CashbackError> {
    let code = normalize_code(raw);
    if code.is_empty() {
        return Err(CashbackError::InvalidCode("enter a cashback code".into()));
    }
    if !(2..=40).contains(&code.len()) {
        return Err(CashbackError::InvalidCode(
            "cashback codes must be 2-40 characters".into(),
        ));
    }
    if !code
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return Err(CashbackError::InvalidCode(
            "cashback codes may only contain letters, digits, dashes and underscores".into(),
        ));
    }
    Ok(code)
}

/// Validates a promo/cashback code rule against expiration, total/per-user usage
/// limits, total budget cap, and per-order cap.
pub fn validate_promo_code(
    rule: &CashbackCodeRule,
    usage: &CodeUsageSnapshot,
    order_usd_cents: u64,
    now: DateTime<Utc>,
) -> Result<CodeValidationResult, CashbackError> {
    let code = validate_code_format(&rule.code)?;
    if rule.cashback_bps == 0 || rule.cashback_bps > MAX_CASHBACK_BPS {
        return Err(CashbackError::InvalidBps(rule.cashback_bps));
    }
    if let Some(exp) = rule.expires_at {
        if now > exp {
            return Err(CashbackError::CodeExpired(code));
        }
    }
    let uses_left = if rule.max_uses_total > 0 {
        let rem = rule.max_uses_total.saturating_sub(usage.total_uses);
        if rem == 0 {
            return Err(CashbackError::UsageLimitReached(code));
        }
        Some(rem)
    } else {
        None
    };
    if rule.max_uses_per_user > 0 && usage.user_uses >= rule.max_uses_per_user {
        return Err(CashbackError::PerUserLimitReached(code));
    }
    if rule.max_total_cashback_usd_cents > 0
        && usage.paid_usd_cents >= rule.max_total_cashback_usd_cents
    {
        return Err(CashbackError::BudgetExhausted(code));
    }

    let (promo_cap_usd_cents, partial_cap) =
        if rule.max_order_usd_cents > 0 && order_usd_cents > rule.max_order_usd_cents {
            (rule.max_order_usd_cents, true)
        } else {
            (order_usd_cents, false)
        };
    let remainder_usd_cents = order_usd_cents.saturating_sub(promo_cap_usd_cents);

    Ok(CodeValidationResult {
        code,
        cashback_bps: rule.cashback_bps,
        exclusive: rule.exclusive,
        promo_cap_usd_cents,
        remainder_usd_cents,
        partial_cap,
        uses_left,
    })
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;

    #[test]
    fn integer_luna_precision_and_rounding() {
        // 100 NIM = 10_000_000 Luna at 250 bps (2.5%) = 250_000 Luna (2.5 NIM).
        assert_eq!(calculate_cashback_luna(10_000_000, 250), 250_000);
        // Half-up rounding: 50 Luna * 100 bps / 10_000 = 0.5 -> 1 Luna.
        assert_eq!(calculate_cashback_luna(50, 100), 1);
        // Zero inputs return 0.
        assert_eq!(calculate_cashback_luna(0, 500), 0);
        assert_eq!(calculate_cashback_luna(10_000, 0), 0);
    }

    #[test]
    fn tiered_cashback_respects_caps() {
        let tiers = vec![
            CashbackTier {
                label: "Bronze".into(),
                min_stake_luna: 1_000 * LUNA_PER_NIM,
                bonus_bps: 50,
            },
            CashbackTier {
                label: "Gold".into(),
                min_stake_luna: 10_000 * LUNA_PER_NIM,
                bonus_bps: 200,
            },
        ];
        let calc = calculate_tiered_cashback(
            5_000_000, // 50 NIM
            12_000 * LUNA_PER_NIM,
            0,
            100,
            1_500, // exceeds MAX_BOOST_BPS (1000) -> clamped to 1000
            &tiers,
            MAX_BOOST_BPS,
        );
        assert_eq!(calc.base_bps, 100);
        assert_eq!(calc.tier_bps, 200);
        assert_eq!(calc.boost_bps, 1_000);
        assert_eq!(calc.effective_bps, 1_300);
        assert_eq!(calc.cashback_luna, 650_000);
        assert_eq!(calc.source, CashbackSource::Ledger);
    }

    #[test]
    fn leaderboard_deterministic_ranking() {
        let entries = vec![
            LeaderboardEntry {
                rank: 0,
                user_id: "u2".into(),
                display_address: "NQ02".into(),
                total_luna: 500_000,
                total_nim: 0.0,
                order_count: 3,
                boosted_count: 1,
            },
            LeaderboardEntry {
                rank: 0,
                user_id: "u1".into(),
                display_address: "NQ01".into(),
                total_luna: 500_000,
                total_nim: 0.0,
                order_count: 5,
                boosted_count: 2,
            },
            LeaderboardEntry {
                rank: 0,
                user_id: "u3".into(),
                display_address: "NQ03".into(),
                total_luna: 900_000,
                total_nim: 0.0,
                order_count: 1,
                boosted_count: 0,
            },
        ];
        let ranked = rank_leaderboard(entries, 2);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].user_id, "u3");
        assert_eq!(ranked[0].rank, 1);
        assert_eq!(ranked[1].user_id, "u1");
        assert_eq!(ranked[1].rank, 2);
    }

    #[test]
    fn promo_code_expiration_and_usage_limits() {
        let now = Utc::now();
        let rule = CashbackCodeRule {
            code: "nim10".into(),
            cashback_bps: 1_000,
            max_order_usd_cents: 5_000,
            max_uses_total: 10,
            max_uses_per_user: 1,
            max_total_cashback_usd_cents: 50_000,
            expires_at: Some(now + Duration::hours(1)),
            exclusive: true,
        };
        let usage = CodeUsageSnapshot {
            total_uses: 3,
            user_uses: 0,
            paid_usd_cents: 1_000,
        };
        let ok = validate_promo_code(&rule, &usage, 8_000, now).unwrap();
        assert_eq!(ok.code, "NIM10");
        assert_eq!(ok.uses_left, Some(7));
        assert!(ok.partial_cap);
        assert_eq!(ok.promo_cap_usd_cents, 5_000);
        assert_eq!(ok.remainder_usd_cents, 3_000);

        // Expired code fails.
        assert_eq!(
            validate_promo_code(&rule, &usage, 1_000, now + Duration::hours(2)).unwrap_err(),
            CashbackError::CodeExpired("NIM10".into())
        );
        // Per-user limit reached fails.
        let used_by_user = CodeUsageSnapshot {
            total_uses: 3,
            user_uses: 1,
            paid_usd_cents: 1_000,
        };
        assert_eq!(
            validate_promo_code(&rule, &used_by_user, 1_000, now).unwrap_err(),
            CashbackError::PerUserLimitReached("NIM10".into())
        );
        // Global limit reached fails.
        let exhausted = CodeUsageSnapshot {
            total_uses: 10,
            user_uses: 0,
            paid_usd_cents: 1_000,
        };
        assert_eq!(
            validate_promo_code(&rule, &exhausted, 1_000, now).unwrap_err(),
            CashbackError::UsageLimitReached("NIM10".into())
        );
    }
}
