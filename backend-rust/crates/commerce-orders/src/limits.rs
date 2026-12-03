//! Atomic daily, monthly, and per-email spending limit guard with idempotency
//! keys and bounded batch sizes, using exact integer `Micros` (no float drift).

use std::collections::HashMap;
use std::sync::Mutex;

use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use thiserror::Error;

use crate::models::{
    CODE_DAILY_LIMIT, CODE_MONTHLY_LIMIT, DEFAULT_BATCH_MAX_ITEMS, DEFAULT_BATCH_MAX_UNITS_TOTAL,
    DailyLimitErrorResponse, EmailBudgetOrder, EmailBudgetView, Micros, MonthlyLimitErrorResponse,
};
use crate::quotes::validate_idempotency_key;

/// Supplier per-email Lightning ceiling period (`email_limit.go`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailLimitPeriod {
    PerOrder,
    Daily,
    Monthly,
}

impl EmailLimitPeriod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PerOrder => "per_order",
            Self::Daily => "daily",
            Self::Monthly => "monthly",
        }
    }
}

/// Maps a Cryptorefills problem code to its per-email Lightning ceiling period.
pub fn lightning_limit_period(code: &str) -> Option<EmailLimitPeriod> {
    match code.trim().to_ascii_uppercase().as_str() {
        "LIGHTNING_ORDER_LIMIT_EXCEEDED" => Some(EmailLimitPeriod::PerOrder),
        "LIGHTNING_DAILY_LIMIT_EXCEEDED" => Some(EmailLimitPeriod::Daily),
        "LIGHTNING_MONTHLY_LIMIT_EXCEEDED" => Some(EmailLimitPeriod::Monthly),
        _ => None,
    }
}

/// Configuration for `LimitGuard`. Zero values disable the corresponding ceiling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitConfig {
    /// Rolling 24-hour max order count per user (0 = unlimited).
    pub daily_order_limit: usize,
    /// Rolling 24-hour max spend in integer micro-USD per user (0 = unlimited).
    pub daily_spend_limit: Micros,
    /// UTC calendar-month max spend in integer micro-USD per user (0 = unlimited).
    pub monthly_spend_limit: Micros,
    /// Per-delivery-email single-order spend ceiling (0 = unlimited).
    pub email_per_order_limit: Micros,
    /// Per-delivery-email UTC calendar-day spend ceiling (0 = unlimited).
    pub email_daily_limit: Micros,
    /// Per-delivery-email UTC calendar-month spend ceiling (0 = unlimited).
    pub email_monthly_limit: Micros,
    /// Max distinct line items allowed in a single batch checkout (DoS guard).
    pub max_batch_items: usize,
    /// Max total delivered units allowed in a single batch checkout (DoS guard).
    pub max_batch_units: usize,
}

impl Default for LimitConfig {
    fn default() -> Self {
        Self {
            daily_order_limit: 5,
            daily_spend_limit: Micros::from_usd(500).unwrap_or(Micros::ZERO),
            monthly_spend_limit: Micros::from_usd(3000).unwrap_or(Micros::ZERO),
            email_per_order_limit: Micros::from_usd(100).unwrap_or(Micros::ZERO),
            email_daily_limit: Micros::from_usd(100).unwrap_or(Micros::ZERO),
            email_monthly_limit: Micros::from_usd(300).unwrap_or(Micros::ZERO),
            max_batch_items: DEFAULT_BATCH_MAX_ITEMS,
            max_batch_units: DEFAULT_BATCH_MAX_UNITS_TOTAL,
        }
    }
}

/// Input to an atomic `LimitGuard::check_and_reserve` call.
#[derive(Debug, Clone)]
pub struct LimitReservationRequest {
    pub quote_id: String,
    pub user_id: String,
    pub email: String,
    pub idempotency_key: String,
    pub request_fingerprint: String,
    pub amount: Micros,
    pub batch_items: usize,
    pub total_units: usize,
    pub is_test_mode: bool,
    pub subject: String,
    pub now: DateTime<Utc>,
}

/// Stored record for an active or settled spending-limit reservation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservationRecord {
    pub quote_id: String,
    pub user_id: String,
    pub email: String,
    pub idempotency_key: String,
    pub request_fingerprint: String,
    pub amount: Micros,
    pub is_test_mode: bool,
    pub created_at: DateTime<Utc>,
    /// True while this quote occupies the user's daily/monthly purchase budget.
    pub counts_against_user_budget: bool,
    /// True once the quote reached the supplier (supplier counts unpaid orders against email).
    pub counts_against_email_budget: bool,
    /// True once the checkout is terminally settled (delivered/refunded/expired without money).
    pub settled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitReservationOutcome {
    Reserved(ReservationRecord),
    IdempotentReplay(ReservationRecord),
}

#[derive(Debug, Error, Clone, PartialEq)]
pub enum LimitError {
    #[error("Idempotency-Key is required (16–128 printable characters); reuse it for retries")]
    InvalidIdempotencyKey,

    #[error("idempotency key belongs to a different request (quote_id={existing_quote_id})")]
    IdempotencyMismatch { existing_quote_id: String },

    #[error("a batch checkout is limited to {max} distinct items (got {count})")]
    BatchTooLarge { count: usize, max: usize },

    #[error("a batch checkout is limited to {max} units in total (got {total_units})")]
    BatchUnitsTooLarge { total_units: usize, max: usize },

    #[error("order amount must be strictly positive")]
    InvalidAmount,

    #[error("integer overflow while summing spending budget")]
    BudgetOverflow,

    #[error("daily order limit exceeded: {0:?}")]
    DailyOrderLimitExceeded(Box<DailyLimitErrorResponse>),

    #[error("daily spend limit exceeded: {0:?}")]
    DailySpendLimitExceeded(Box<DailyLimitErrorResponse>),

    #[error("monthly spend limit exceeded: {0:?}")]
    MonthlySpendLimitExceeded(Box<MonthlyLimitErrorResponse>),

    #[error("per-email order limit exceeded for {email}: attempted ${attempted}, limit ${limit}")]
    EmailPerOrderLimitExceeded {
        email: String,
        attempted: Micros,
        limit: Micros,
    },

    #[error("per-email daily limit exceeded for {email}")]
    EmailDailyLimitExceeded {
        email: String,
        used: Micros,
        attempted: Micros,
        limit: Micros,
        view: EmailBudgetView,
    },

    #[error("per-email monthly limit exceeded for {email}")]
    EmailMonthlyLimitExceeded {
        email: String,
        used: Micros,
        attempted: Micros,
        limit: Micros,
        view: EmailBudgetView,
    },
}

#[derive(Debug, Default)]
struct LimitState {
    /// Keyed by `(user_id, idempotency_key)` -> `quote_id`.
    idempotency: HashMap<(String, String), String>,
    /// Keyed by `quote_id`.
    records: HashMap<String, ReservationRecord>,
}

/// Thread-safe, atomic spending limit and batch-size guard.
///
/// All daily, monthly, per-email, and idempotency checks execute inside a
/// single critical section using integer `Micros` arithmetic (zero float drift).
pub struct LimitGuard {
    config: LimitConfig,
    state: Mutex<LimitState>,
}

impl LimitGuard {
    pub fn new(config: LimitConfig) -> Self {
        Self {
            config,
            state: Mutex::new(LimitState::default()),
        }
    }

    pub fn config(&self) -> &LimitConfig {
        &self.config
    }

    /// Atomically validates batch bounds, idempotency, daily limits (rolling 24h),
    /// monthly limits (UTC calendar month), and per-email limits (per-order, UTC day,
    /// UTC month), and records the reservation if all checks pass.
    pub fn check_and_reserve(
        &self,
        req: LimitReservationRequest,
    ) -> Result<LimitReservationOutcome, LimitError> {
        validate_idempotency_key(&req.idempotency_key)
            .map_err(|_| LimitError::InvalidIdempotencyKey)?;

        if req.batch_items > self.config.max_batch_items {
            return Err(LimitError::BatchTooLarge {
                count: req.batch_items,
                max: self.config.max_batch_items,
            });
        }
        if req.total_units > self.config.max_batch_units {
            return Err(LimitError::BatchUnitsTooLarge {
                total_units: req.total_units,
                max: self.config.max_batch_units,
            });
        }
        if !req.amount.is_positive() {
            return Err(LimitError::InvalidAmount);
        }

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let idem_key = (req.user_id.clone(), req.idempotency_key.clone());

        // 1) Idempotency check (runs before budget refusal so retries never double-charge).
        if let Some(existing_id) = guard.idempotency.get(&idem_key).cloned() {
            if let Some(existing) = guard.records.get(&existing_id) {
                if !existing.settled {
                    if existing.request_fingerprint != req.request_fingerprint {
                        return Err(LimitError::IdempotencyMismatch {
                            existing_quote_id: existing.quote_id.clone(),
                        });
                    }
                    return Ok(LimitReservationOutcome::IdempotentReplay(existing.clone()));
                }
                // Settled quote: key is free to be rebound to a new checkout (checkout_guard.go).
            }
        }

        // Test-mode quotes are exempt from spending budgets (matching Go `countsAgainstDailyBudget`).
        if !req.is_test_mode {
            let now = req.now;
            let day_since = now - Duration::hours(24);
            let month_start = utc_month_start(now);
            let email_day_start = utc_day_start(now);
            let normalized_email = req.email.trim().to_ascii_lowercase();

            // 2) Rolling 24h daily user budget check.
            let (daily_orders, daily_spend, oldest_daily) =
                compute_user_usage(&guard.records, &req.user_id, day_since)?;

            if self.config.daily_order_limit > 0 && daily_orders >= self.config.daily_order_limit {
                let err_resp = build_daily_limit_error(
                    &self.config,
                    daily_orders,
                    daily_spend,
                    oldest_daily,
                    req.amount,
                    &req.subject,
                    now,
                    true,
                );
                return Err(LimitError::DailyOrderLimitExceeded(Box::new(err_resp)));
            }

            if self.config.daily_spend_limit.is_positive() {
                let projected = daily_spend
                    .checked_add(req.amount)
                    .ok_or(LimitError::BudgetOverflow)?;
                if projected > self.config.daily_spend_limit {
                    let err_resp = build_daily_limit_error(
                        &self.config,
                        daily_orders,
                        daily_spend,
                        oldest_daily,
                        req.amount,
                        &req.subject,
                        now,
                        false,
                    );
                    return Err(LimitError::DailySpendLimitExceeded(Box::new(err_resp)));
                }
            }

            // 3) UTC calendar-month user spend limit check.
            if self.config.monthly_spend_limit.is_positive() {
                let (_, monthly_spend, _) =
                    compute_user_usage(&guard.records, &req.user_id, month_start)?;
                let projected = monthly_spend
                    .checked_add(req.amount)
                    .ok_or(LimitError::BudgetOverflow)?;
                if projected > self.config.monthly_spend_limit {
                    let err_resp = build_monthly_limit_error(
                        &self.config,
                        monthly_spend,
                        req.amount,
                        &req.subject,
                        now,
                    );
                    return Err(LimitError::MonthlySpendLimitExceeded(Box::new(err_resp)));
                }
            }

            // 4) Per-email spending limits (per-order, UTC calendar day, UTC calendar month).
            if !normalized_email.is_empty() {
                if self.config.email_per_order_limit.is_positive()
                    && req.amount > self.config.email_per_order_limit
                {
                    return Err(LimitError::EmailPerOrderLimitExceeded {
                        email: req.email.trim().to_string(),
                        attempted: req.amount,
                        limit: self.config.email_per_order_limit,
                    });
                }

                if self.config.email_daily_limit.is_positive() {
                    let (used_email_day, orders_day) = compute_email_usage(
                        &guard.records,
                        &normalized_email,
                        email_day_start,
                    )?;
                    let projected = used_email_day
                        .checked_add(req.amount)
                        .ok_or(LimitError::BudgetOverflow)?;
                    if projected > self.config.email_daily_limit {
                        let view = build_email_budget_view(
                            req.email.trim(),
                            EmailLimitPeriod::Daily,
                            orders_day,
                            used_email_day,
                        );
                        return Err(LimitError::EmailDailyLimitExceeded {
                            email: req.email.trim().to_string(),
                            used: used_email_day,
                            attempted: req.amount,
                            limit: self.config.email_daily_limit,
                            view,
                        });
                    }
                }

                if self.config.email_monthly_limit.is_positive() {
                    let (used_email_month, orders_month) = compute_email_usage(
                        &guard.records,
                        &normalized_email,
                        month_start,
                    )?;
                    let projected = used_email_month
                        .checked_add(req.amount)
                        .ok_or(LimitError::BudgetOverflow)?;
                    if projected > self.config.email_monthly_limit {
                        let view = build_email_budget_view(
                            req.email.trim(),
                            EmailLimitPeriod::Monthly,
                            orders_month,
                            used_email_month,
                        );
                        return Err(LimitError::EmailMonthlyLimitExceeded {
                            email: req.email.trim().to_string(),
                            used: used_email_month,
                            attempted: req.amount,
                            limit: self.config.email_monthly_limit,
                            view,
                        });
                    }
                }
            }
        }

        let record = ReservationRecord {
            quote_id: req.quote_id.clone(),
            user_id: req.user_id,
            email: req.email.trim().to_string(),
            idempotency_key: req.idempotency_key,
            request_fingerprint: req.request_fingerprint,
            amount: req.amount,
            is_test_mode: req.is_test_mode,
            created_at: req.now,
            counts_against_user_budget: !req.is_test_mode,
            counts_against_email_budget: !req.is_test_mode,
            settled: false,
        };
        guard.idempotency.insert(idem_key, record.quote_id.clone());
        guard.records.insert(record.quote_id.clone(), record.clone());
        Ok(LimitReservationOutcome::Reserved(record))
    }

    /// Releases a quote's user-budget slot (e.g. when a quote expires unpaid,
    /// fails, or is refunded). Note: supplier per-email accounting still counts
    /// orders that reached the supplier unless `release_email_budget` is also true.
    pub fn release_reservation(&self, quote_id: &str, release_email_budget: bool) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rec) = guard.records.get_mut(quote_id) {
            rec.counts_against_user_budget = false;
            if release_email_budget {
                rec.counts_against_email_budget = false;
            }
            rec.settled = true;
        }
    }

    /// Marks a reservation as terminally settled (delivered/completed) so the
    /// idempotency key can be reused for a fresh purchase of the same cart,
    /// while preserving the spend in the daily/monthly budget windows.
    pub fn mark_settled(&self, quote_id: &str) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rec) = guard.records.get_mut(quote_id) {
            rec.settled = true;
        }
    }

    /// Returns the buyer's rolling 24-hour `(order_count, spend_usd)` usage.
    pub fn daily_usage(&self, user_id: &str, now: DateTime<Utc>) -> (usize, Micros) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (count, spend, _) =
            compute_user_usage(&guard.records, user_id, now - Duration::hours(24))
                .unwrap_or((0, Micros::ZERO, None));
        (count, spend)
    }

    /// Returns the buyer's UTC calendar-month `(order_count, spend_usd)` usage.
    pub fn monthly_usage(&self, user_id: &str, now: DateTime<Utc>) -> (usize, Micros) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (count, spend, _) = compute_user_usage(&guard.records, user_id, utc_month_start(now))
            .unwrap_or((0, Micros::ZERO, None));
        (count, spend)
    }
}

pub fn utc_day_start(now: DateTime<Utc>) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0)
        .single()
        .unwrap_or(now)
}

pub fn utc_month_start(now: DateTime<Utc>) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
        .single()
        .unwrap_or(now)
}

pub fn next_utc_month_start(now: DateTime<Utc>) -> DateTime<Utc> {
    let (year, month) = if now.month() == 12 {
        (now.year() + 1, 1)
    } else {
        (now.year(), now.month() + 1)
    };
    Utc.with_ymd_and_hms(year, month, 1, 0, 0, 0)
        .single()
        .unwrap_or(now + Duration::days(31))
}

fn compute_user_usage(
    records: &HashMap<String, ReservationRecord>,
    user_id: &str,
    since: DateTime<Utc>,
) -> Result<(usize, Micros, Option<DateTime<Utc>>), LimitError> {
    let mut count = 0usize;
    let mut spend = Micros::ZERO;
    let mut oldest: Option<DateTime<Utc>> = None;

    for rec in records.values() {
        if rec.user_id != user_id
            || !rec.counts_against_user_budget
            || rec.is_test_mode
            || rec.created_at < since
        {
            continue;
        }
        count += 1;
        spend = spend
            .checked_add(rec.amount)
            .ok_or(LimitError::BudgetOverflow)?;
        oldest = Some(match oldest {
            Some(prev) if prev <= rec.created_at => prev,
            _ => rec.created_at,
        });
    }
    Ok((count, spend, oldest))
}

fn compute_email_usage(
    records: &HashMap<String, ReservationRecord>,
    normalized_email: &str,
    since: DateTime<Utc>,
) -> Result<(Micros, Vec<EmailBudgetOrder>), LimitError> {
    let mut spend = Micros::ZERO;
    let mut orders = Vec::new();

    for rec in records.values() {
        if !rec.counts_against_email_budget
            || rec.is_test_mode
            || rec.created_at < since
            || rec.email.trim().to_ascii_lowercase() != normalized_email
        {
            continue;
        }
        spend = spend
            .checked_add(rec.amount)
            .ok_or(LimitError::BudgetOverflow)?;
        orders.push(EmailBudgetOrder {
            quote_id: rec.quote_id.clone(),
            product_id: String::new(),
            country: String::new(),
            denomination: String::new(),
            product_value: 0.0,
            product_currency: String::new(),
            quantity: 1,
            status: if rec.settled {
                "settled".to_string()
            } else {
                "awaiting_payment".to_string()
            },
            created_at: rec.created_at,
            payment_expiry: None,
            total_usd: rec.amount.to_f64_usd(),
            pending: !rec.settled,
        });
    }
    orders.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    Ok((spend, orders))
}

fn build_email_budget_view(
    email: &str,
    period: EmailLimitPeriod,
    orders: Vec<EmailBudgetOrder>,
    counted_total: Micros,
) -> EmailBudgetView {
    let pending_count = orders.iter().filter(|o| o.pending).count();
    EmailBudgetView {
        email: email.to_string(),
        period: period.as_str().to_string(),
        orders,
        pending_count,
        counted_total_usd: counted_total.to_f64_usd(),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_daily_limit_error(
    cfg: &LimitConfig,
    used_orders: usize,
    used_spend: Micros,
    oldest_at: Option<DateTime<Utc>>,
    attempted: Micros,
    subject: &str,
    now: DateTime<Utc>,
    order_limit_hit: bool,
) -> DailyLimitErrorResponse {
    let remaining_usd = if cfg.daily_spend_limit.is_positive() {
        cfg.daily_spend_limit.saturating_sub(used_spend)
    } else {
        Micros::ZERO
    };
    let remaining_orders = if cfg.daily_order_limit > 0 {
        (cfg.daily_order_limit as i64 - used_orders as i64).max(0)
    } else {
        -1
    };
    let resets_at = oldest_at
        .map(|t| t + Duration::hours(24))
        .unwrap_or_else(|| now + Duration::hours(24));

    let ceiling = format!(
        "{} orders / ${} per 24h",
        cfg.daily_order_limit,
        cfg.daily_spend_limit.to_short_usd()
    );
    let subject = if subject.is_empty() { "price" } else { subject };
    let mut msg = if order_limit_hit {
        format!(
            "this order exceeds your daily purchase limit ({ceiling}) — all {} of today's purchases are used; wait for your oldest one to drop off",
            cfg.daily_order_limit
        )
    } else {
        format!(
            "this order exceeds your daily purchase limit ({ceiling}) — the {subject} is above what is left today (${}); try a smaller amount or wait for your oldest purchase to drop off",
            remaining_usd.to_short_usd()
        )
    };
    if resets_at > now {
        msg.push_str(&format!(" (about {} from now)", human_window(resets_at - now)));
    }
    msg.push_str(". Nothing was charged.");

    DailyLimitErrorResponse {
        error: msg.clone(),
        detail: msg,
        code: CODE_DAILY_LIMIT.to_string(),
        limit_reason: if order_limit_hit { "orders" } else { "spend" }.to_string(),
        attempted_usd: attempted.to_usd_string(),
        used_orders,
        max_orders: cfg.daily_order_limit,
        remaining_orders,
        used_usd: used_spend.to_usd_string(),
        max_usd: cfg.daily_spend_limit.to_f64_usd(),
        remaining_usd: remaining_usd.to_usd_string(),
        resets_at,
        server_now: now,
    }
}

fn build_monthly_limit_error(
    cfg: &LimitConfig,
    used_spend: Micros,
    attempted: Micros,
    subject: &str,
    now: DateTime<Utc>,
) -> MonthlyLimitErrorResponse {
    let remaining = cfg.monthly_spend_limit.saturating_sub(used_spend);
    let subject = if subject.is_empty() { "price" } else { subject };
    let msg = format!(
        "This order exceeds your monthly purchase limit (${} per UTC calendar month) — the {subject} is above what is left this month (${}). Choose an amount within both daily and monthly limits, or wait until the next month starts at 00:00 UTC. Nothing was charged.",
        cfg.monthly_spend_limit.to_short_usd(),
        remaining.to_short_usd()
    );

    MonthlyLimitErrorResponse {
        error: msg.clone(),
        detail: msg,
        code: CODE_MONTHLY_LIMIT.to_string(),
        limit_reason: "spend".to_string(),
        limit_period: "monthly".to_string(),
        attempted_usd: attempted.to_usd_string(),
        used_usd: used_spend.to_usd_string(),
        max_usd: cfg.monthly_spend_limit.to_f64_usd(),
        remaining_usd: remaining.to_usd_string(),
        max_orders: 0,
        remaining_orders: -1,
        resets_at: next_utc_month_start(now),
        server_now: now,
    }
}

/// Renders a duration like Go `humanWindow` (`"6h 12m"`, `"1d 2h"`, `"15m"`, `"under a minute"`).
pub fn human_window(d: Duration) -> String {
    let secs = d.num_seconds();
    if secs <= 0 {
        return "under a minute".to_string();
    }
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    if hours >= 24 {
        format!("{}d {}h", hours / 24, hours % 24)
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m")
    } else {
        "under a minute".to_string()
    }
}
