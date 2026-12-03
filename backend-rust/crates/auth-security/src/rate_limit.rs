//! Lock-free `DashMap` tiered token-bucket rate limiter with bounded entry eviction.
//!
//! Covers all `nimiqshop` request-cost tiers (`login`, `checkout`, `refresh`, `write`,
//! `pool`, `support`, `webhook`, `presence`, plus `promo`, `admin_login`, `admin`) and
//! supports both per-IP and dual per-account + shared-IP budgets (CGNAT-friendly while
//! still blocking wallet-rotation floods).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use dashmap::DashMap;

/// Default maximum total buckets across all tiers before bounded eviction triggers.
pub const DEFAULT_MAX_BUCKETS: usize = 200_000;

/// Default idle duration after which untouched buckets are eligible for sweeping.
pub const DEFAULT_MAX_IDLE: Duration = Duration::from_secs(30 * 60);

/// Named request-cost tiers mirroring `internal/httpx/tiers.go` and `cmd/server/main.go`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RateLimitTier {
    Login,
    Checkout,
    Refresh,
    Write,
    Pool,
    Support,
    Webhook,
    Presence,
    Promo,
    AdminLogin,
    Admin,
    Custom(&'static str),
}

impl RateLimitTier {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::Checkout => "checkout",
            Self::Refresh => "refresh",
            Self::Write => "write",
            Self::Pool => "pool",
            Self::Support => "support",
            Self::Webhook => "webhook",
            Self::Presence => "presence",
            Self::Promo => "promo",
            Self::AdminLogin => "admin-login",
            Self::Admin => "admin",
            Self::Custom(name) => name,
        }
    }

    /// Returns the production default [`TierConfig`] for this tier.
    pub const fn default_config(&self) -> TierConfig {
        match self {
            Self::Login => TierConfig::new(Self::Login, 20, 8, 30),
            Self::Checkout => TierConfig::new(Self::Checkout, 12, 4, 20),
            Self::Refresh => TierConfig::new(Self::Refresh, 30, 10, 15),
            Self::Write => TierConfig::new(Self::Write, 60, 20, 30),
            Self::Pool => TierConfig::new(Self::Pool, 20, 6, 20),
            Self::Support => TierConfig::new(Self::Support, 12, 4, 60),
            Self::Webhook => TierConfig::new(Self::Webhook, 120, 20, 60),
            Self::Presence => TierConfig::new(Self::Presence, 60, 20, 30),
            Self::Promo => TierConfig::new(Self::Promo, 30, 10, 60),
            Self::AdminLogin => TierConfig::new(Self::AdminLogin, 10, 5, 60),
            Self::Admin => TierConfig::new(Self::Admin, 600, 200, 10),
            Self::Custom(name) => TierConfig::new(Self::Custom(name), 60, 20, 60),
        }
    }
}

/// Token-bucket budget parameters for a single tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TierConfig {
    pub tier: RateLimitTier,
    /// Sustained refill rate in requests per minute.
    pub per_minute: u32,
    /// Maximum burst capacity.
    pub burst: u32,
    /// Upper-bound `Retry-After` hint in seconds when limited.
    pub retry_after_secs: u64,
}

impl TierConfig {
    pub const fn new(
        tier: RateLimitTier,
        per_minute: u32,
        burst: u32,
        retry_after_secs: u64,
    ) -> Self {
        Self {
            tier,
            per_minute,
            burst,
            retry_after_secs,
        }
    }
}

/// Outcome of a rate-limit check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitDecision {
    Allowed {
        /// Whole tokens remaining in the bucket after this request.
        remaining: u32,
    },
    Limited {
        /// Tier that rejected the request.
        tier: &'static str,
        /// Recommended `Retry-After` delay in seconds.
        retry_after_secs: u64,
    },
}

impl RateLimitDecision {
    pub const fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed { .. })
    }
}

/// Global memory-bounding configuration for [`TieredRateLimiter`].
#[derive(Debug, Clone, Copy)]
pub struct RateLimiterConfig {
    /// Hard upper bound on tracked `(tier, key)` buckets.
    pub max_entries: usize,
    /// Buckets untouched longer than `max_idle` are evicted during sweeps.
    pub max_idle: Duration,
    /// Number of oldest entries to evict when still at capacity after an idle sweep.
    pub eviction_batch: usize,
}

impl Default for RateLimiterConfig {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_BUCKETS,
            max_idle: DEFAULT_MAX_IDLE,
            eviction_batch: 64,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct TokenBucket {
    tokens: f64,
    last_seen: Instant,
}

/// Lock-free `DashMap` tiered token-bucket rate limiter with bounded memory usage.
#[derive(Debug)]
pub struct TieredRateLimiter {
    buckets: DashMap<(RateLimitTier, String), TokenBucket>,
    config: RateLimiterConfig,
    rejected_total: AtomicU64,
}

impl Default for TieredRateLimiter {
    fn default() -> Self {
        Self::new(RateLimiterConfig::default())
    }
}

impl TieredRateLimiter {
    /// Creates a new `TieredRateLimiter` with the specified capacity and idle sweep bounds.
    pub fn new(mut config: RateLimiterConfig) -> Self {
        config.max_entries = config.max_entries.max(1);
        config.eviction_batch = config.eviction_batch.max(1);
        Self {
            buckets: DashMap::new(),
            config,
            rejected_total: AtomicU64::new(0),
        }
    }

    /// Checks and consumes 1 token for `(tier, key)` using the tier's default [`TierConfig`].
    pub fn check_tier(&self, tier: RateLimitTier, key: &str) -> RateLimitDecision {
        let cfg = tier.default_config();
        self.check(&cfg, key)
    }

    /// Checks and consumes 1 token for `(tier_cfg.tier, key)` at the current instant.
    pub fn check(&self, tier_cfg: &TierConfig, key: &str) -> RateLimitDecision {
        self.check_at(tier_cfg, key, Instant::now())
    }

    /// Checks a request with an optional authenticated `subject` (e.g. user ID) and client `ip`.
    ///
    /// - When `subject` is `Some(uid)`, budgets per account (`u:<uid>`) so shoppers behind
    ///   shared CGNAT IPs don't starve each other, and optionally enforces a looser aggregate
    ///   IP ceiling (`shared_ip_cfg`) to stop wallet-rotation floods.
    /// - When `subject` is `None`, budgets directly on `ip:<ip>`.
    pub fn check_subject_with_shared_ip(
        &self,
        tier_cfg: &TierConfig,
        subject: Option<&str>,
        ip: &str,
        shared_ip_cfg: Option<&TierConfig>,
    ) -> RateLimitDecision {
        let clean_ip = if ip.is_empty() { "?" } else { ip };
        let clean_subject = subject.filter(|s| !s.is_empty());

        let primary_key = match clean_subject {
            Some(uid) => format!("u:{uid}"),
            None => format!("ip:{clean_ip}"),
        };

        let decision = self.check(tier_cfg, &primary_key);
        if !decision.is_allowed() {
            return decision;
        }

        if clean_subject.is_some() {
            if let Some(shared) = shared_ip_cfg {
                let ip_key = format!("ip:{clean_ip}");
                let shared_decision = self.check(shared, &ip_key);
                if !shared_decision.is_allowed() {
                    return shared_decision;
                }
            }
        }

        decision
    }

    /// Deterministic check helper accepting an explicit `now: Instant` (useful for tests).
    pub fn check_at(&self, tier_cfg: &TierConfig, key: &str, now: Instant) -> RateLimitDecision {
        let normalized_key = if key.is_empty() { "?" } else { key };
        let map_key = (tier_cfg.tier, normalized_key.to_owned());

        let rate_per_sec = (tier_cfg.per_minute.max(1) as f64) / 60.0;
        let burst = (tier_cfg.burst.max(1)) as f64;
        let max_retry = tier_cfg.retry_after_secs.max(1);

        // Enforce bounded capacity before inserting a brand-new key.
        if !self.buckets.contains_key(&map_key) && self.buckets.len() >= self.config.max_entries {
            self.evict_for_capacity(now);
        }

        let mut entry = self.buckets.entry(map_key).or_insert(TokenBucket {
            tokens: burst,
            last_seen: now,
        });

        let bucket = entry.value_mut();
        let elapsed = now.saturating_duration_since(bucket.last_seen).as_secs_f64();
        if elapsed > 0.0 {
            bucket.tokens = (bucket.tokens + elapsed * rate_per_sec).min(burst);
        }
        bucket.last_seen = now;

        if bucket.tokens < 1.0 {
            let wait = ((1.0 - bucket.tokens) / rate_per_sec).ceil().max(1.0) as u64;
            let retry_after_secs = wait.min(max_retry).max(1);
            drop(entry);
            self.rejected_total.fetch_add(1, Ordering::Relaxed);
            return RateLimitDecision::Limited {
                tier: tier_cfg.tier.as_str(),
                retry_after_secs,
            };
        }

        bucket.tokens -= 1.0;
        let remaining = bucket.tokens.floor().max(0.0) as u32;
        RateLimitDecision::Allowed { remaining }
    }

    /// Sweeps all idle buckets older than `config.max_idle` and returns the number removed.
    pub fn sweep_idle(&self) -> usize {
        self.sweep_idle_at(Instant::now())
    }

    fn sweep_idle_at(&self, now: Instant) -> usize {
        let max_idle = self.config.max_idle;
        let before = self.buckets.len();
        self.buckets
            .retain(|_, b| now.saturating_duration_since(b.last_seen) <= max_idle);
        before.saturating_sub(self.buckets.len())
    }

    /// Evicts idle entries first; if still at or above `max_entries`, evicts a batch
    /// of the longest-idle buckets so memory stays strictly bounded without rejecting new IPs.
    fn evict_for_capacity(&self, now: Instant) {
        let _ = self.sweep_idle_at(now);
        if self.buckets.len() < self.config.max_entries {
            return;
        }

        let target_evict = self
            .buckets
            .len()
            .saturating_sub(self.config.max_entries)
            .saturating_add(self.config.eviction_batch)
            .min(self.buckets.len());

        // Collect a bounded sample of (key, last_seen) to find oldest entries without holding locks.
        let mut candidates: Vec<((RateLimitTier, String), Instant)> = self
            .buckets
            .iter()
            .take(target_evict.saturating_mul(8).max(256))
            .map(|e| (e.key().clone(), e.value().last_seen))
            .collect();

        candidates.sort_by_key(|(_, seen)| *seen);
        for (k, _) in candidates.into_iter().take(target_evict) {
            self.buckets.remove(&k);
        }
    }

    /// Returns the number of tracked buckets currently in memory.
    pub fn len(&self) -> usize {
        self.buckets.len()
    }

    /// Returns `true` if no buckets are currently tracked.
    pub fn is_empty(&self) -> bool {
        self.buckets.is_empty()
    }

    /// Returns the cumulative number of rate-limited requests across all tiers.
    pub fn rejected_total(&self) -> u64 {
        self.rejected_total.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_burst_and_refills_over_time() {
        let limiter = TieredRateLimiter::default();
        let cfg = TierConfig::new(RateLimitTier::Checkout, 12, 4, 20);
        let t0 = Instant::now();

        for i in 0..4 {
            let d = limiter.check_at(&cfg, "ip:198.51.100.1", t0);
            assert_eq!(d, RateLimitDecision::Allowed { remaining: 3 - i });
        }

        // 5th immediate request is rejected.
        let limited = limiter.check_at(&cfg, "ip:198.51.100.1", t0);
        assert!(matches!(
            limited,
            RateLimitDecision::Limited {
                tier: "checkout",
                retry_after_secs: 5
            }
        ));
        assert_eq!(limiter.rejected_total(), 1);

        // After 5 seconds (12/min = 0.2/sec -> 1 token), 1 request is allowed again.
        let t1 = t0 + Duration::from_secs(5);
        assert!(limiter.check_at(&cfg, "ip:198.51.100.1", t1).is_allowed());
    }

    #[test]
    fn tiers_are_independent_for_same_ip() {
        let limiter = TieredRateLimiter::default();
        let login = RateLimitTier::Login.default_config();
        let checkout = RateLimitTier::Checkout.default_config();

        for _ in 0..checkout.burst {
            assert!(limiter.check(&checkout, "198.51.100.9").is_allowed());
        }
        assert!(!limiter.check(&checkout, "198.51.100.9").is_allowed());
        // Login tier for same IP is still untouched.
        assert!(limiter.check(&login, "198.51.100.9").is_allowed());
    }

    #[test]
    fn bounded_eviction_keeps_memory_capped_under_15k_ips() {
        let limiter = TieredRateLimiter::new(RateLimiterConfig {
            max_entries: 1_000,
            max_idle: Duration::from_secs(30 * 60),
            eviction_batch: 64,
        });

        for i in 0..15_000u32 {
            let ip = format!("10.{}.{}.{}", (i >> 16) & 0xff, (i >> 8) & 0xff, i & 0xff);
            let d = limiter.check_tier(RateLimitTier::Presence, &ip);
            assert!(d.is_allowed(), "new IP {ip} should not be self-DoSed");
        }
        assert!(
            limiter.len() <= 1_000,
            "bucket count {} exceeded max_entries 1000",
            limiter.len()
        );
    }

    #[test]
    fn dual_subject_and_shared_ip_ceiling_blocks_wallet_rotation() {
        let limiter = TieredRateLimiter::default();
        let per_user = TierConfig::new(RateLimitTier::Checkout, 12, 2, 20);
        let shared_ip = TierConfig::new(RateLimitTier::Custom("checkout-ip"), 12, 3, 20);

        // 3 different user accounts from the same IP consume the shared ceiling of 3.
        assert!(limiter
            .check_subject_with_shared_ip(&per_user, Some("u1"), "203.0.113.5", Some(&shared_ip))
            .is_allowed());
        assert!(limiter
            .check_subject_with_shared_ip(&per_user, Some("u2"), "203.0.113.5", Some(&shared_ip))
            .is_allowed());
        assert!(limiter
            .check_subject_with_shared_ip(&per_user, Some("u3"), "203.0.113.5", Some(&shared_ip))
            .is_allowed());

        // 4th rotated wallet from the same IP hits the shared IP ceiling.
        let decision = limiter.check_subject_with_shared_ip(
            &per_user,
            Some("u4"),
            "203.0.113.5",
            Some(&shared_ip),
        );
        assert!(matches!(
            decision,
            RateLimitDecision::Limited {
                tier: "checkout-ip",
                ..
            }
        ));
    }
}
