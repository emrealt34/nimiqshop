//! Lock-free `DashMap` active-visitor presence tracker with TTL sweep and
//! bounded max capacity (zero memory leak under 10k+ visitors), plus a bounded
//! per-user presence-note write throttler.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use dashmap::DashMap;

/// Default visitor activity window (90 seconds), matching Go `presence.Window`.
pub const DEFAULT_PRESENCE_TTL_SECS: u64 = 90;
/// Default minimum interval between periodic TTL sweeps (10 seconds).
pub const DEFAULT_SWEEP_INTERVAL_SECS: u64 = 10;
/// Default hard cap on tracked visitor entries to guarantee bounded memory.
pub const DEFAULT_MAX_CAPACITY: usize = 50_000;

/// Configuration for [`PresenceTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresenceConfig {
    pub ttl: Duration,
    pub max_capacity: usize,
    pub sweep_interval: Duration,
}

impl Default for PresenceConfig {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(DEFAULT_PRESENCE_TTL_SECS),
            max_capacity: DEFAULT_MAX_CAPACITY,
            sweep_interval: Duration::from_secs(DEFAULT_SWEEP_INTERVAL_SECS),
        }
    }
}

/// Lock-free, sharded, bounded-capacity active-visitor presence tracker.
///
/// Backed by [`DashMap`] so concurrent heartbeats scale across CPU cores without
/// a global mutex. When `max_capacity` is reached, expired entries are swept
/// first; if the map is still full, the oldest entries are evicted so memory
/// stays strictly bounded under 10k+ or 100k+ unique visitors.
#[derive(Debug)]
pub struct PresenceTracker {
    visitors: DashMap<String, Instant>,
    ttl: Duration,
    max_capacity: usize,
    sweep_interval: Duration,
    epoch: Instant,
    last_sweep_ms: AtomicU64,
}

impl PresenceTracker {
    /// Creates a new tracker with default settings (90s TTL, 50k max capacity, 10s sweep).
    pub fn new() -> Self {
        Self::with_config(PresenceConfig::default())
    }

    /// Creates a new tracker with custom [`PresenceConfig`].
    pub fn with_config(cfg: PresenceConfig) -> Self {
        let max_capacity = cfg.max_capacity.max(1);
        Self {
            visitors: DashMap::new(),
            ttl: cfg.ttl,
            max_capacity,
            sweep_interval: cfg.sweep_interval,
            epoch: Instant::now(),
            last_sweep_ms: AtomicU64::new(0),
        }
    }

    /// Registers a visitor heartbeat at the current instant.
    pub fn ping(&self, visitor_id: &str) {
        self.ping_at(visitor_id, Instant::now());
    }

    /// Registers a visitor heartbeat at an explicit `Instant` (deterministic for tests).
    pub fn ping_at(&self, visitor_id: &str, now: Instant) {
        let id = visitor_id.trim();
        if id.is_empty() {
            return;
        }

        // Fast path: updating an already-tracked visitor never grows memory.
        if let Some(mut entry) = self.visitors.get_mut(id) {
            *entry = now;
            self.maybe_periodic_sweep(now);
            return;
        }

        // Enforce bounded capacity before inserting a new visitor.
        if self.visitors.len() >= self.max_capacity {
            self.sweep_expired_at(now);
            if self.visitors.len() >= self.max_capacity {
                let batch = (self.max_capacity / 10).max(1);
                self.evict_oldest_to_fit(batch);
            }
        } else {
            self.maybe_periodic_sweep(now);
        }

        self.visitors.insert(id.to_string(), now);
    }

    /// Returns the number of distinct visitors active within `ttl` as of now.
    pub fn active_count(&self) -> usize {
        self.active_count_at(Instant::now())
    }

    /// Returns the number of distinct visitors active within `ttl` as of `now`.
    pub fn active_count_at(&self, now: Instant) -> usize {
        self.maybe_periodic_sweep(now);
        let cutoff = now.checked_sub(self.ttl);
        self.visitors
            .iter()
            .filter(|entry| match cutoff {
                Some(c) => *entry.value() >= c,
                None => true,
            })
            .count()
    }

    /// Returns whether `visitor_id` is currently active within `ttl`.
    pub fn is_active(&self, visitor_id: &str) -> bool {
        self.is_active_at(visitor_id, Instant::now())
    }

    /// Returns whether `visitor_id` is active within `ttl` as of `now`.
    pub fn is_active_at(&self, visitor_id: &str, now: Instant) -> bool {
        let Some(entry) = self.visitors.get(visitor_id.trim()) else {
            return false;
        };
        match now.checked_sub(self.ttl) {
            Some(cutoff) => *entry.value() >= cutoff,
            None => true,
        }
    }

    /// Sweeps all entries older than `ttl` and returns the number removed.
    pub fn sweep_expired(&self) -> usize {
        self.sweep_expired_at(Instant::now())
    }

    /// Sweeps all entries older than `ttl` relative to `now` and returns how many were removed.
    pub fn sweep_expired_at(&self, now: Instant) -> usize {
        let now_ms = now.saturating_duration_since(self.epoch).as_millis() as u64;
        self.last_sweep_ms.store(now_ms, Ordering::Relaxed);

        let Some(cutoff) = now.checked_sub(self.ttl) else {
            return 0;
        };
        let before = self.visitors.len();
        self.visitors.retain(|_, seen_at| *seen_at >= cutoff);
        before.saturating_sub(self.visitors.len())
    }

    /// Current raw map entry count (always `<= max_capacity`).
    pub fn len(&self) -> usize {
        self.visitors.len()
    }

    /// Returns true if no visitor entries are stored.
    pub fn is_empty(&self) -> bool {
        self.visitors.is_empty()
    }

    /// Configured hard maximum capacity.
    pub fn max_capacity(&self) -> usize {
        self.max_capacity
    }

    fn maybe_periodic_sweep(&self, now: Instant) {
        let now_ms = now.saturating_duration_since(self.epoch).as_millis() as u64;
        let interval_ms = self.sweep_interval.as_millis() as u64;
        let prev = self.last_sweep_ms.load(Ordering::Relaxed);
        if now_ms.saturating_sub(prev) >= interval_ms
            && self
                .last_sweep_ms
                .compare_exchange(prev, now_ms, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            let _ = self.sweep_expired_at(now);
        }
    }

    fn evict_oldest_to_fit(&self, needed_slots: usize) {
        let target_len = self.max_capacity.saturating_sub(needed_slots);
        let current = self.visitors.len();
        if current <= target_len {
            return;
        }
        let to_evict = (current - target_len).max(1);
        let mut oldest: Vec<(String, Instant)> = self
            .visitors
            .iter()
            .map(|e| (e.key().clone(), *e.value()))
            .collect();
        oldest.sort_by_key(|(_, ts)| *ts);
        for (key, _) in oldest.into_iter().take(to_evict) {
            self.visitors.remove(&key);
        }
    }
}

impl Default for PresenceTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Bounded per-account write-rate throttler for recording last-seen IP/country
/// metadata (mirrors Go `presence_note.go`'s 90-second gap).
#[derive(Debug)]
pub struct PresenceNoteThrottler {
    last_written: DashMap<String, Instant>,
    min_gap: Duration,
    max_capacity: usize,
}

impl PresenceNoteThrottler {
    pub fn new(min_gap: Duration, max_capacity: usize) -> Self {
        Self {
            last_written: DashMap::new(),
            min_gap,
            max_capacity: max_capacity.max(1),
        }
    }

    /// Returns `true` if a presence metadata write should proceed for `user_id`,
    /// recording `now` as the latest write timestamp.
    pub fn should_write_at(&self, user_id: &str, now: Instant) -> bool {
        let id = user_id.trim();
        if id.is_empty() {
            return false;
        }
        if let Some(mut prev) = self.last_written.get_mut(id) {
            if now.saturating_duration_since(*prev) < self.min_gap {
                return false;
            }
            *prev = now;
            return true;
        }
        if self.last_written.len() >= self.max_capacity {
            if let Some(cutoff) = now.checked_sub(self.min_gap) {
                self.last_written.retain(|_, ts| *ts >= cutoff);
            }
            if self.last_written.len() >= self.max_capacity {
                // Drop one arbitrary entry to preserve strict upper bound.
                if let Some(first_key) = self.last_written.iter().next().map(|e| e.key().clone()) {
                    self.last_written.remove(&first_key);
                }
            }
        }
        self.last_written.insert(id.to_string(), now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_sweep_reclaims_expired_visitors() {
        let base = Instant::now();
        let tracker = PresenceTracker::with_config(PresenceConfig {
            ttl: Duration::from_secs(90),
            max_capacity: 1_000,
            sweep_interval: Duration::from_secs(10),
        });

        tracker.ping_at("v1", base);
        tracker.ping_at("v2", base + Duration::from_secs(50));
        assert_eq!(tracker.active_count_at(base + Duration::from_secs(60)), 2);

        // At base + 100s, v1 is expired (100s > 90s), v2 is still active (50s <= 90s).
        let removed = tracker.sweep_expired_at(base + Duration::from_secs(100));
        assert_eq!(removed, 1);
        assert_eq!(tracker.active_count_at(base + Duration::from_secs(100)), 1);
        assert!(!tracker.is_active_at("v1", base + Duration::from_secs(100)));
        assert!(tracker.is_active_at("v2", base + Duration::from_secs(100)));
    }

    #[test]
    fn bounded_capacity_under_15k_visitors_no_memory_leak() {
        let base = Instant::now();
        let tracker = PresenceTracker::with_config(PresenceConfig {
            ttl: Duration::from_secs(90),
            max_capacity: 1_000,
            sweep_interval: Duration::from_secs(10),
        });

        // Simulate 15,000 unique visitors arriving across time.
        for i in 0..15_000u64 {
            let ts = base + Duration::from_millis(i * 10);
            tracker.ping_at(&format!("visitor-{i}"), ts);
            assert!(tracker.len() <= 1_000);
        }
        assert!(tracker.len() <= 1_000);
    }

    #[test]
    fn presence_note_throttler_respects_gap() {
        let base = Instant::now();
        let throttler = PresenceNoteThrottler::new(Duration::from_secs(90), 100);
        assert!(throttler.should_write_at("u1", base));
        assert!(!throttler.should_write_at("u1", base + Duration::from_secs(30)));
        assert!(throttler.should_write_at("u1", base + Duration::from_secs(91)));
    }
}
