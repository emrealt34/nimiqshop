//! Buyer-signed on-chain star ratings, strict comment sanitization, intent/confirm
//! workflow, aggregate summary calculation, and admin moderation hide/unhide.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Minimum inclusive star rating.
pub const MIN_STARS: u8 = 1;
/// Maximum inclusive star rating.
pub const MAX_STARS: u8 = 5;
/// On-chain price for a single rating transaction (1 Luna).
pub const RATING_PRICE_LUNA: u64 = 1;
/// Maximum Nimiq basic-transaction recipient-data byte length.
pub const MEMO_MAX_BYTES: usize = 64;
/// Longest comment that fits after `"<stars> "` (2 bytes).
pub const MAX_COMMENT_LEN: usize = MEMO_MAX_BYTES - 2;
/// Maximum number of on-chain ratings allowed per purchase.
pub const MAX_RATINGS_PER_ORDER: u32 = 5;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RatingError {
    #[error("rating must be an integer from {MIN_STARS} to {MAX_STARS}, got {0}")]
    InvalidStars(u8),
    #[error("comment may contain only ASCII letters a-z, digits 0-9, and spaces")]
    InvalidCommentChars,
    #[error("comment length {len} exceeds maximum of {max} characters")]
    CommentTooLong { len: usize, max: usize },
    #[error("rating comments are currently disabled")]
    CommentsDisabled,
    #[error("order cannot be rated until delivery completes")]
    OrderNotDelivered,
    #[error("this exact rating is already saved")]
    DuplicateRating,
    #[error("purchase already reached the maximum of {MAX_RATINGS_PER_ORDER} ratings")]
    MaxRatingsReached,
    #[error("a rating intent for this buyer and memo is already reserved")]
    IntentBusy,
    #[error("rating intent not found or does not belong to this buyer")]
    IntentNotFound,
    #[error("transaction hash has already been used for a rating")]
    TxAlreadyUsed,
    #[error("transaction is not yet confirmed in a block")]
    TxPending,
    #[error("transaction does not match this rating")]
    TxMismatch,
    #[error("invalid on-chain rating memo")]
    InvalidMemo,
    #[error("rating not found")]
    NotFound,
}

/// Purchase kind that can be rated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RatingKind {
    Order,
    Quote,
}

/// Public read-only rating configuration returned by `/api/ratings/config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RatingConfig {
    pub enabled: bool,
    pub recipient: String,
    pub value_luna: u64,
    pub fee_luna: u64,
    pub max_comment: usize,
    pub max_ratings: u32,
    pub comments_enabled: bool,
}

/// Request to initiate a rating intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RatingIntentRequest {
    pub kind: RatingKind,
    pub purchase_id: String,
    pub user_id: String,
    pub buyer_address: String,
    pub stars: u8,
    pub comment: String,
    pub delivered: bool,
}

/// Reserved on-chain rating intent returned to the buyer's wallet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RatingIntent {
    pub key: String,
    pub kind: RatingKind,
    pub purchase_id: String,
    pub user_id: String,
    pub buyer_address: String,
    pub recipient: String,
    pub memo: String,
    pub value_luna: u64,
    pub fee_luna: u64,
    pub created_at: DateTime<Utc>,
}

/// On-chain transaction proof submitted or discovered during rating confirmation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RatingTxProof {
    pub tx_hash: String,
    pub from: String,
    pub to: String,
    pub value_luna: u64,
    pub data: String,
    pub mined: bool,
    pub success: bool,
    /// True for basic accounts; false for HTLC/contract accounts (e.g., Nimiq Pay).
    pub is_basic_account: bool,
    /// Signer addresses extracted from the transaction proof (for HTLC/Nimiq Pay).
    pub signers: Vec<String>,
}

/// Stored rating record for a purchase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RatingRecord {
    pub kind: RatingKind,
    pub purchase_id: String,
    pub user_id: String,
    pub buyer_address: String,
    pub stars: u8,
    pub comment: String,
    pub tx_hash: String,
    pub edits: u32,
    pub hidden: bool,
    pub test_mode: bool,
    pub rated_at: DateTime<Utc>,
}

/// Public comment item (never exposes purchase IDs or internal user IDs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicRatingComment {
    pub stars: u8,
    pub comment: String,
    pub at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub test_mode: bool,
}

/// Aggregated star rating statistics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RatingSummary {
    pub count: u64,
    pub sum: u64,
    pub average: f64,
    pub distribution: BTreeMap<u8, u64>,
}

/// Validates that `stars` is within `1..=5`.
pub fn validate_stars(stars: u8) -> Result<u8, RatingError> {
    if (MIN_STARS..=MAX_STARS).contains(&stars) {
        Ok(stars)
    } else {
        Err(RatingError::InvalidStars(stars))
    }
}

/// Strips `<script>...</script>`, `<style>...</style>`, and HTML tags, removes
/// control characters, collapses whitespace to single spaces, and enforces
/// `max_len` characters.
pub fn sanitize_comment(raw: &str, max_len: usize) -> Result<String, RatingError> {
    let without_blocks = strip_blocked_html_elements(raw, "script");
    let without_blocks = strip_blocked_html_elements(&without_blocks, "style");
    let without_tags = strip_html_tags(&without_blocks);

    // Replace control characters with spaces (to avoid merging adjacent words)
    // and collapse whitespace runs to single ASCII spaces.
    let cleaned: String = without_tags
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");

    let char_len = collapsed.chars().count();
    if char_len > max_len {
        return Err(RatingError::CommentTooLong {
            len: char_len,
            max: max_len,
        });
    }
    Ok(collapsed)
}

/// Strict on-chain memo comment normalization: sanitizes HTML/control chars,
/// enforces ASCII `[A-Za-z0-9 ]`, and caps length at `MAX_COMMENT_LEN` (62).
pub fn normalize_memo_comment(raw: &str) -> Result<String, RatingError> {
    let sanitized = sanitize_comment(raw, MAX_COMMENT_LEN)?;
    if sanitized.is_empty() {
        return Ok(String::new());
    }
    if !sanitized
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b' ')
    {
        return Err(RatingError::InvalidCommentChars);
    }
    if sanitized.len() > MAX_COMMENT_LEN {
        return Err(RatingError::CommentTooLong {
            len: sanitized.len(),
            max: MAX_COMMENT_LEN,
        });
    }
    Ok(sanitized)
}

/// Builds the canonical on-chain memo `"<stars>"` or `"<stars> <comment>"`.
pub fn build_memo(stars: u8, comment: &str) -> Result<String, RatingError> {
    let stars = validate_stars(stars)?;
    let normalized = normalize_memo_comment(comment)?;
    if normalized.is_empty() {
        Ok(stars.to_string())
    } else {
        Ok(format!("{stars} {normalized}"))
    }
}

/// Parses a canonical on-chain rating memo produced by [`build_memo`].
pub fn parse_memo(memo: &str) -> Result<(u8, String), RatingError> {
    let bytes = memo.as_bytes();
    if bytes.is_empty() || !(b'1'..=b'5').contains(&bytes[0]) {
        return Err(RatingError::InvalidMemo);
    }
    let stars = bytes[0] - b'0';
    let rest = &memo[1..];
    if rest.is_empty() {
        return Ok((stars, String::new()));
    }
    if !rest.starts_with(' ') {
        return Err(RatingError::InvalidMemo);
    }
    let raw_comment = &rest[1..];
    if raw_comment.is_empty() {
        return Err(RatingError::InvalidMemo);
    }
    let normalized = normalize_memo_comment(raw_comment).map_err(|_| RatingError::InvalidMemo)?;
    if normalized != raw_comment {
        return Err(RatingError::InvalidMemo);
    }
    Ok((stars, normalized))
}

/// Normalizes a Nimiq address for case/space-insensitive comparison.
fn canonical_addr(addr: &str) -> String {
    addr.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase()
}

/// Reports whether the buyer's address paid the transaction (basic `from` or
/// HTLC/Nimiq Pay proof signer).
pub fn paid_by(proof: &RatingTxProof, buyer_address: &str) -> bool {
    let buyer = canonical_addr(buyer_address);
    if buyer.is_empty() {
        return false;
    }
    if canonical_addr(&proof.from) == buyer {
        return true;
    }
    if !proof.is_basic_account {
        return proof.signers.iter().any(|s| canonical_addr(s) == buyer);
    }
    false
}

/// Verifies an on-chain transaction proof against the expected rating memo,
/// buyer, shop recipient, and 1-Luna value.
pub fn verify_rating_tx(
    proof: &RatingTxProof,
    buyer_address: &str,
    shop_recipient: &str,
    expected_memo: &str,
) -> Result<(), RatingError> {
    if !paid_by(proof, buyer_address)
        || canonical_addr(&proof.to) != canonical_addr(shop_recipient)
        || proof.value_luna != RATING_PRICE_LUNA
        || proof.data != expected_memo
    {
        return Err(RatingError::TxMismatch);
    }
    if !proof.mined {
        return Err(RatingError::TxPending);
    }
    if !proof.success {
        return Err(RatingError::TxMismatch);
    }
    Ok(())
}

/// Computes the public rating summary (count, sum, 2-decimal rounded average,
/// and 1..=5 distribution). Hidden comments retain their star count in the
/// aggregate, matching Go `AdminHideRatingComment`.
pub fn aggregate_ratings(records: &[RatingRecord]) -> RatingSummary {
    let mut distribution = BTreeMap::new();
    for star in MIN_STARS..=MAX_STARS {
        distribution.insert(star, 0u64);
    }
    let mut count = 0u64;
    let mut sum = 0u64;
    for r in records {
        if (MIN_STARS..=MAX_STARS).contains(&r.stars) {
            count += 1;
            sum += u64::from(r.stars);
            *distribution.entry(r.stars).or_insert(0) += 1;
        }
    }
    let average = if count > 0 {
        ((sum as f64 / count as f64) * 100.0).round() / 100.0
    } else {
        0.0
    };
    RatingSummary {
        count,
        sum,
        average,
        distribution,
    }
}

/// Deterministic intent key binding `(buyer, recipient, memo)`.
pub fn rating_intent_key(buyer_address: &str, recipient: &str, memo: &str) -> String {
    format!(
        "{}|{}|{}",
        canonical_addr(buyer_address),
        canonical_addr(recipient),
        memo
    )
}

/// Self-contained in-memory rating workflow & moderation store.
#[derive(Debug, Clone)]
pub struct RatingService {
    recipient: String,
    fee_luna: u64,
    comments_enabled: bool,
    intents: HashMap<String, RatingIntent>,
    ratings: HashMap<(RatingKind, String), RatingRecord>,
    used_txs: HashSet<String>,
}

impl RatingService {
    pub fn new(recipient: impl Into<String>, fee_luna: u64, comments_enabled: bool) -> Self {
        Self {
            recipient: recipient.into(),
            fee_luna,
            comments_enabled,
            intents: HashMap::new(),
            ratings: HashMap::new(),
            used_txs: HashSet::new(),
        }
    }

    pub fn config(&self) -> RatingConfig {
        RatingConfig {
            enabled: !self.recipient.trim().is_empty(),
            recipient: self.recipient.clone(),
            value_luna: RATING_PRICE_LUNA,
            fee_luna: self.fee_luna,
            max_comment: MAX_COMMENT_LEN,
            max_ratings: MAX_RATINGS_PER_ORDER,
            comments_enabled: self.comments_enabled,
        }
    }

    pub fn set_comments_enabled(&mut self, enabled: bool) {
        self.comments_enabled = enabled;
    }

    /// Step 1: validate input and reserve a rating intent before wallet signing.
    pub fn create_intent(
        &mut self,
        req: &RatingIntentRequest,
        now: DateTime<Utc>,
    ) -> Result<RatingIntent, RatingError> {
        let stars = validate_stars(req.stars)?;
        let comment = normalize_memo_comment(&req.comment)?;
        if !comment.is_empty() && !self.comments_enabled {
            return Err(RatingError::CommentsDisabled);
        }
        if !req.delivered {
            return Err(RatingError::OrderNotDelivered);
        }
        let purchase_key = (req.kind, req.purchase_id.clone());
        if let Some(existing) = self.ratings.get(&purchase_key) {
            if existing.stars == stars && existing.comment == comment {
                return Err(RatingError::DuplicateRating);
            }
            if existing.edits >= MAX_RATINGS_PER_ORDER {
                return Err(RatingError::MaxRatingsReached);
            }
        }
        let memo = build_memo(stars, &comment)?;
        let key = rating_intent_key(&req.buyer_address, &self.recipient, &memo);
        if let Some(existing_intent) = self.intents.get(&key) {
            if existing_intent.kind != req.kind
                || existing_intent.purchase_id != req.purchase_id
                || existing_intent.user_id != req.user_id
            {
                return Err(RatingError::IntentBusy);
            }
            return Ok(existing_intent.clone());
        }
        let intent = RatingIntent {
            key: key.clone(),
            kind: req.kind,
            purchase_id: req.purchase_id.clone(),
            user_id: req.user_id.clone(),
            buyer_address: req.buyer_address.clone(),
            recipient: self.recipient.clone(),
            memo,
            value_luna: RATING_PRICE_LUNA,
            fee_luna: self.fee_luna,
            created_at: now,
        };
        self.intents.insert(key, intent.clone());
        Ok(intent)
    }

    /// Cancels a pending intent when the buyer declines signing in their wallet.
    pub fn cancel_intent(
        &mut self,
        intent_key: &str,
        kind: RatingKind,
        purchase_id: &str,
        user_id: &str,
    ) -> Result<(), RatingError> {
        let matches = self.intents.get(intent_key).is_some_and(|i| {
            i.kind == kind && i.purchase_id == purchase_id && i.user_id == user_id
        });
        if !matches {
            return Err(RatingError::IntentNotFound);
        }
        self.intents.remove(intent_key);
        Ok(())
    }

    /// Step 2: verify the on-chain transaction proof and persist the rating.
    pub fn confirm_rating(
        &mut self,
        intent_key: &str,
        proof: &RatingTxProof,
        now: DateTime<Utc>,
    ) -> Result<(RatingRecord, RatingSummary), RatingError> {
        let intent = self
            .intents
            .get(intent_key)
            .cloned()
            .ok_or(RatingError::IntentNotFound)?;

        let tx_key = proof.tx_hash.trim().to_ascii_lowercase();
        if self.used_txs.contains(&tx_key) {
            return Err(RatingError::TxAlreadyUsed);
        }

        verify_rating_tx(proof, &intent.buyer_address, &intent.recipient, &intent.memo)?;
        let (stars, comment) = parse_memo(&proof.data)?;
        if !comment.is_empty() && !self.comments_enabled {
            return Err(RatingError::CommentsDisabled);
        }

        let purchase_key = (intent.kind, intent.purchase_id.clone());
        let edits = match self.ratings.get(&purchase_key) {
            Some(existing) => {
                if existing.edits >= MAX_RATINGS_PER_ORDER {
                    return Err(RatingError::MaxRatingsReached);
                }
                existing.edits + 1
            }
            None => 1,
        };

        let record = RatingRecord {
            kind: intent.kind,
            purchase_id: intent.purchase_id.clone(),
            user_id: intent.user_id.clone(),
            buyer_address: intent.buyer_address.clone(),
            stars,
            comment,
            tx_hash: proof.tx_hash.clone(),
            edits,
            hidden: false,
            test_mode: false,
            rated_at: now,
        };

        self.used_txs.insert(tx_key);
        self.intents.remove(intent_key);
        self.ratings.insert(purchase_key, record.clone());
        Ok((record, self.summary()))
    }

    /// Admin moderation: hide or unhide a rating's comment while keeping stars
    /// in the aggregate summary.
    pub fn set_comment_hidden(
        &mut self,
        kind: RatingKind,
        purchase_id: &str,
        hidden: bool,
    ) -> Result<RatingRecord, RatingError> {
        let rec = self
            .ratings
            .get_mut(&(kind, purchase_id.to_string()))
            .ok_or(RatingError::NotFound)?;
        rec.hidden = hidden;
        Ok(rec.clone())
    }

    /// Public visible comments (excludes hidden and empty comments).
    pub fn public_comments(&self, limit: usize) -> Vec<PublicRatingComment> {
        let mut items: Vec<&RatingRecord> = self
            .ratings
            .values()
            .filter(|r| !r.hidden && !r.comment.is_empty())
            .collect();
        items.sort_by(|a, b| b.rated_at.cmp(&a.rated_at));
        items
            .into_iter()
            .take(limit)
            .map(|r| PublicRatingComment {
                stars: r.stars,
                comment: r.comment.clone(),
                at: r.rated_at,
                address: if r.buyer_address.is_empty() {
                    None
                } else {
                    Some(r.buyer_address.clone())
                },
                test_mode: r.test_mode,
            })
            .collect()
    }

    /// All ratings for admin moderation (including hidden ones).
    pub fn admin_list_ratings(&self) -> Vec<RatingRecord> {
        let mut items: Vec<RatingRecord> = self.ratings.values().cloned().collect();
        items.sort_by(|a, b| b.rated_at.cmp(&a.rated_at));
        items
    }

    /// Global rating summary across all saved ratings.
    pub fn summary(&self) -> RatingSummary {
        let all: Vec<RatingRecord> = self.ratings.values().cloned().collect();
        aggregate_ratings(&all)
    }
}

fn strip_blocked_html_elements(input: &str, tag: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let open_pat = format!("<{tag}");
    let close_pat = format!("</{tag}>");
    let mut out = String::with_capacity(input.len());
    let mut idx = 0usize;

    while idx < input.len() {
        if let Some(rel_start) = lower[idx..].find(&open_pat) {
            let start = idx + rel_start;
            out.push_str(&input[idx..start]);
            if let Some(rel_end) = lower[start..].find(&close_pat) {
                idx = start + rel_end + close_pat.len();
            } else {
                // Unclosed script/style tag: drop remainder.
                break;
            }
        } else {
            out.push_str(&input[idx..]);
            break;
        }
    }
    out
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for c in input.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn star_validation_bounds() {
        assert!(validate_stars(0).is_err());
        assert!(validate_stars(6).is_err());
        for s in 1..=5 {
            assert_eq!(validate_stars(s).unwrap(), s);
        }
    }

    #[test]
    fn sanitize_strips_html_scripts_and_controls() {
        let raw = "  <b>Great</b> <script>alert(1)</script> shop\x00\n\tfast  ";
        let clean = sanitize_comment(raw, MAX_COMMENT_LEN).unwrap();
        assert_eq!(clean, "Great shop fast");

        let memo = build_memo(5, raw).unwrap();
        assert_eq!(memo, "5 Great shop fast");
        assert_eq!(parse_memo(&memo).unwrap(), (5, "Great shop fast".to_string()));
    }

    #[test]
    fn comment_length_cap_enforced() {
        let long = "a".repeat(MAX_COMMENT_LEN + 1);
        assert!(matches!(
            sanitize_comment(&long, MAX_COMMENT_LEN),
            Err(RatingError::CommentTooLong { .. })
        ));
    }

    #[test]
    fn intent_confirm_moderation_and_summary_flow() {
        let mut svc = RatingService::new("NQ07 0000 0000 0000 0000 0000 0000 0000 0000", 0, true);
        let now = Utc::now();

        let req = RatingIntentRequest {
            kind: RatingKind::Quote,
            purchase_id: "q-1".into(),
            user_id: "u-1".into(),
            buyer_address: "NQ11 2222 3333 4444 5555 6666 7777 8888 9999".into(),
            stars: 5,
            comment: "fast delivery".into(),
            delivered: true,
        };
        let intent = svc.create_intent(&req, now).unwrap();
        assert_eq!(intent.memo, "5 fast delivery");

        // Unconfirmed tx returns TxPending.
        let mut proof = RatingTxProof {
            tx_hash: "a".repeat(64),
            from: "NQ99 0000 0000 0000 0000 0000 0000 0000 0000".into(),
            to: "NQ07 0000 0000 0000 0000 0000 0000 0000 0000".into(),
            value_luna: 1,
            data: intent.memo.clone(),
            mined: false,
            success: false,
            is_basic_account: false,
            signers: vec![req.buyer_address.clone()],
        };
        assert_eq!(
            svc.confirm_rating(&intent.key, &proof, now).unwrap_err(),
            RatingError::TxPending
        );

        // Confirmed HTLC/Nimiq Pay tx succeeds.
        proof.mined = true;
        proof.success = true;
        let (rec, summary) = svc.confirm_rating(&intent.key, &proof, now).unwrap();
        assert_eq!(rec.stars, 5);
        assert_eq!(summary.count, 1);
        assert_eq!(summary.average, 5.0);
        assert_eq!(svc.public_comments(10).len(), 1);

        // Hide comment: removed from public feed, stars remain in summary.
        svc.set_comment_hidden(RatingKind::Quote, "q-1", true)
            .unwrap();
        assert_eq!(svc.public_comments(10).len(), 0);
        assert_eq!(svc.summary().count, 1);

        // Unhide comment: restored to public feed.
        svc.set_comment_hidden(RatingKind::Quote, "q-1", false)
            .unwrap();
        assert_eq!(svc.public_comments(10).len(), 1);
    }
}
