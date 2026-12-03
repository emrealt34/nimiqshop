//! Pool staking DTOs, stake-address linking/unlinking, standing aggregation,
//! and single-use expiring cross-device invite-claim token validation.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::cashback::{nim_from_luna, MAX_BOOST_BPS};

/// Maximum number of additional staking wallets linked to one shop account.
pub const MAX_LINKED_STAKE_ADDRESSES: usize = 5;
/// Default cross-device invite-claim token TTL (15 minutes).
pub const DEFAULT_INVITE_TTL_SECS: i64 = 900;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PoolStakeError {
    #[error("malformed nimiq address: {0}")]
    InvalidAddress(String),
    #[error("that is the wallet this account signed in with; it already earns your cashback")]
    SelfLinkNotAllowed,
    #[error("account already links the maximum of {limit} staking wallets; unlink one first")]
    MaxLinkedWalletsReached { limit: usize },
    #[error("wallet {0} is not linked to this account")]
    AddressNotLinked(String),
    #[error("no staking wallet is linked to this account")]
    NoLinkedWallets,
    #[error("wallet has no stake with our validator")]
    NotStakedWithValidator { other_validator: Option<String> },
    #[error("link challenge nonce has already been used")]
    ProofAlreadyUsed,
    #[error("invite link is invalid or not found")]
    InviteNotFound,
    #[error("invite link has expired")]
    InviteExpired,
    #[error("invite link has already been claimed")]
    InviteAlreadyUsed,
}

/// Authoritative source of a stake observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StakeSource {
    Pool,
    Chain,
    LocalWatch,
    Mixed,
    Unknown,
}

/// Public validator & pool program information DTO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatorInfo {
    pub validator_address: String,
    pub pool_name: String,
    pub fee_bps: u32,
    pub total_stake_luna: u64,
    pub active_stakers: u64,
    pub pool_api_configured: bool,
    pub program_live: bool,
}

/// Resolved staking standing for a single wallet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StakerPosition {
    pub address: String,
    pub staked: bool,
    pub stake_luna: u64,
    pub stake_nim: f64,
    pub source: StakeSource,
    pub linked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linked_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staked_since: Option<DateTime<Utc>>,
    pub locked_days: u32,
    pub boost_bps: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_validator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_stake_luna: Option<u64>,
}

/// Aggregated account standing across the sign-in wallet and all linked staking wallets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountStakeStanding {
    pub account_address: String,
    pub primary_stake_address: String,
    pub staked: bool,
    pub total_stake_luna: u64,
    pub total_stake_nim: f64,
    pub base_bps: u32,
    pub boost_bps: u32,
    pub total_cashback_bps: u32,
    pub loyalty_days: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staked_since: Option<DateTime<Utc>>,
    pub linked_count: usize,
    pub linked_wallet_limit: usize,
    pub source: StakeSource,
    pub positions: Vec<StakerPosition>,
}

/// Linked staking wallet record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedWallet {
    pub address: String,
    pub linked_at: DateTime<Utc>,
}

/// Cross-device single-use invite token for pairing a staking wallet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StakeLinkInvite {
    pub token: String,
    pub user_id: String,
    pub account_address: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub claimed_at: Option<DateTime<Utc>>,
    pub claimed_stake_address: Option<String>,
}

/// Validates and normalizes a Nimiq address into canonical uppercase compact form
/// (`NQ` followed by 34 ASCII alphanumeric characters, 36 chars total).
pub fn normalize_nimiq_address(raw: &str) -> Result<String, PoolStakeError> {
    let compact: String = raw
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase();
    if compact.len() != 36
        || !compact.starts_with("NQ")
        || !compact.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err(PoolStakeError::InvalidAddress(raw.to_string()));
    }
    Ok(compact)
}

/// Builds the exact signing challenge text for linking a staking wallet.
pub fn build_stake_link_message(site_name: &str, account_address: &str, nonce: &str) -> String {
    format!("{site_name} link staking wallet to account {account_address}: {nonce}")
}

/// Aggregates per-wallet staking positions into an account-wide standing:
/// - `total_stake_luna` is summed across all earning wallets.
/// - `staker_base_bps` is applied ONCE per account (never multiplied by wallet count).
/// - `boost_bps` is summed across wallets and capped at `max_boost_bps`.
/// - `loyalty_days` takes the longest streak and `staked_since` the earliest timestamp.
pub fn aggregate_account_standing(
    account_address: &str,
    positions: Vec<StakerPosition>,
    operator_base_bps: u32,
    staker_base_bps: u32,
    max_boost_bps: u32,
) -> AccountStakeStanding {
    let mut total_stake_luna = 0u64;
    let mut raw_boost_bps = 0u32;
    let mut staked = false;
    let mut loyalty_days = 0u32;
    let mut staked_since: Option<DateTime<Utc>> = None;
    let mut linked_count = 0usize;
    let mut primary_stake_address = account_address.to_string();

    let mut distinct_sources: HashSet<StakeSource> = HashSet::new();

    for pos in &positions {
        if pos.linked {
            if linked_count == 0 {
                primary_stake_address = pos.address.clone();
            }
            linked_count += 1;
        }
        total_stake_luna = total_stake_luna.saturating_add(pos.stake_luna);
        raw_boost_bps = raw_boost_bps.saturating_add(pos.boost_bps);
        if pos.staked {
            staked = true;
            loyalty_days = loyalty_days.max(pos.locked_days);
            if let Some(since) = pos.staked_since {
                staked_since = Some(match staked_since {
                    Some(prev) if prev <= since => prev,
                    _ => since,
                });
            }
        }
        if pos.source != StakeSource::Unknown {
            distinct_sources.insert(pos.source);
        }
    }

    let source = match distinct_sources.len() {
        0 => StakeSource::Unknown,
        1 => *distinct_sources.iter().next().unwrap(),
        _ => StakeSource::Mixed,
    };

    let base_bps = if staked {
        operator_base_bps.max(staker_base_bps)
    } else {
        operator_base_bps
    };
    let boost_bps = raw_boost_bps.min(max_boost_bps.min(MAX_BOOST_BPS));

    AccountStakeStanding {
        account_address: account_address.to_string(),
        primary_stake_address,
        staked,
        total_stake_luna,
        total_stake_nim: nim_from_luna(total_stake_luna),
        base_bps,
        boost_bps,
        total_cashback_bps: base_bps.saturating_add(boost_bps),
        loyalty_days,
        staked_since,
        linked_count,
        linked_wallet_limit: MAX_LINKED_STAKE_ADDRESSES,
        source,
        positions,
    }
}

/// Manages stake-address links, proof replay protection, and single-use expiring
/// invite-claim tokens.
#[derive(Debug, Default, Clone)]
pub struct StakeLinkManager {
    /// user_id -> linked staking wallets
    links: HashMap<String, Vec<LinkedWallet>>,
    /// Consumed challenge nonces to prevent signature replay.
    used_nonces: HashSet<String>,
    /// token -> invite record
    invites: HashMap<String, StakeLinkInvite>,
    invite_seq: u64,
}

impl StakeLinkManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Lists all linked staking wallets for a user.
    pub fn linked_wallets(&self, user_id: &str) -> Vec<LinkedWallet> {
        self.links.get(user_id).cloned().unwrap_or_default()
    }

    /// Links a verified staking wallet to an account, enforcing:
    /// - valid Nimiq address format
    /// - cannot link the account's own sign-in wallet
    /// - single-use challenge nonce replay guard
    /// - active delegation to the shop's validator (`staked_with_us`)
    /// - `MAX_LINKED_STAKE_ADDRESSES` limit (duplicate re-link is an idempotent no-op)
    #[allow(clippy::too_many_arguments)]
    pub fn link_address(
        &mut self,
        user_id: &str,
        account_address: &str,
        stake_address: &str,
        nonce: &str,
        staked_with_us: bool,
        other_validator: Option<String>,
        now: DateTime<Utc>,
    ) -> Result<Vec<LinkedWallet>, PoolStakeError> {
        let acct = normalize_nimiq_address(account_address)?;
        let stake = normalize_nimiq_address(stake_address)?;
        if acct == stake {
            return Err(PoolStakeError::SelfLinkNotAllowed);
        }
        if self.used_nonces.contains(nonce) {
            return Err(PoolStakeError::ProofAlreadyUsed);
        }
        if !staked_with_us {
            return Err(PoolStakeError::NotStakedWithValidator { other_validator });
        }

        let entry = self.links.entry(user_id.to_string()).or_default();
        if entry.iter().any(|w| w.address == stake) {
            self.used_nonces.insert(nonce.to_string());
            return Ok(entry.clone());
        }
        if entry.len() >= MAX_LINKED_STAKE_ADDRESSES {
            return Err(PoolStakeError::MaxLinkedWalletsReached {
                limit: MAX_LINKED_STAKE_ADDRESSES,
            });
        }
        self.used_nonces.insert(nonce.to_string());
        entry.push(LinkedWallet {
            address: stake,
            linked_at: now,
        });
        Ok(entry.clone())
    }

    /// Unlinks a single staking wallet (`Some(addr)`) or all linked wallets (`None`).
    pub fn unlink_address(
        &mut self,
        user_id: &str,
        target_address: Option<&str>,
    ) -> Result<Vec<LinkedWallet>, PoolStakeError> {
        let entry = self
            .links
            .get_mut(user_id)
            .filter(|v| !v.is_empty())
            .ok_or(PoolStakeError::NoLinkedWallets)?;

        match target_address {
            None => {
                entry.clear();
                Ok(Vec::new())
            }
            Some(raw) => {
                let target = normalize_nimiq_address(raw)?;
                let before = entry.len();
                entry.retain(|w| w.address != target);
                if entry.len() == before {
                    return Err(PoolStakeError::AddressNotLinked(target));
                }
                Ok(entry.clone())
            }
        }
    }

    /// Issues a short-lived, single-use invite-claim token bound to an account.
    pub fn create_invite(
        &mut self,
        user_id: &str,
        account_address: &str,
        ttl_secs: i64,
        now: DateTime<Utc>,
    ) -> Result<StakeLinkInvite, PoolStakeError> {
        let acct = normalize_nimiq_address(account_address)?;
        let linked_len = self.links.get(user_id).map_or(0, Vec::len);
        if linked_len >= MAX_LINKED_STAKE_ADDRESSES {
            return Err(PoolStakeError::MaxLinkedWalletsReached {
                limit: MAX_LINKED_STAKE_ADDRESSES,
            });
        }
        self.invite_seq += 1;
        let mut hasher = Sha256::new();
        hasher.update(user_id.as_bytes());
        hasher.update(acct.as_bytes());
        hasher.update(now.timestamp_nanos_opt().unwrap_or_default().to_le_bytes());
        hasher.update(self.invite_seq.to_le_bytes());
        let token = hex::encode(&hasher.finalize()[..16]);

        let invite = StakeLinkInvite {
            token: token.clone(),
            user_id: user_id.to_string(),
            account_address: acct,
            created_at: now,
            expires_at: now + Duration::seconds(ttl_secs.max(1)),
            claimed_at: None,
            claimed_stake_address: None,
        };
        self.invites.insert(token, invite.clone());
        Ok(invite)
    }

    /// Validates an invite token without consuming it.
    pub fn inspect_invite(
        &self,
        token: &str,
        now: DateTime<Utc>,
    ) -> Result<&StakeLinkInvite, PoolStakeError> {
        let invite = self
            .invites
            .get(token.trim())
            .ok_or(PoolStakeError::InviteNotFound)?;
        if invite.claimed_at.is_some() {
            return Err(PoolStakeError::InviteAlreadyUsed);
        }
        if now > invite.expires_at {
            return Err(PoolStakeError::InviteExpired);
        }
        Ok(invite)
    }

    /// Atomically validates and consumes a single-use invite token, linking the
    /// verified staking wallet to the inviting account.
    pub fn claim_invite(
        &mut self,
        token: &str,
        stake_address: &str,
        nonce: &str,
        staked_with_us: bool,
        other_validator: Option<String>,
        now: DateTime<Utc>,
    ) -> Result<StakeLinkInvite, PoolStakeError> {
        let invite_snapshot = self.inspect_invite(token, now)?.clone();
        self.link_address(
            &invite_snapshot.user_id,
            &invite_snapshot.account_address,
            stake_address,
            nonce,
            staked_with_us,
            other_validator,
            now,
        )?;
        let canonical_stake = normalize_nimiq_address(stake_address)?;
        let stored = self
            .invites
            .get_mut(token.trim())
            .ok_or(PoolStakeError::InviteNotFound)?;
        stored.claimed_at = Some(now);
        stored.claimed_stake_address = Some(canonical_stake);
        Ok(stored.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCT: &str = "NQ08 D44A 44B9 0F77 2E22 8C13 C345 6FBD XKH9";
    const STAKE_1: &str = "NQ11 0000 0000 0000 0000 0000 0000 0000 0001";
    const STAKE_2: &str = "NQ22 0000 0000 0000 0000 0000 0000 0000 0002";

    #[test]
    fn link_unlink_and_replay_protection() {
        let mut mgr = StakeLinkManager::new();
        let now = Utc::now();

        // Self-link refused.
        assert_eq!(
            mgr.link_address("u1", ACCT, ACCT, "n0", true, None, now)
                .unwrap_err(),
            PoolStakeError::SelfLinkNotAllowed
        );

        // Link succeeds.
        let list = mgr
            .link_address("u1", ACCT, STAKE_1, "n1", true, None, now)
            .unwrap();
        assert_eq!(list.len(), 1);

        // Reusing nonce fails.
        assert_eq!(
            mgr.link_address("u1", ACCT, STAKE_2, "n1", true, None, now)
                .unwrap_err(),
            PoolStakeError::ProofAlreadyUsed
        );

        // Unlink specific address succeeds.
        let remaining = mgr.unlink_address("u1", Some(STAKE_1)).unwrap();
        assert!(remaining.is_empty());
    }

    #[test]
    fn invite_single_use_and_expiration() {
        let mut mgr = StakeLinkManager::new();
        let now = Utc::now();

        let inv = mgr
            .create_invite("u1", ACCT, DEFAULT_INVITE_TTL_SECS, now)
            .unwrap();

        // Expired inspection fails.
        assert_eq!(
            mgr.inspect_invite(&inv.token, now + Duration::seconds(DEFAULT_INVITE_TTL_SECS + 1))
                .unwrap_err(),
            PoolStakeError::InviteExpired
        );

        // First claim succeeds.
        let claimed = mgr
            .claim_invite(&inv.token, STAKE_1, "nonce-a", true, None, now)
            .unwrap();
        assert!(claimed.claimed_at.is_some());

        // Second claim on same token fails (single-use).
        assert_eq!(
            mgr.claim_invite(&inv.token, STAKE_2, "nonce-b", true, None, now)
                .unwrap_err(),
            PoolStakeError::InviteAlreadyUsed
        );
    }

    #[test]
    fn aggregate_standing_counts_staker_base_once() {
        let now = Utc::now();
        let positions = vec![
            StakerPosition {
                address: normalize_nimiq_address(STAKE_1).unwrap(),
                staked: true,
                stake_luna: 100 * 100_000,
                stake_nim: 100.0,
                source: StakeSource::Pool,
                linked: true,
                linked_at: Some(now),
                staked_since: Some(now - Duration::days(40)),
                locked_days: 40,
                boost_bps: 300,
                other_validator: None,
                other_stake_luna: None,
            },
            StakerPosition {
                address: normalize_nimiq_address(STAKE_2).unwrap(),
                staked: true,
                stake_luna: 200 * 100_000,
                stake_nim: 200.0,
                source: StakeSource::Chain,
                linked: true,
                linked_at: Some(now),
                staked_since: Some(now - Duration::days(10)),
                locked_days: 10,
                boost_bps: 800,
                other_validator: None,
                other_stake_luna: None,
            },
        ];
        let standing = aggregate_account_standing(ACCT, positions, 0, 100, MAX_BOOST_BPS);
        assert_eq!(standing.total_stake_luna, 300 * 100_000);
        assert_eq!(standing.base_bps, 100); // counted once
        assert_eq!(standing.boost_bps, 1000); // 300 + 800 capped at 1000
        assert_eq!(standing.total_cashback_bps, 1100);
        assert_eq!(standing.loyalty_days, 40);
        assert_eq!(standing.source, StakeSource::Mixed);
    }
}
