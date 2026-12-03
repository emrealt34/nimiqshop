//! Lock-free `DashMap` single-use login/stake challenge store with strict TTL expiration,
//! bounded capacity (memory DoS protection), and atomic consume-once replay prevention.

use std::fmt;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default challenge TTL (5 minutes, matching Go's `challengeExpiry`).
pub const DEFAULT_CHALLENGE_TTL: Duration = Duration::from_secs(5 * 60);

/// Default maximum in-flight challenges stored concurrently.
pub const DEFAULT_CHALLENGE_CAPACITY: usize = 100_000;

/// Default random nonce size in bytes (16 bytes -> 32 lowercase hex chars).
pub const DEFAULT_NONCE_BYTES: usize = 16;

/// Purpose tag binding a challenge to a single endpoint/flow so signatures cannot
/// be replayed across login and stake-address-linking flows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChallengePurpose {
    Login,
    StakeLink,
    StakeLinkInvite,
    StakeLinkInviteChallenge,
}

impl ChallengePurpose {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::StakeLink => "stake_link",
            Self::StakeLinkInvite => "stake_link_invite",
            Self::StakeLinkInviteChallenge => "stake_link_invite_challenge",
        }
    }
}

impl fmt::Display for ChallengePurpose {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Errors returned by [`ChallengeStore`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ChallengeError {
    #[error("challenge not found or already consumed")]
    NotFoundOrConsumed,
    #[error("challenge has expired")]
    Expired,
    #[error("challenge purpose mismatch: expected {expected}, got {actual}")]
    PurposeMismatch {
        expected: ChallengePurpose,
        actual: ChallengePurpose,
    },
    #[error("challenge target user mismatch")]
    TargetMismatch,
    #[error("challenge store capacity exceeded")]
    CapacityExceeded,
}

/// Configuration for [`ChallengeStore`].
#[derive(Debug, Clone, Copy)]
pub struct ChallengeConfig {
    /// Default lifetime for newly issued challenges.
    pub default_ttl: Duration,
    /// Hard upper bound on concurrently stored challenges.
    pub max_entries: usize,
    /// Number of random bytes per nonce (minimum 16).
    pub nonce_bytes: usize,
    /// When `true`, evict the oldest entry if the store is still full after sweeping expired entries.
    /// When `false`, return [`ChallengeError::CapacityExceeded`].
    pub evict_oldest_when_full: bool,
}

impl Default for ChallengeConfig {
    fn default() -> Self {
        Self {
            default_ttl: DEFAULT_CHALLENGE_TTL,
            max_entries: DEFAULT_CHALLENGE_CAPACITY,
            nonce_bytes: DEFAULT_NONCE_BYTES,
            evict_oldest_when_full: true,
        }
    }
}

/// A challenge issued by [`ChallengeStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuedChallenge {
    pub nonce: String,
    pub purpose: ChallengePurpose,
    pub target_user_id: Option<String>,
    pub issued_at: Instant,
    pub expires_at: Instant,
}

/// Lock-free, bounded-capacity, single-use challenge store.
#[derive(Debug)]
pub struct ChallengeStore {
    entries: DashMap<String, IssuedChallenge>,
    config: ChallengeConfig,
}

impl Default for ChallengeStore {
    fn default() -> Self {
        Self::new(ChallengeConfig::default())
    }
}

impl ChallengeStore {
    /// Creates a new `ChallengeStore` with the given configuration.
    pub fn new(mut config: ChallengeConfig) -> Self {
        config.max_entries = config.max_entries.max(1);
        config.nonce_bytes = config.nonce_bytes.max(16);
        Self {
            entries: DashMap::new(),
            config,
        }
    }

    /// Issues a new CSPRNG single-use challenge for `purpose` (and optional `target_user_id`).
    pub fn issue(
        &self,
        purpose: ChallengePurpose,
        target_user_id: Option<String>,
        ttl: Option<Duration>,
    ) -> Result<IssuedChallenge, ChallengeError> {
        let now = Instant::now();
        if self.entries.len() >= self.config.max_entries {
            self.cleanup_expired_at(now);
            if self.entries.len() >= self.config.max_entries {
                if !self.config.evict_oldest_when_full {
                    return Err(ChallengeError::CapacityExceeded);
                }
                self.evict_oldest();
            }
        }

        let mut buf = vec![0u8; self.config.nonce_bytes];
        OsRng.fill_bytes(&mut buf);
        let nonce = hex::encode(&buf);

        let lifetime = ttl.unwrap_or(self.config.default_ttl);
        let challenge = IssuedChallenge {
            nonce: nonce.clone(),
            purpose,
            target_user_id,
            issued_at: now,
            expires_at: now + lifetime,
        };

        self.entries.insert(nonce, challenge.clone());
        Ok(challenge)
    }

    /// Atomically removes and validates a challenge by `nonce`.
    ///
    /// Because `DashMap::remove` is atomic per key, at most one concurrent caller can ever
    /// consume a given nonce, eliminating TOCTOU replay races. Even if the challenge is
    /// expired or mismatched, it is removed on attempt.
    pub fn consume(
        &self,
        nonce: &str,
        expected_purpose: ChallengePurpose,
        expected_target_user_id: Option<&str>,
    ) -> Result<IssuedChallenge, ChallengeError> {
        let (_, challenge) = self
            .entries
            .remove(nonce)
            .ok_or(ChallengeError::NotFoundOrConsumed)?;

        let now = Instant::now();
        if now > challenge.expires_at {
            return Err(ChallengeError::Expired);
        }

        if challenge.purpose != expected_purpose {
            return Err(ChallengeError::PurposeMismatch {
                expected: expected_purpose,
                actual: challenge.purpose,
            });
        }

        match (challenge.target_user_id.as_deref(), expected_target_user_id) {
            (Some(bound), Some(expected)) if bound == expected => {}
            (None, None) => {}
            _ => return Err(ChallengeError::TargetMismatch),
        }

        Ok(challenge)
    }

    /// Sweeps all expired challenges and returns the number removed.
    pub fn cleanup_expired(&self) -> usize {
        self.cleanup_expired_at(Instant::now())
    }

    fn cleanup_expired_at(&self, now: Instant) -> usize {
        let before = self.entries.len();
        self.entries.retain(|_, ch| ch.expires_at > now);
        before.saturating_sub(self.entries.len())
    }

    fn evict_oldest(&self) {
        if let Some(oldest_key) = self
            .entries
            .iter()
            .min_by_key(|entry| entry.value().issued_at)
            .map(|entry| entry.key().clone())
        {
            self.entries.remove(&oldest_key);
        }
    }

    /// Returns the number of currently stored pending challenges.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no pending challenges are stored.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn issue_and_consume_once_blocks_replay() {
        let store = ChallengeStore::default();
        let ch = store.issue(ChallengePurpose::Login, None, None).unwrap();
        assert_eq!(ch.nonce.len(), 32);

        let consumed = store
            .consume(&ch.nonce, ChallengePurpose::Login, None)
            .unwrap();
        assert_eq!(consumed.nonce, ch.nonce);

        // Second consume must fail (replay blocked).
        assert_eq!(
            store.consume(&ch.nonce, ChallengePurpose::Login, None),
            Err(ChallengeError::NotFoundOrConsumed)
        );
    }

    #[test]
    fn atomic_consume_allows_exactly_one_winner_under_concurrency() {
        let store = Arc::new(ChallengeStore::default());
        let ch = store.issue(ChallengePurpose::Login, None, None).unwrap();
        let wins = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..32 {
            let s = Arc::clone(&store);
            let w = Arc::clone(&wins);
            let nonce = ch.nonce.clone();
            handles.push(thread::spawn(move || {
                if s.consume(&nonce, ChallengePurpose::Login, None).is_ok() {
                    w.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(wins.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn rejects_expired_and_wrong_purpose_and_wrong_target() {
        let store = ChallengeStore::default();

        let expired = store
            .issue(ChallengePurpose::Login, None, Some(Duration::from_millis(1)))
            .unwrap();
        thread::sleep(Duration::from_millis(10));
        assert_eq!(
            store.consume(&expired.nonce, ChallengePurpose::Login, None),
            Err(ChallengeError::Expired)
        );

        let stake = store
            .issue(
                ChallengePurpose::StakeLinkInviteChallenge,
                Some("user-42".into()),
                None,
            )
            .unwrap();
        assert_eq!(
            store.consume(&stake.nonce, ChallengePurpose::Login, Some("user-42")),
            Err(ChallengeError::PurposeMismatch {
                expected: ChallengePurpose::Login,
                actual: ChallengePurpose::StakeLinkInviteChallenge,
            })
        );

        let stake2 = store
            .issue(
                ChallengePurpose::StakeLinkInviteChallenge,
                Some("user-42".into()),
                None,
            )
            .unwrap();
        assert_eq!(
            store.consume(
                &stake2.nonce,
                ChallengePurpose::StakeLinkInviteChallenge,
                Some("user-99")
            ),
            Err(ChallengeError::TargetMismatch)
        );
    }

    #[test]
    fn enforces_bounded_capacity_under_flood() {
        let store = ChallengeStore::new(ChallengeConfig {
            max_entries: 100,
            evict_oldest_when_full: true,
            ..ChallengeConfig::default()
        });
        for _ in 0..500 {
            store.issue(ChallengePurpose::Login, None, None).unwrap();
        }
        assert!(store.len() <= 100);
    }
}
