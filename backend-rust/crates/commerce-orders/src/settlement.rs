//! Settlement tracking primitives, supplier status mapping, adaptive poll
//! scheduling, priority capping, error classification, and global circuit
//! breaker (mirrors `internal/settlement/track.go` & `internal/cryptorefills/status.go`).

use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};

/// Maximum supplier order polls per tracker pass (`settlement.MaxPollsPerTick`).
pub const MAX_POLLS_PER_TICK: usize = 8;

/// Highest poll rank actively waited on by a human buyer (`livePollRank`).
pub const LIVE_POLL_RANK: u8 = 3;

/// Rolling window for the global supplier circuit breaker (60s).
pub const BREAKER_WINDOW_SECS: i64 = 60;
/// Transient failures within `BREAKER_WINDOW_SECS` that open the breaker.
pub const BREAKER_THRESHOLD: u32 = 8;
/// Initial breaker open duration (2 minutes).
pub const BREAKER_BASE_OPEN_SECS: i64 = 120;
/// Maximum breaker open duration (15 minutes).
pub const BREAKER_MAX_OPEN_SECS: i64 = 900;

/// Supplier-agnostic local quote statuses (`cryptorefills/status.go`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuoteStatus {
    OrderCreating,
    AwaitingPayment,
    PaymentStarted,
    PaymentReceived,
    Delivering,
    Fulfilled,
    Expired,
    Failed,
    ManualReview,
    Refunded,
}

impl QuoteStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OrderCreating => "order_creating",
            Self::AwaitingPayment => "awaiting_payment",
            Self::PaymentStarted => "payment_started",
            Self::PaymentReceived => "payment_received",
            Self::Delivering => "delivering",
            Self::Fulfilled => "fulfilled",
            Self::Expired => "expired",
            Self::Failed => "failed",
            Self::ManualReview => "manual_review",
            Self::Refunded => "refunded",
        }
    }
}

fn normalize_supplier_state(s: &str) -> String {
    s.trim()
        .chars()
        .filter(|c| !matches!(c, '_' | '-' | ' ' | '.'))
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Maps v5 CamelCase or v6 SCREAMING_SNAKE supplier status into `QuoteStatus`.
/// Unknown states fail visible as `QuoteStatus::ManualReview`.
pub fn map_supplier_status(supplier_status: &str) -> QuoteStatus {
    match normalize_supplier_state(supplier_status).as_str() {
        "created" | "waitingforpayment" | "waitingforpay" => QuoteStatus::AwaitingPayment,
        "paymentstarted" | "partialpaymentstarted" => QuoteStatus::PaymentStarted,
        "paymentreceived" | "paymentconfirmed" | "paymentcompleted" | "paid" => {
            QuoteStatus::PaymentReceived
        }
        "waitingfordelivery" | "inprogress" | "processing" => QuoteStatus::Delivering,
        "done" | "completed" | "complete" | "delivered" | "success" | "successful" => {
            QuoteStatus::Fulfilled
        }
        "expired" | "canceled" | "cancelled" => QuoteStatus::Expired,
        "paymentfailed" | "paymentsetupfailed" | "failed" => QuoteStatus::Failed,
        "refunded" => QuoteStatus::Refunded,
        "waitingformanualaction" | "waitingformanual" => QuoteStatus::ManualReview,
        _ => QuoteStatus::ManualReview,
    }
}

/// Returns true if the supplier status is terminal and will never change again.
pub fn is_supplier_terminal(supplier_status: &str) -> bool {
    matches!(
        normalize_supplier_state(supplier_status).as_str(),
        "done"
            | "completed"
            | "complete"
            | "delivered"
            | "expired"
            | "canceled"
            | "cancelled"
            | "paymentfailed"
            | "paymentsetupfailed"
            | "failed"
            | "refunded"
    )
}

/// Returns true if the supplier has observed money (PaymentStarted onward).
pub fn is_supplier_paid_or_beyond(supplier_status: &str) -> bool {
    matches!(
        normalize_supplier_state(supplier_status).as_str(),
        "paymentstarted"
            | "partialpaymentstarted"
            | "paymentreceived"
            | "paymentconfirmed"
            | "paymentcompleted"
            | "paid"
            | "waitingfordelivery"
            | "inprogress"
            | "processing"
            | "done"
            | "completed"
            | "complete"
            | "delivered"
            | "refunded"
    )
}

/// Adaptive polling interval matching `settlement/track.go:pollIntervalFor`.
pub const fn poll_interval_for(status: QuoteStatus, payment_observed: bool) -> Duration {
    match status {
        QuoteStatus::Delivering => Duration::from_secs(8),
        QuoteStatus::PaymentReceived
        | QuoteStatus::PaymentStarted
        | QuoteStatus::AwaitingPayment => Duration::from_secs(10),
        QuoteStatus::Expired | QuoteStatus::Failed => {
            if payment_observed {
                Duration::from_secs(60)
            } else {
                Duration::from_secs(6 * 3600)
            }
        }
        _ => Duration::from_secs(60),
    }
}

/// Priority rank for a tracker pass (lower = more urgent).
pub const fn poll_rank(status: QuoteStatus) -> u8 {
    match status {
        QuoteStatus::Delivering => 0,
        QuoteStatus::PaymentReceived => 1,
        QuoteStatus::PaymentStarted => 2,
        QuoteStatus::AwaitingPayment => 3,
        QuoteStatus::ManualReview => 4,
        _ => 5,
    }
}

/// Stably sorts due items by `poll_rank` and caps at `max_per_tick`,
/// ensuring live buyer states (`rank <= LIVE_POLL_RANK`) are never starved by
/// background reconciliation rows (`settlement/track.go:capPollPass`).
pub fn sort_and_cap_poll_pass<T>(
    mut due: Vec<T>,
    status_fn: impl Fn(&T) -> QuoteStatus,
    max_per_tick: usize,
) -> Vec<T> {
    due.sort_by_key(|item| poll_rank(status_fn(item)));
    if due.len() <= max_per_tick {
        return due;
    }
    let mut live = Vec::with_capacity(max_per_tick);
    let mut background = Vec::new();
    for item in due {
        if poll_rank(status_fn(&item)) <= LIVE_POLL_RANK {
            if live.len() < max_per_tick {
                live.push(item);
            }
        } else {
            background.push(item);
        }
    }
    for item in background {
        if live.len() >= max_per_tick {
            break;
        }
        live.push(item);
    }
    live
}

/// Exponential transient-error backoff matching `settlement/track.go:backoffSchedule`
/// (deterministic base duration: 30s, 90s, 4m30s, 13m30s, 30m cap).
pub const fn backoff_schedule(consecutive_errors: u32) -> Duration {
    match consecutive_errors {
        0 | 1 => Duration::from_secs(30),
        2 => Duration::from_secs(90),
        3 => Duration::from_secs(270),
        4 => Duration::from_secs(810),
        _ => Duration::from_secs(1800),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollErrorClass {
    Transient,
    Permanent,
    OrderNotFound,
}

/// Classifies a supplier HTTP error status (`settlement/track.go:classifyPollError`).
pub const fn classify_http_status(status: u16, is_edge: bool) -> PollErrorClass {
    if is_edge {
        return PollErrorClass::Transient;
    }
    match status {
        404 => PollErrorClass::OrderNotFound,
        400 | 401 | 403 | 422 => PollErrorClass::Permanent,
        _ => PollErrorClass::Transient,
    }
}

/// Global supplier circuit breaker matching `OrderTracker` in `settlement/track.go`.
#[derive(Debug, Clone, Default)]
pub struct CircuitBreaker {
    window_start: Option<DateTime<Utc>>,
    window_errors: u32,
    opened_at: Option<DateTime<Utc>>,
    reopens_at: Option<DateTime<Utc>>,
    streak: u32,
}

impl CircuitBreaker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `Some(reopens_at)` while the circuit breaker is open.
    pub fn open_until(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.reopens_at.filter(|&until| until > now)
    }

    /// Records a transient failure; returns `true` when this call trips the breaker open.
    pub fn note_transient_failure(&mut self, now: DateTime<Utc>) -> bool {
        let reset_window = match self.window_start {
            None => true,
            Some(start) => (now - start).num_seconds() > BREAKER_WINDOW_SECS,
        };
        if reset_window {
            self.window_start = Some(now);
            self.window_errors = 0;
        }
        self.window_errors += 1;
        if self.window_errors < BREAKER_THRESHOLD {
            return false;
        }
        if self.open_until(now).is_none() {
            let next_streak = self.streak.saturating_add(1);
            let shift = (next_streak - 1).min(10);
            let open_secs = (BREAKER_BASE_OPEN_SECS.saturating_mul(1i64 << shift))
                .min(BREAKER_MAX_OPEN_SECS);
            self.opened_at = Some(now);
            self.reopens_at = Some(now + ChronoDuration::seconds(open_secs));
            self.streak = next_streak;
            self.window_errors = 0;
            return true;
        }
        false
    }

    /// Resets the breaker streak after a successful supplier poll.
    pub fn note_success(&mut self) {
        self.streak = 0;
        self.window_errors = 0;
    }
}
