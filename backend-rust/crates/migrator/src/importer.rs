//! Atomic, idempotent BadgerDB → SQLite WAL importer with dependency-ordered staging
//! and post-migration row-count checksum verification.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io::BufRead;

use chrono::{DateTime, Datelike, Utc};
use core_domain::{
    normalize_nimiq_address, ActivityItem, AdminUser, AuditEntry, CashbackCode, CashbackRecord,
    CatalogRules, EnvSetting, ExpiredPayoutAttempt, LightningChainProof, Lunas, Micros,
    NotificationPrefs, Order, PoolStakeLink, Quiz, QuizAward, QuizEntry, QuizPayoutConfig,
    QuizPrize, QuizQuestion, QuizQuestionText, QuizText, Quote, QuoteLine, Rating, RatingIntent,
    SupportMessage, SupportTicket, TestAccount, User,
};
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use serde::Deserialize;
use serde_json::Value;
use storage::{run_migrations, Storage, SCHEMA_TABLES};
use thiserror::Error;
use uuid::Uuid;

use crate::badger_dump::{read_badger_dump, BadgerRecord, DumpError};

const CATALOG_RULES_KV_KEY: &str = "meta:admin:catalog-rules";
const ENV_SETTING_KV_PREFIX: &str = "env:";
const NOTIF_PREFS_KV_PREFIX: &str = "notif_pref:";

/// Errors returned during BadgerDB → SQLite migration.
#[derive(Debug, Error)]
pub enum MigrationError {
    #[error(transparent)]
    Dump(#[from] DumpError),
    #[error("storage error: {0}")]
    Storage(#[from] core_domain::AppError),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("failed to decode BadgerDB record for key '{key}' (line {line}): {message}")]
    DecodeRecord {
        line: usize,
        key: String,
        message: String,
    },
    #[error("post-migration verification failed for table '{table}': expected at least {expected} rows, found {actual}")]
    VerificationMismatch {
        table: String,
        expected: u64,
        actual: u64,
    },
}

/// Options controlling a migration run.
#[derive(Debug, Clone, Default)]
pub struct MigrationOptions {
    /// When `true`, parses, validates, repairs, and stages all records in memory without
    /// mutating the target SQLite database.
    pub dry_run: bool,
}

/// Detailed migration & verification summary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationReport {
    pub dry_run: bool,
    pub records_read: u64,
    pub migrated_per_table: BTreeMap<String, u64>,
    pub repaired_utf8_count: u64,
    pub skipped_index_keys: u64,
    pub unknown_keys: Vec<String>,
    /// Post-migration `SELECT COUNT(*)` per SQLite table (populated when `dry_run == false`).
    pub sqlite_row_counts: BTreeMap<String, u64>,
    /// Deterministic checksum over `(table_name, row_count)` after commit.
    pub row_count_checksum: String,
}

impl MigrationReport {
    pub fn total_migrated(&self) -> u64 {
        self.migrated_per_table.values().sum()
    }
}

impl fmt::Display for MigrationReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "=== nimiqshop BadgerDB -> SQLite Migration Report ({}) ===",
            if self.dry_run { "DRY RUN" } else { "COMMITTED" }
        )?;
        writeln!(f, "Records read:         {}", self.records_read)?;
        writeln!(f, "Total rows migrated:  {}", self.total_migrated())?;
        writeln!(f, "Repaired UTF-8 count: {}", self.repaired_utf8_count)?;
        writeln!(f, "Skipped index keys:   {}", self.skipped_index_keys)?;
        writeln!(f, "Unknown keys:         {}", self.unknown_keys.len())?;

        writeln!(f, "\nMigrated per table:")?;
        for (table, count) in &self.migrated_per_table {
            writeln!(f, "  {table:<20} {count}")?;
        }

        if !self.unknown_keys.is_empty() {
            writeln!(f, "\nUnknown key samples (up to 10):")?;
            for k in self.unknown_keys.iter().take(10) {
                writeln!(f, "  - {k}")?;
            }
        }

        if !self.dry_run {
            writeln!(f, "\nPost-migration SQLite row-count verification:")?;
            for (table, count) in &self.sqlite_row_counts {
                if *count > 0 || self.migrated_per_table.contains_key(table) {
                    writeln!(f, "  {table:<20} {count} rows")?;
                }
            }
            writeln!(f, "Row-count checksum:   {}", self.row_count_checksum)?;
        }

        Ok(())
    }
}

/// Staged, dependency-ordered records ready for atomic insertion inside `BEGIN IMMEDIATE`.
#[derive(Default)]
struct StagedBatch {
    users: Vec<User>,
    quotes: Vec<Quote>,
    orders: Vec<Order>,
    ratings: Vec<Rating>,
    rating_intents: Vec<RatingIntent>,
    activity: Vec<ActivityItem>,
    cashback_ledger: Vec<CashbackRecord>,
    cashback_codes: Vec<CashbackCode>,
    quizzes: Vec<Quiz>,
    quiz_entries: Vec<QuizEntry>,
    support_tickets: Vec<SupportTicket>,
    support_messages: Vec<SupportMessage>,
    admin_users: Vec<AdminUser>,
    audit_log: Vec<AuditEntry>,
    kv_settings: Vec<(String, String, DateTime<Utc>, Option<String>)>,
    test_accounts: Vec<TestAccount>,
}

/// Runs the BadgerDB JSONL → SQLite WAL migration from any `BufRead` stream into `storage`.
///
/// All inserts execute atomically inside a single SQLite `BEGIN IMMEDIATE` transaction and
/// use idempotent upserts (`ON CONFLICT(...) DO UPDATE`), making re-runs completely safe.
pub fn migrate_from_reader<R: BufRead>(
    reader: R,
    storage: &Storage,
    options: &MigrationOptions,
) -> Result<MigrationReport, MigrationError> {
    let records = read_badger_dump(reader)?;
    migrate_records(&records, storage, options)
}

/// Migrates a slice of parsed [`BadgerRecord`]s into `storage`.
pub fn migrate_records(
    records: &[BadgerRecord],
    storage: &Storage,
    options: &MigrationOptions,
) -> Result<MigrationReport, MigrationError> {
    let mut report = MigrationReport {
        dry_run: options.dry_run,
        records_read: records.len() as u64,
        ..Default::default()
    };

    let mut staged = StagedBatch::default();
    let mut code_counter_shards: HashMap<String, (u32, u32, i64, i64)> = HashMap::new();

    for rec in records {
        report.repaired_utf8_count += rec.repaired_utf8_fields;
        classify_and_stage(rec, &mut staged, &mut code_counter_shards, &mut report)?;
    }

    // Fold any sharded Go cashback code counters (`ix:cb:code:ct:<code>:<shard>`) into codes.
    for code in &mut staged.cashback_codes {
        let norm = code.code.trim().to_ascii_uppercase();
        if let Some((committed, reserved, paid_usd, reserved_usd)) = code_counter_shards.get(&norm)
        {
            if code.committed == 0 {
                code.committed = *committed;
            }
            if code.reserved == 0 {
                code.reserved = *reserved;
            }
            if code.paid_usd.raw() == 0 {
                code.paid_usd = Micros(*paid_usd);
            }
            if code.reserved_usd.raw() == 0 {
                code.reserved_usd = Micros(*reserved_usd);
            }
        }
    }

    // Record planned migration counts per table.
    let poolstake_link_count: u64 = staged
        .users
        .iter()
        .map(|u| u.stake_addresses.len() as u64)
        .sum();
    // Synthesize public activity feed items and embedded ratings from Go quotes/orders.
    synthesize_activity_and_ratings(&mut staged);
    deduplicate_unique_keys(&mut staged);

    record_count(&mut report.migrated_per_table, "users", staged.users.len());
    if poolstake_link_count > 0 {
        report
            .migrated_per_table
            .insert("poolstake_links".to_string(), poolstake_link_count);
    }
    record_count(&mut report.migrated_per_table, "quotes", staged.quotes.len());
    record_count(&mut report.migrated_per_table, "orders", staged.orders.len());
    record_count(
        &mut report.migrated_per_table,
        "ratings",
        staged.ratings.len(),
    );
    record_count(
        &mut report.migrated_per_table,
        "rating_intents",
        staged.rating_intents.len(),
    );
    record_count(
        &mut report.migrated_per_table,
        "activity",
        staged.activity.len(),
    );
    record_count(
        &mut report.migrated_per_table,
        "cashback_ledger",
        staged.cashback_ledger.len(),
    );
    record_count(
        &mut report.migrated_per_table,
        "cashback_codes",
        staged.cashback_codes.len(),
    );
    record_count(
        &mut report.migrated_per_table,
        "quizzes",
        staged.quizzes.len(),
    );
    record_count(
        &mut report.migrated_per_table,
        "quiz_entries",
        staged.quiz_entries.len(),
    );
    record_count(
        &mut report.migrated_per_table,
        "support_tickets",
        staged.support_tickets.len(),
    );
    record_count(
        &mut report.migrated_per_table,
        "support_messages",
        staged.support_messages.len(),
    );
    record_count(
        &mut report.migrated_per_table,
        "admin_users",
        staged.admin_users.len(),
    );
    record_count(
        &mut report.migrated_per_table,
        "audit_log",
        staged.audit_log.len(),
    );
    record_count(
        &mut report.migrated_per_table,
        "kv_settings",
        staged.kv_settings.len(),
    );
    record_count(
        &mut report.migrated_per_table,
        "test_accounts",
        staged.test_accounts.len(),
    );

    if options.dry_run {
        return Ok(report);
    }

    let mut conn = storage.conn()?;
    run_migrations(&conn)?;

    // Execute the entire import atomically inside a single BEGIN IMMEDIATE transaction.
    {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        apply_staged_batch(&tx, &staged)?;
        tx.commit()?;
    }

    // Post-migration SQLite row-count verification & checksum.
    let (counts, checksum) = verify_sqlite_row_counts(&conn, &staged)?;
    report.sqlite_row_counts = counts;
    report.row_count_checksum = checksum;

    Ok(report)
}

fn record_count(map: &mut BTreeMap<String, u64>, table: &str, count: usize) {
    if count > 0 {
        map.insert(table.to_string(), count as u64);
    }
}

fn classify_and_stage(
    rec: &BadgerRecord,
    staged: &mut StagedBatch,
    code_counter_shards: &mut HashMap<String, (u32, u32, i64, i64)>,
    report: &mut MigrationReport,
) -> Result<(), MigrationError> {
    let key = rec.key.as_str();

    // 1. Users (`user:<id>` or Go `u:<id>`)
    if let Some(id) = key
        .strip_prefix("user:")
        .or_else(|| key.strip_prefix("u:"))
    {
        let dto: GoUserDto = decode_json(rec)?;
        staged.users.push(dto.into_domain(id));
        return Ok(());
    }

    // 2. Quotes (`quote:<id>` or Go `q:<id>`)
    if let Some(id) = key
        .strip_prefix("quote:")
        .or_else(|| key.strip_prefix("q:"))
    {
        let dto: GoQuoteDto = decode_json(rec)?;
        staged.quotes.push(dto.into_domain(id));
        return Ok(());
    }

    // 3. Orders (`order:<id>` or Go `o:<id>`)
    if let Some(id) = key
        .strip_prefix("order:")
        .or_else(|| key.strip_prefix("o:"))
    {
        let dto: GoOrderDto = decode_json(rec)?;
        staged.orders.push(dto.into_domain(id));
        return Ok(());
    }

    // 4. Ratings (`rating:<id>`, `ratingtx:<hash>`, `rating:watch:intent:<key>`)
    if let Some(intent_key) = key.strip_prefix("rating:watch:intent:") {
        let dto: GoRatingIntentDto = decode_json(rec)?;
        staged.rating_intents.push(dto.into_domain(intent_key));
        return Ok(());
    }
    if key.starts_with("rating:watch:") || key.starts_with("rating:history:") {
        report.skipped_index_keys += 1;
        return Ok(());
    }
    if key.starts_with("ratingtx:") {
        // In Go BadgerDB, `ratingtx:<tx_hash>` is a plain-string secondary index
        // pointing to `"order:<id>"` or `"quote:<id>"`, not a JSON object.
        if !rec.raw_text.trim_start().starts_with('{') {
            report.skipped_index_keys += 1;
            return Ok(());
        }
        let id = key.strip_prefix("ratingtx:").unwrap_or(key);
        let dto: GoRatingDto = decode_json(rec)?;
        staged.ratings.push(dto.into_domain(id));
        return Ok(());
    }
    if let Some(id) = key.strip_prefix("rating:") {
        let dto: GoRatingDto = decode_json(rec)?;
        staged.ratings.push(dto.into_domain(id));
        return Ok(());
    }

    // 5. Activity (`activity:<id>`)
    if let Some(id) = key.strip_prefix("activity:") {
        let dto: GoActivityDto = decode_json(rec)?;
        staged.activity.push(dto.into_domain(id));
        return Ok(());
    }

    // 6. Cashback codes (`cashback_code:<code>` or `cbcode:<code>`)
    if let Some(code_key) = key
        .strip_prefix("cashback_code:")
        .or_else(|| key.strip_prefix("cbcode:"))
    {
        let dto: GoCashbackCodeDto = decode_json(rec)?;
        staged.cashback_codes.push(dto.into_domain(code_key));
        return Ok(());
    }

    // 7. Cashback ledger (`cashback:<id>` or Go `cb:<id>`)
    if let Some(id) = key
        .strip_prefix("cashback:")
        .or_else(|| key.strip_prefix("cb:"))
    {
        let dto: GoCashbackDto = decode_json(rec)?;
        staged.cashback_ledger.push(dto.into_domain(id));
        return Ok(());
    }

    // 8. Quiz entries (`quiz_entry:<comp>:<user>` or Go `quiz:a:<comp>:<user>`)
    if let Some(rest) = key
        .strip_prefix("quiz_entry:")
        .or_else(|| key.strip_prefix("quiz:a:"))
    {
        let dto: GoQuizEntryDto = decode_json(rec)?;
        staged.quiz_entries.push(dto.into_domain(rest));
        return Ok(());
    }
    if key.starts_with("quiz:ix:") {
        report.skipped_index_keys += 1;
        return Ok(());
    }

    // 9. Quizzes (`quiz:c:<id>` or `quiz:<id>`)
    if let Some(id) = key
        .strip_prefix("quiz:c:")
        .or_else(|| key.strip_prefix("quiz:"))
    {
        let dto: GoQuizDto = decode_json(rec)?;
        staged.quizzes.push(dto.into_domain(id));
        return Ok(());
    }

    // 10. Support tickets (`support:ticket:<id>` or Go `st:<id>`)
    if let Some(id) = key
        .strip_prefix("support:ticket:")
        .or_else(|| key.strip_prefix("st:"))
    {
        let dto: GoSupportTicketDto = decode_json(rec)?;
        staged.support_tickets.push(dto.into_domain(id));
        return Ok(());
    }

    // 11. Support messages (`support:msg:<id>` or Go `stm:<id>`)
    if let Some(id) = key
        .strip_prefix("support:msg:")
        .or_else(|| key.strip_prefix("stm:"))
    {
        let dto: GoSupportMessageDto = decode_json(rec)?;
        staged.support_messages.push(dto.into_domain(id));
        return Ok(());
    }

    // 12. Test accounts (`test_account:<addr>` or Go `admin:test_accounts`)
    if key == "admin:test_accounts" {
        let list: Vec<GoTestAccountDto> = decode_json(rec)?;
        for item in list {
            if !item.address.trim().is_empty() {
                staged.test_accounts.push(item.into_domain(""));
            }
        }
        return Ok(());
    }
    if let Some(addr) = key.strip_prefix("test_account:") {
        let dto: GoTestAccountDto = decode_json(rec)?;
        staged.test_accounts.push(dto.into_domain(addr));
        return Ok(());
    }

    // 13. Admin users (`admin:<id>` or Go `au:<id>`)
    if let Some(id) = key
        .strip_prefix("admin:")
        .or_else(|| key.strip_prefix("au:"))
    {
        let dto: GoAdminUserDto = decode_json(rec)?;
        staged.admin_users.push(dto.into_domain(id));
        return Ok(());
    }

    // 14. Audit log (`audit:<id>` or Go `ae:<id>`)
    if let Some(id) = key
        .strip_prefix("audit:")
        .or_else(|| key.strip_prefix("ae:"))
    {
        let dto: GoAuditEntryDto = decode_json(rec)?;
        staged.audit_log.push(dto.into_domain(id));
        return Ok(());
    }

    // 15. Environment overrides (`env:<KEY>`) -> `kv_settings`
    if let Some(env_key) = key.strip_prefix("env:") {
        let setting = decode_env_setting(rec, env_key)?;
        let json = serde_json::to_string(&setting).unwrap_or_else(|_| "{}".to_string());
        staged.kv_settings.push((
            format!("{ENV_SETTING_KV_PREFIX}{}", setting.key),
            json,
            setting.updated_at.unwrap_or_else(Utc::now),
            setting.updated_by.clone(),
        ));
        return Ok(());
    }

    // 16. Catalog visibility rules (`catrules` or Go `meta:admin:catalog-rules`) -> `kv_settings`
    if key == "catrules" || key == CATALOG_RULES_KV_KEY {
        let mut rules: CatalogRules = decode_json(rec)?;
        rules.normalize();
        let updated_at = rules.updated_at.unwrap_or_else(Utc::now);
        let updated_by = rules.updated_by.clone();
        let json = serde_json::to_string(&rules).unwrap_or_else(|_| "{}".to_string());
        staged.kv_settings.push((
            CATALOG_RULES_KV_KEY.to_string(),
            json,
            updated_at,
            updated_by,
        ));
        return Ok(());
    }

    // 17. Notification preferences (`notify_prefs:<user_id>`, `notifpref:<user_id>`, `notif_pref:<user_id>`)
    if let Some(user_id) = key
        .strip_prefix("notify_prefs:")
        .or_else(|| key.strip_prefix("notifpref:"))
        .or_else(|| key.strip_prefix("notif_pref:"))
    {
        let dto: GoNotifyPrefsDto = decode_json(rec)?;
        let prefs = dto.into_domain(user_id);
        let json = serde_json::to_string(&prefs).unwrap_or_else(|_| "{}".to_string());
        staged.kv_settings.push((
            format!("{NOTIF_PREFS_KV_PREFIX}{}", prefs.user_id),
            json,
            prefs.updated_at,
            Some(prefs.user_id.clone()),
        ));
        return Ok(());
    }

    // 18. Go sharded cashback code counters (`ix:cb:code:ct:<code>:<shard>`)
    if let Some(rest) = key.strip_prefix("ix:cb:code:ct:") {
        if let Some((code, _shard)) = rest.rsplit_once(':') {
            if let Ok(counter) = decode_json::<GoCodeCounterDto>(rec) {
                let entry = code_counter_shards
                    .entry(code.trim().to_ascii_uppercase())
                    .or_insert((0, 0, 0, 0));
                entry.0 = entry.0.saturating_add(counter.committed);
                entry.1 = entry.1.saturating_add(counter.reserved);
                entry.2 = entry.2.saturating_add(counter.paid_usd);
                entry.3 = entry.3.saturating_add(counter.reserved_usd);
            }
        }
        report.skipped_index_keys += 1;
        return Ok(());
    }

    // 19. Go metadata keys (`meta:*`) -> preserve in `kv_settings`
    if key.starts_with("meta:") {
        let val_json = rec
            .json_value
            .as_ref()
            .and_then(|v| serde_json::to_string(v).ok())
            .unwrap_or_else(|| serde_json::to_string(&rec.raw_text).unwrap_or_default());
        staged.kv_settings.push((
            key.to_string(),
            val_json,
            Utc::now(),
            Some("migrator".to_string()),
        ));
        return Ok(());
    }

    // 20. Known BadgerDB secondary index / lock / ephemeral keys replaced natively by SQLite
    if is_known_badger_index_key(key) {
        report.skipped_index_keys += 1;
        return Ok(());
    }

    // 21. Unrecognized key
    report.unknown_keys.push(key.to_string());
    Ok(())
}

fn is_known_badger_index_key(key: &str) -> bool {
    const INDEX_PREFIXES: &[&str] = &[
        "ix:",
        "lock:",
        "alf:",
        "as:",
        "sw:",
        "sl:",
        "es:",
        "sr:",
        "sg:",
        "esg:",
        "esc:",
        "notifsent:",
        "meta:notif:",
        "meta:rating_comments_off",
        "meta:stake_group_migrated",
        "blocking_index:",
        "quiz:pay-user:",
    ];
    INDEX_PREFIXES.iter().any(|p| key.starts_with(p))
}

fn synthesize_activity_and_ratings(staged: &mut StagedBatch) {
    use std::collections::HashSet;

    let synth_activity = staged.activity.is_empty();
    let synth_ratings = staged.ratings.is_empty();
    if !synth_activity && !synth_ratings {
        return;
    }

    let user_addr: HashMap<String, String> = staged
        .users
        .iter()
        .map(|u| (u.id.clone(), normalize_nimiq_address(&u.nimiq_address)))
        .collect();

    let mut seen_activity_refs: HashSet<String> = staged
        .activity
        .iter()
        .map(|a| format!("{}:{}", a.kind, a.ref_id))
        .collect();

    let mut seen_rating_targets: HashSet<String> = staged
        .ratings
        .iter()
        .map(|r| format!("{}:{}", r.kind, r.target_id))
        .collect();

    let is_completed = |st: &str| {
        matches!(
            st.to_ascii_lowercase().as_str(),
            "fulfilled" | "delivered" | "completed"
        )
    };

    for q in &staged.quotes {
        let addr = user_addr.get(&q.user_id).cloned().filter(|s| !s.is_empty());
        if synth_activity && is_completed(&q.status) {
            let ref_key = format!("quote:{}", q.id);
            if seen_activity_refs.insert(ref_key) {
                staged.activity.push(ActivityItem {
                    id: deterministic_id("act", &["quote", &q.id]),
                    user_id: q.user_id.clone(),
                    kind: "quote".to_string(),
                    ref_id: q.id.clone(),
                    product_id: q.product_id.clone(),
                    amount_usd: q.product_usd,
                    estimated_nim: q.estimated_nim,
                    status: q.status.clone(),
                    anonymous: q.anonymous,
                    test_mode: q.test_mode,
                    address: if q.anonymous { None } else { addr.clone() },
                    created_at: q.updated_at,
                    metadata: q.product_country.as_ref().map(|c| {
                        serde_json::json!({
                            "country": c,
                            "denomination": q.denomination,
                            "quantity": q.quantity,
                        })
                    }),
                });
            }
        }
        if synth_ratings && q.rating > 0 {
            let rk = format!("quote:{}", q.id);
            if seen_rating_targets.insert(rk) {
                staged.ratings.push(Rating {
                    id: deterministic_id("rat", &["quote", &q.id]),
                    kind: "quote".to_string(),
                    target_id: q.id.clone(),
                    user_id: q.user_id.clone(),
                    stars: q.rating.min(5),
                    comment: q.rating_comment.clone(),
                    tx_hash: q
                        .rating_tx
                        .clone()
                        .unwrap_or_else(|| deterministic_id("rtx", &["quote", &q.id])),
                    hidden: q.rating_comment_hidden,
                    test_mode: q.test_mode,
                    anonymous: q.anonymous,
                    address: if q.anonymous { None } else { addr.clone() },
                    product: Some(q.product_id.clone()),
                    created_at: q.rated_at.unwrap_or(q.updated_at),
                });
            }
        }
    }

    for o in &staged.orders {
        let addr = user_addr.get(&o.user_id).cloned().filter(|s| !s.is_empty());
        if synth_activity && is_completed(&o.status) {
            let ref_key = format!("order:{}", o.id);
            if seen_activity_refs.insert(ref_key) {
                staged.activity.push(ActivityItem {
                    id: deterministic_id("act", &["order", &o.id]),
                    user_id: o.user_id.clone(),
                    kind: "order".to_string(),
                    ref_id: o.id.clone(),
                    product_id: o.product_id.clone(),
                    amount_usd: o.price_usd,
                    estimated_nim: None,
                    status: o.status.clone(),
                    anonymous: o.anonymous,
                    test_mode: false,
                    address: if o.anonymous { None } else { addr.clone() },
                    created_at: o.updated_at,
                    metadata: Some(serde_json::json!({
                        "category_id": o.category_id,
                        "quantity": o.quantity,
                    })),
                });
            }
        }
        if synth_ratings && o.rating > 0 {
            let rk = format!("order:{}", o.id);
            if seen_rating_targets.insert(rk) {
                staged.ratings.push(Rating {
                    id: deterministic_id("rat", &["order", &o.id]),
                    kind: "order".to_string(),
                    target_id: o.id.clone(),
                    user_id: o.user_id.clone(),
                    stars: o.rating.min(5),
                    comment: o.rating_comment.clone(),
                    tx_hash: o
                        .rating_tx
                        .clone()
                        .unwrap_or_else(|| deterministic_id("rtx", &["order", &o.id])),
                    hidden: o.rating_comment_hidden,
                    test_mode: false,
                    anonymous: o.anonymous,
                    address: if o.anonymous { None } else { addr.clone() },
                    product: Some(o.product_id.clone()),
                    created_at: o.rated_at.unwrap_or(o.updated_at),
                });
            }
        }
    }
}

/// Normalizes empty/duplicate values on columns backed by SQLite `UNIQUE` constraints
/// so legacy Go BadgerDB records (where uniqueness was scoped per-user or allowed
/// empty strings / adjustment rows) migrate 100% losslessly without constraint failures.
fn deduplicate_unique_keys(staged: &mut StagedBatch) {
    use std::collections::HashSet;

    // 1. users.nimiq_address (NOT NULL UNIQUE)
    let mut seen_user_addr: HashSet<String> = HashSet::new();
    for u in &mut staged.users {
        let norm = normalize_nimiq_address(&u.nimiq_address);
        let base = if norm.is_empty() {
            format!("LEGACY-EMPTY-{}", u.id)
        } else {
            norm
        };
        if seen_user_addr.insert(base.clone()) {
            u.nimiq_address = base;
        } else {
            let unique = format!("{base}#dup-{}", u.id);
            seen_user_addr.insert(unique.clone());
            u.nimiq_address = unique;
        }
    }

    // 2. quotes.idempotency_key (nullable UNIQUE)
    let mut seen_quote_idem: HashSet<String> = HashSet::new();
    for q in &mut staged.quotes {
        match q.idempotency_key.as_deref().map(str::trim) {
            None | Some("") => {
                q.idempotency_key = None;
            }
            Some(k) => {
                let k_owned = k.to_string();
                if seen_quote_idem.insert(k_owned.clone()) {
                    q.idempotency_key = Some(k_owned);
                } else {
                    let unique = format!("{k_owned}#{}", q.id);
                    seen_quote_idem.insert(unique.clone());
                    q.idempotency_key = Some(unique);
                }
            }
        }
    }

    // 3. orders.idempotency_key (NOT NULL UNIQUE)
    let mut seen_order_idem: HashSet<String> = HashSet::new();
    for o in &mut staged.orders {
        let trimmed = o.idempotency_key.trim();
        let base = if trimmed.is_empty() {
            format!("legacy-order-{}", o.id)
        } else {
            trimmed.to_string()
        };
        if seen_order_idem.insert(base.clone()) {
            o.idempotency_key = base;
        } else {
            let unique = format!("{base}#{}", o.id);
            seen_order_idem.insert(unique.clone());
            o.idempotency_key = unique;
        }
    }

    // 4. ratings.tx_hash (NOT NULL UNIQUE)
    let mut seen_rating_tx: HashSet<String> = HashSet::new();
    for r in &mut staged.ratings {
        let base = if r.tx_hash.trim().is_empty() {
            format!("legacy-rating-{}", r.id)
        } else {
            r.tx_hash.trim().to_string()
        };
        if seen_rating_tx.insert(base.clone()) {
            r.tx_hash = base;
        } else {
            let unique = format!("{base}#{}", r.id);
            seen_rating_tx.insert(unique.clone());
            r.tx_hash = unique;
        }
    }

    // 5. cashback_ledger.quote_id (NOT NULL UNIQUE)
    let mut seen_cb_quote: HashSet<String> = HashSet::new();
    for cb in &mut staged.cashback_ledger {
        let base = if cb.quote_id.trim().is_empty() {
            format!("legacy-cb-{}", cb.id)
        } else {
            cb.quote_id.trim().to_string()
        };
        if seen_cb_quote.insert(base.clone()) {
            cb.quote_id = base;
        } else {
            let unique = format!("{base}#{}", cb.id);
            seen_cb_quote.insert(unique.clone());
            cb.quote_id = unique;
        }
    }

    // 6. admin_users.username_lower (NOT NULL UNIQUE)
    let mut seen_admin_user: HashSet<String> = HashSet::new();
    for a in &mut staged.admin_users {
        let base = if a.username.trim().is_empty() {
            format!("legacy-admin-{}", a.id)
        } else {
            a.username.trim().to_string()
        };
        let lower = base.to_ascii_lowercase();
        if seen_admin_user.insert(lower) {
            a.username = base;
        } else {
            let unique = format!("{base}-{}", a.id);
            seen_admin_user.insert(unique.to_ascii_lowercase());
            a.username = unique;
        }
    }
}

fn apply_staged_batch(tx: &Transaction<'_>, staged: &StagedBatch) -> Result<(), MigrationError> {
    // Pass 1: Independent parent tables (users, poolstake_links, quotes, orders, ratings,
    // rating_intents, activity, cashback_ledger, cashback_codes, quizzes, support_tickets,
    // admin_users, audit_log, kv_settings, test_accounts).

    for u in &staged.users {
        let addr = normalize_nimiq_address(&u.nimiq_address);
        tx.execute(
            "INSERT INTO users (id, nimiq_address, last_ip, last_country, last_seen_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                nimiq_address = excluded.nimiq_address,
                last_ip = excluded.last_ip,
                last_country = excluded.last_country,
                last_seen_at = excluded.last_seen_at,
                created_at = excluded.created_at",
            params![
                u.id,
                addr,
                u.last_ip,
                u.last_country,
                u.last_seen_at.map(fmt_dt),
                fmt_dt(u.created_at),
            ],
        )?;

        for link in &u.stake_addresses {
            let norm_stake = normalize_nimiq_address(&link.stake_address);
            if norm_stake.is_empty() {
                continue;
            }
            let link_id = link
                .id
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| deterministic_id("psl", &[&u.id, &norm_stake]));
            tx.execute(
                "INSERT INTO poolstake_links (id, user_id, stake_address, linked_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(user_id, stake_address) DO UPDATE SET
                    linked_at = excluded.linked_at",
                params![link_id, u.id, norm_stake, fmt_dt(link.linked_at)],
            )?;
        }
    }

    for q in &staged.quotes {
        let data_json = serde_json::to_string(q).unwrap_or_else(|_| "{}".to_string());
        tx.execute(
            "INSERT INTO quotes (
                id, user_id, idempotency_key, supplier_order_id, status,
                product_id, product_country, product_usd_micros, payment_method,
                cashback_code, cashback_code_bps, test_mode, anonymous,
                rating, rating_tx, expires_at, paid_at, delivered_at,
                created_at, updated_at, data_json
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9,
                ?10, ?11, ?12, ?13,
                ?14, ?15, ?16, ?17, ?18,
                ?19, ?20, ?21
             )
             ON CONFLICT(id) DO UPDATE SET
                user_id = excluded.user_id,
                idempotency_key = excluded.idempotency_key,
                supplier_order_id = excluded.supplier_order_id,
                status = excluded.status,
                product_id = excluded.product_id,
                product_country = excluded.product_country,
                product_usd_micros = excluded.product_usd_micros,
                payment_method = excluded.payment_method,
                cashback_code = excluded.cashback_code,
                cashback_code_bps = excluded.cashback_code_bps,
                test_mode = excluded.test_mode,
                anonymous = excluded.anonymous,
                rating = excluded.rating,
                rating_tx = excluded.rating_tx,
                expires_at = excluded.expires_at,
                paid_at = excluded.paid_at,
                delivered_at = excluded.delivered_at,
                created_at = excluded.created_at,
                updated_at = excluded.updated_at,
                data_json = excluded.data_json",
            params![
                q.id,
                q.user_id,
                q.idempotency_key,
                q.supplier_order_id,
                q.status,
                q.product_id,
                q.product_country,
                q.product_usd.raw(),
                q.payment_method,
                q.cashback_code,
                q.cashback_code_bps,
                bool_to_int(q.test_mode),
                bool_to_int(q.anonymous),
                q.rating,
                q.rating_tx,
                fmt_dt(q.expires_at),
                q.paid_at.map(fmt_dt),
                q.delivered_at.map(fmt_dt),
                fmt_dt(q.created_at),
                fmt_dt(q.updated_at),
                data_json,
            ],
        )?;
    }

    for o in &staged.orders {
        let data_json = serde_json::to_string(o).unwrap_or_else(|_| "{}".to_string());
        tx.execute(
            "INSERT INTO orders (
                id, user_id, idempotency_key, supplier_order_id, kind, category_id,
                product_id, quantity, price_usd_micros, status, anonymous, rating,
                rating_tx, created_at, updated_at, paid_at, delivered_at, data_json
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, ?10, ?11, ?12,
                ?13, ?14, ?15, ?16, ?17, ?18
             )
             ON CONFLICT(id) DO UPDATE SET
                user_id = excluded.user_id,
                idempotency_key = excluded.idempotency_key,
                supplier_order_id = excluded.supplier_order_id,
                kind = excluded.kind,
                category_id = excluded.category_id,
                product_id = excluded.product_id,
                quantity = excluded.quantity,
                price_usd_micros = excluded.price_usd_micros,
                status = excluded.status,
                anonymous = excluded.anonymous,
                rating = excluded.rating,
                rating_tx = excluded.rating_tx,
                created_at = excluded.created_at,
                updated_at = excluded.updated_at,
                paid_at = excluded.paid_at,
                delivered_at = excluded.delivered_at,
                data_json = excluded.data_json",
            params![
                o.id,
                o.user_id,
                o.idempotency_key,
                o.supplier_order_id,
                o.kind,
                o.category_id,
                o.product_id,
                o.quantity,
                o.price_usd.raw(),
                o.status,
                bool_to_int(o.anonymous),
                o.rating,
                o.rating_tx,
                fmt_dt(o.created_at),
                fmt_dt(o.updated_at),
                o.paid_at.map(fmt_dt),
                o.delivered_at.map(fmt_dt),
                data_json,
            ],
        )?;
    }

    for r in &staged.ratings {
        tx.execute(
            "INSERT INTO ratings (
                id, kind, target_id, user_id, stars, comment, tx_hash,
                hidden, test_mode, anonymous, address, product, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET
                kind = excluded.kind,
                target_id = excluded.target_id,
                user_id = excluded.user_id,
                stars = excluded.stars,
                comment = excluded.comment,
                tx_hash = excluded.tx_hash,
                hidden = excluded.hidden,
                test_mode = excluded.test_mode,
                anonymous = excluded.anonymous,
                address = excluded.address,
                product = excluded.product,
                created_at = excluded.created_at",
            params![
                r.id,
                r.kind,
                r.target_id,
                r.user_id,
                r.stars.clamp(1, 5),
                r.comment,
                r.tx_hash,
                bool_to_int(r.hidden),
                bool_to_int(r.test_mode),
                bool_to_int(r.anonymous),
                r.address,
                r.product,
                fmt_dt(r.created_at),
            ],
        )?;
    }

    for ri in &staged.rating_intents {
        tx.execute(
            "INSERT INTO rating_intents (intent_key, kind, target_id, user_id, buyer, recipient, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(intent_key) DO UPDATE SET
                kind = excluded.kind,
                target_id = excluded.target_id,
                user_id = excluded.user_id,
                buyer = excluded.buyer,
                recipient = excluded.recipient,
                created_at = excluded.created_at",
            params![
                ri.intent_key,
                ri.kind,
                ri.target_id,
                ri.user_id,
                ri.buyer,
                ri.recipient,
                fmt_dt(ri.created_at),
            ],
        )?;
    }

    for a in &staged.activity {
        let data_json = a
            .metadata
            .as_ref()
            .and_then(|m| serde_json::to_string(m).ok());
        tx.execute(
            "INSERT INTO activity (
                id, user_id, kind, ref_id, product_id, amount_usd_micros,
                estimated_nim, status, anonymous, test_mode, address, created_at, data_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET
                user_id = excluded.user_id,
                kind = excluded.kind,
                ref_id = excluded.ref_id,
                product_id = excluded.product_id,
                amount_usd_micros = excluded.amount_usd_micros,
                estimated_nim = excluded.estimated_nim,
                status = excluded.status,
                anonymous = excluded.anonymous,
                test_mode = excluded.test_mode,
                address = excluded.address,
                created_at = excluded.created_at,
                data_json = excluded.data_json",
            params![
                a.id,
                a.user_id,
                a.kind,
                a.ref_id,
                a.product_id,
                a.amount_usd.raw(),
                a.estimated_nim,
                a.status,
                bool_to_int(a.anonymous),
                bool_to_int(a.test_mode),
                a.address,
                fmt_dt(a.created_at),
                data_json,
            ],
        )?;
    }

    for cb in &staged.cashback_ledger {
        let data_json = serde_json::to_string(cb).unwrap_or_else(|_| "{}".to_string());
        tx.execute(
            "INSERT INTO cashback_ledger (
                id, quote_id, user_id, recipient, product_id, bps, amount_luna,
                boost_luna, status, cashback_code, cashback_destination, tx_hash,
                test_mode, created_at, updated_at, paid_at, data_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
             ON CONFLICT(id) DO UPDATE SET
                quote_id = excluded.quote_id,
                user_id = excluded.user_id,
                recipient = excluded.recipient,
                product_id = excluded.product_id,
                bps = excluded.bps,
                amount_luna = excluded.amount_luna,
                boost_luna = excluded.boost_luna,
                status = excluded.status,
                cashback_code = excluded.cashback_code,
                cashback_destination = excluded.cashback_destination,
                tx_hash = excluded.tx_hash,
                test_mode = excluded.test_mode,
                created_at = excluded.created_at,
                updated_at = excluded.updated_at,
                paid_at = excluded.paid_at,
                data_json = excluded.data_json",
            params![
                cb.id,
                cb.quote_id,
                cb.user_id,
                cb.recipient,
                cb.product_id,
                cb.bps,
                cb.amount_luna.raw(),
                cb.boost_luna.raw(),
                cb.status,
                cb.cashback_code,
                cb.cashback_destination,
                cb.tx_hash,
                bool_to_int(cb.test_mode),
                fmt_dt(cb.created_at),
                fmt_dt(cb.updated_at),
                cb.paid_at.map(fmt_dt),
                data_json,
            ],
        )?;
    }

    for code in &staged.cashback_codes {
        let norm_code = code.code.trim().to_ascii_uppercase();
        let mut normalized = code.clone();
        normalized.code = norm_code.clone();
        let rules_json = serde_json::to_string(&normalized).unwrap_or_else(|_| "{}".to_string());
        tx.execute(
            "INSERT INTO cashback_codes (
                code, cashback_bps, max_order_usd_micros, max_uses_total, max_uses_per_user,
                max_total_cashback_usd_micros, committed, reserved, paid_usd_micros,
                reserved_usd_micros, expires_at, enabled, rules_json, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(code) DO UPDATE SET
                cashback_bps = excluded.cashback_bps,
                max_order_usd_micros = excluded.max_order_usd_micros,
                max_uses_total = excluded.max_uses_total,
                max_uses_per_user = excluded.max_uses_per_user,
                max_total_cashback_usd_micros = excluded.max_total_cashback_usd_micros,
                committed = excluded.committed,
                reserved = excluded.reserved,
                paid_usd_micros = excluded.paid_usd_micros,
                reserved_usd_micros = excluded.reserved_usd_micros,
                expires_at = excluded.expires_at,
                enabled = excluded.enabled,
                rules_json = excluded.rules_json,
                updated_at = excluded.updated_at",
            params![
                norm_code,
                normalized.cashback_bps,
                normalized.max_order_usd.raw(),
                normalized.max_uses_total,
                normalized.max_uses_per_user,
                normalized.max_total_cashback_usd.raw(),
                normalized.committed,
                normalized.reserved,
                normalized.paid_usd.raw(),
                normalized.reserved_usd.raw(),
                normalized.expires_at.map(fmt_dt),
                bool_to_int(normalized.enabled),
                rules_json,
                fmt_dt(normalized.updated_at),
            ],
        )?;
    }

    for quiz in &staged.quizzes {
        let data_json = serde_json::to_string(quiz).unwrap_or_else(|_| "{}".to_string());
        tx.execute(
            "INSERT INTO quizzes (
                id, title, status, starts_at, ends_at, participants,
                created_at, updated_at, data_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                status = excluded.status,
                starts_at = excluded.starts_at,
                ends_at = excluded.ends_at,
                participants = excluded.participants,
                created_at = excluded.created_at,
                updated_at = excluded.updated_at,
                data_json = excluded.data_json",
            params![
                quiz.id,
                quiz.title,
                quiz.status,
                fmt_dt(quiz.starts_at),
                fmt_dt(quiz.ends_at),
                quiz.participants,
                fmt_dt(quiz.created_at),
                fmt_dt(quiz.updated_at),
                data_json,
            ],
        )?;
    }

    for t in &staged.support_tickets {
        tx.execute(
            "INSERT INTO support_tickets (
                id, user_id, user_address, order_id, order_kind, product_id,
                subject, status, last_message_snippet, last_message_by,
                message_count, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET
                user_id = excluded.user_id,
                user_address = excluded.user_address,
                order_id = excluded.order_id,
                order_kind = excluded.order_kind,
                product_id = excluded.product_id,
                subject = excluded.subject,
                status = excluded.status,
                last_message_snippet = excluded.last_message_snippet,
                last_message_by = excluded.last_message_by,
                message_count = excluded.message_count,
                created_at = excluded.created_at,
                updated_at = excluded.updated_at",
            params![
                t.id,
                t.user_id,
                t.user_address,
                t.order_id,
                t.order_kind,
                t.product_id,
                t.subject,
                t.status,
                t.last_message_snippet,
                t.last_message_by,
                t.message_count,
                fmt_dt(t.created_at),
                fmt_dt(t.updated_at),
            ],
        )?;
    }

    for admin in &staged.admin_users {
        let username_lower = admin.username.trim().to_ascii_lowercase();
        tx.execute(
            "INSERT INTO admin_users (
                id, username_lower, username, password_hash, totp_secret, disabled, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
                username_lower = excluded.username_lower,
                username = excluded.username,
                password_hash = excluded.password_hash,
                totp_secret = excluded.totp_secret,
                disabled = excluded.disabled,
                created_at = excluded.created_at",
            params![
                admin.id,
                username_lower,
                admin.username.trim(),
                admin.password_hash,
                admin.totp_secret,
                bool_to_int(admin.disabled),
                fmt_dt(admin.created_at),
            ],
        )?;
    }

    for entry in &staged.audit_log {
        tx.execute(
            "INSERT INTO audit_log (id, admin_id, action, ip, user_agent, detail, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
                admin_id = excluded.admin_id,
                action = excluded.action,
                ip = excluded.ip,
                user_agent = excluded.user_agent,
                detail = excluded.detail,
                created_at = excluded.created_at",
            params![
                entry.id,
                entry.admin_id,
                entry.action,
                entry.ip,
                entry.user_agent,
                entry.detail,
                fmt_dt(entry.created_at),
            ],
        )?;
    }

    for (key, value_json, updated_at, updated_by) in &staged.kv_settings {
        tx.execute(
            "INSERT INTO kv_settings (key, value_json, updated_at, updated_by)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(key) DO UPDATE SET
                value_json = excluded.value_json,
                updated_at = excluded.updated_at,
                updated_by = excluded.updated_by",
            params![key, value_json, fmt_dt(*updated_at), updated_by],
        )?;
    }

    for acct in &staged.test_accounts {
        let norm = normalize_nimiq_address(&acct.address);
        if norm.is_empty() {
            continue;
        }
        tx.execute(
            "INSERT INTO test_accounts (address, label, added_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(address) DO UPDATE SET
                label = excluded.label,
                added_at = excluded.added_at",
            params![norm, acct.label, fmt_dt(acct.added_at)],
        )?;
    }

    // Pass 2: Foreign-key child tables (`quiz_entries` -> `quizzes`, `support_messages` -> `support_tickets`).

    for entry in &staged.quiz_entries {
        let answers_json = serde_json::to_string(&entry.answers).unwrap_or_else(|_| "[]".to_string());
        tx.execute(
            "INSERT INTO quiz_entries (
                competition_id, user_id, started_at, submitted_at, score,
                points_micros, prize_email, answers_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(competition_id, user_id) DO UPDATE SET
                started_at = excluded.started_at,
                submitted_at = excluded.submitted_at,
                score = excluded.score,
                points_micros = excluded.points_micros,
                prize_email = excluded.prize_email,
                answers_json = excluded.answers_json",
            params![
                entry.competition_id,
                entry.user_id,
                fmt_dt(entry.started_at),
                entry.submitted_at.map(fmt_dt),
                entry.score,
                entry.points_micros,
                entry.prize_email,
                answers_json,
            ],
        )?;
    }

    for msg in &staged.support_messages {
        tx.execute(
            "INSERT INTO support_messages (id, ticket_id, order_id, sender, sender_id, message, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
                ticket_id = excluded.ticket_id,
                order_id = excluded.order_id,
                sender = excluded.sender,
                sender_id = excluded.sender_id,
                message = excluded.message,
                created_at = excluded.created_at",
            params![
                msg.id,
                msg.ticket_id,
                msg.order_id,
                msg.sender,
                msg.sender_id,
                msg.message,
                fmt_dt(msg.created_at),
            ],
        )?;
    }

    Ok(())
}

/// Counts rows across all 21 schema tables after commit and computes a deterministic FNV-1a
/// 64-bit checksum over `(table, count)`.
fn verify_sqlite_row_counts(
    conn: &Connection,
    staged: &StagedBatch,
) -> Result<(BTreeMap<String, u64>, String), MigrationError> {
    let mut counts = BTreeMap::new();
    for &table in SCHEMA_TABLES {
        let sql = format!("SELECT COUNT(*) FROM {table}");
        let count: i64 = conn.query_row(&sql, [], |r| r.get(0))?;
        counts.insert(table.to_string(), count.max(0) as u64);
    }

    // Verify unique primary keys staged vs actual rows in SQLite.
    let expected_unique: [(&str, usize); 15] = [
        ("users", unique_count(staged.users.iter().map(|u| u.id.as_str()))),
        ("quotes", unique_count(staged.quotes.iter().map(|q| q.id.as_str()))),
        ("orders", unique_count(staged.orders.iter().map(|o| o.id.as_str()))),
        ("ratings", unique_count(staged.ratings.iter().map(|r| r.id.as_str()))),
        (
            "rating_intents",
            unique_count(staged.rating_intents.iter().map(|r| r.intent_key.as_str())),
        ),
        (
            "activity",
            unique_count(staged.activity.iter().map(|a| a.id.as_str())),
        ),
        (
            "cashback_ledger",
            unique_count(staged.cashback_ledger.iter().map(|c| c.id.as_str())),
        ),
        (
            "cashback_codes",
            unique_count(
                staged
                    .cashback_codes
                    .iter()
                    .map(|c| c.code.trim().to_ascii_uppercase()),
            ),
        ),
        ("quizzes", unique_count(staged.quizzes.iter().map(|q| q.id.as_str()))),
        (
            "quiz_entries",
            unique_count(
                staged
                    .quiz_entries
                    .iter()
                    .map(|e| format!("{}:{}", e.competition_id, e.user_id)),
            ),
        ),
        (
            "support_tickets",
            unique_count(staged.support_tickets.iter().map(|t| t.id.as_str())),
        ),
        (
            "support_messages",
            unique_count(staged.support_messages.iter().map(|m| m.id.as_str())),
        ),
        (
            "admin_users",
            unique_count(staged.admin_users.iter().map(|a| a.id.as_str())),
        ),
        (
            "audit_log",
            unique_count(staged.audit_log.iter().map(|a| a.id.as_str())),
        ),
        (
            "kv_settings",
            unique_count(staged.kv_settings.iter().map(|(k, _, _, _)| k.as_str())),
        ),
    ];

    for (table, expected) in expected_unique {
        let actual = *counts.get(table).unwrap_or(&0);
        if actual < expected as u64 {
            return Err(MigrationError::VerificationMismatch {
                table: table.to_string(),
                expected: expected as u64,
                actual,
            });
        }
    }

    // Deterministic FNV-1a 64-bit checksum over sorted table row counts.
    let mut hash: u64 = 0xcbf29ce484222325;
    for (table, count) in &counts {
        for b in table.as_bytes() {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= b'=' as u64;
        hash = hash.wrapping_mul(0x100000001b3);
        for b in count.to_le_bytes() {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }

    Ok((counts, format!("fnv64:{hash:016x}")))
}

fn unique_count<T: Eq + std::hash::Hash, I: IntoIterator<Item = T>>(iter: I) -> usize {
    let set: std::collections::HashSet<T> = iter.into_iter().collect();
    set.len()
}

fn decode_json<T: for<'de> Deserialize<'de>>(rec: &BadgerRecord) -> Result<T, MigrationError> {
    if let Some(ref val) = rec.json_value {
        serde_json::from_value(val.clone()).map_err(|e| MigrationError::DecodeRecord {
            line: rec.line_number,
            key: rec.key.clone(),
            message: e.to_string(),
        })
    } else {
        serde_json::from_str(&rec.raw_text).map_err(|e| MigrationError::DecodeRecord {
            line: rec.line_number,
            key: rec.key.clone(),
            message: e.to_string(),
        })
    }
}

fn decode_env_setting(rec: &BadgerRecord, key_from_prefix: &str) -> Result<EnvSetting, MigrationError> {
    if let Some(Value::Object(_)) = &rec.json_value {
        let dto: GoEnvOverrideDto = decode_json(rec)?;
        let key = if dto.key.trim().is_empty() {
            key_from_prefix.trim().to_string()
        } else {
            dto.key.trim().to_string()
        };
        return Ok(EnvSetting {
            key,
            value: dto.value,
            updated_at: dto.updated_at.as_deref().and_then(parse_go_dt_opt),
            updated_by: non_empty_opt(dto.updated_by),
        });
    }
    Ok(EnvSetting {
        key: key_from_prefix.trim().to_string(),
        value: rec.raw_text.clone(),
        updated_at: Some(Utc::now()),
        updated_by: Some("migrator".to_string()),
    })
}

fn fmt_dt(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

fn parse_go_dt_opt(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let dt = DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|d| d.with_timezone(&Utc))?;
    // Go's zero `time.Time` serializes as "0001-01-01T00:00:00Z".
    if dt.year() <= 1 {
        return None;
    }
    Some(dt)
}

fn parse_go_dt_or_now(raw: Option<&str>) -> DateTime<Utc> {
    raw.and_then(parse_go_dt_opt).unwrap_or_else(Utc::now)
}

fn non_empty_opt(s: Option<String>) -> Option<String> {
    s.and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn bool_to_int(b: bool) -> i64 {
    if b { 1 } else { 0 }
}

fn deterministic_id(prefix: &str, parts: &[&str]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in parts {
        for b in part.as_bytes() {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= b':' as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{prefix}_{hash:016x}")
}

/// Converts a Go JSON USD field that may be either integer `Micros` OR floating-point dollars.
fn parse_micros_from_value(v: Option<&Value>, assume_dollars_if_float: bool) -> Micros {
    let Some(val) = v else {
        return Micros::ZERO;
    };
    if let Some(i) = val.as_i64() {
        if assume_dollars_if_float && i.abs() < 100_000 {
            return Micros(i.saturating_mul(1_000_000));
        }
        return Micros(i);
    }
    if let Some(f) = val.as_f64() {
        if f.is_finite() {
            return Micros((f * 1_000_000.0).round() as i64);
        }
    }
    Micros::ZERO
}

/* =========================== Tolerant Go DTOs =========================== */

#[derive(Debug, Deserialize)]
struct GoStakeLinkDto {
    #[serde(default)]
    id: Option<String>,
    #[serde(default, alias = "stake_address")]
    address: String,
    #[serde(default)]
    linked_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GoUserDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    nimiq_address: String,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    last_ip: Option<String>,
    #[serde(default)]
    last_country: Option<String>,
    #[serde(default)]
    last_seen_at: Option<String>,
    #[serde(default)]
    stake_addresses: Vec<GoStakeLinkDto>,
}

impl GoUserDto {
    fn into_domain(self, key_id: &str) -> User {
        let id = if self.id.trim().is_empty() {
            key_id.to_string()
        } else {
            self.id
        };
        let user_id = id.clone();
        let stake_addresses = self
            .stake_addresses
            .into_iter()
            .filter(|s| !s.address.trim().is_empty())
            .map(|s| PoolStakeLink {
                id: non_empty_opt(s.id),
                user_id: Some(user_id.clone()),
                stake_address: normalize_nimiq_address(&s.address),
                linked_at: parse_go_dt_or_now(s.linked_at.as_deref()),
            })
            .collect();

        User {
            id,
            nimiq_address: normalize_nimiq_address(&self.nimiq_address),
            created_at: parse_go_dt_or_now(self.created_at.as_deref()),
            last_ip: non_empty_opt(self.last_ip),
            last_country: non_empty_opt(self.last_country),
            last_seen_at: self.last_seen_at.as_deref().and_then(parse_go_dt_opt),
            stake_addresses,
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoQuoteDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    product_id: String,
    #[serde(default)]
    product_country: Option<String>,
    #[serde(default)]
    denomination: Option<String>,
    #[serde(default)]
    product_currency: Option<String>,
    #[serde(default)]
    product_value: Option<f64>,
    #[serde(default)]
    quantity: u32,
    #[serde(default)]
    product_usd: i64,
    #[serde(default)]
    status: String,

    #[serde(default)]
    idempotency_key: Option<String>,
    #[serde(default)]
    request_fingerprint: Option<String>,
    #[serde(default)]
    purchase_fingerprint: Option<String>,
    #[serde(default)]
    supplier_request: Option<Value>,
    #[serde(default)]
    supplier_order_id: Option<String>,
    #[serde(default)]
    supplier_status: Option<String>,
    #[serde(default)]
    supplier_cancel_state: Option<String>,
    #[serde(default)]
    supplier_commission_rate: Option<f64>,

    #[serde(default)]
    customer_email: Option<String>,
    #[serde(default)]
    phone_number: Option<String>,
    #[serde(default)]
    beneficiary_account: Option<String>,
    #[serde(default)]
    lang: Option<String>,
    #[serde(default)]
    gift_channel: Option<String>,
    #[serde(default)]
    gift_message: Option<String>,

    #[serde(default)]
    coin: Option<String>,
    #[serde(default)]
    network: Option<String>,
    #[serde(default)]
    coin_amount: Option<String>,
    #[serde(default)]
    wallet_address: Option<String>,
    #[serde(default)]
    sent_coin_amount: Option<String>,
    #[serde(default)]
    payment_method: Option<String>,
    #[serde(default)]
    lightning_payment_hash: Option<String>,
    #[serde(default)]
    lightning_swap_id: Option<String>,
    #[serde(default)]
    lightning_chain_proof: Option<LightningChainProof>,

    #[serde(default)]
    cashback_code: Option<String>,
    #[serde(default)]
    cashback_code_bps: u32,
    #[serde(default)]
    cashback_code_max_usd: Option<Value>,
    #[serde(default)]
    cashback_destination: Option<String>,

    #[serde(default)]
    is_batch: bool,
    #[serde(default)]
    batch_items: u32,
    #[serde(default)]
    lines: Vec<QuoteLine>,

    #[serde(default)]
    test_mode: bool,
    #[serde(default)]
    anonymous: bool,
    #[serde(default)]
    payment_observed: bool,
    #[serde(default)]
    payment_blocked: bool,
    #[serde(default)]
    order_attempts: u32,

    #[serde(default)]
    nim_usd_rate: Option<f64>,
    #[serde(default)]
    estimated_nim: Option<f64>,
    #[serde(default)]
    fulfillment: Option<Value>,
    #[serde(default)]
    refund: Option<Value>,
    #[serde(default)]
    refund_reason: Option<String>,

    #[serde(default)]
    rating: u8,
    #[serde(default)]
    rated_at: Option<String>,
    #[serde(default)]
    rating_tx: Option<String>,
    #[serde(default)]
    rating_comment: Option<String>,
    #[serde(default)]
    rating_comment_hidden: bool,
    #[serde(default)]
    rating_edits: u32,

    #[serde(default)]
    expires_at: Option<String>,
    #[serde(default)]
    paid_at: Option<String>,
    #[serde(default)]
    delivered_at: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
}

impl GoQuoteDto {
    fn into_domain(self, key_id: &str) -> Quote {
        let id = if self.id.trim().is_empty() {
            key_id.to_string()
        } else {
            self.id
        };
        let created_at = parse_go_dt_or_now(self.created_at.as_deref());
        let updated_at = self
            .updated_at
            .as_deref()
            .and_then(parse_go_dt_opt)
            .unwrap_or(created_at);
        let expires_at = self
            .expires_at
            .as_deref()
            .and_then(parse_go_dt_opt)
            .unwrap_or(created_at);

        Quote {
            id,
            user_id: self.user_id,
            product_id: self.product_id,
            product_country: non_empty_opt(self.product_country),
            denomination: non_empty_opt(self.denomination),
            product_currency: non_empty_opt(self.product_currency),
            product_value: self.product_value,
            quantity: self.quantity.max(1),
            product_usd: Micros(self.product_usd),
            status: if self.status.trim().is_empty() {
                "awaiting_payment".to_string()
            } else {
                self.status
            },
            idempotency_key: non_empty_opt(self.idempotency_key),
            request_fingerprint: non_empty_opt(self.request_fingerprint),
            purchase_fingerprint: non_empty_opt(self.purchase_fingerprint),
            supplier_request: self.supplier_request,
            supplier_order_id: non_empty_opt(self.supplier_order_id),
            supplier_status: non_empty_opt(self.supplier_status),
            supplier_cancel_state: non_empty_opt(self.supplier_cancel_state),
            supplier_commission_rate: self.supplier_commission_rate,
            customer_email: non_empty_opt(self.customer_email),
            phone_number: non_empty_opt(self.phone_number),
            beneficiary_account: non_empty_opt(self.beneficiary_account),
            lang: non_empty_opt(self.lang),
            gift_channel: non_empty_opt(self.gift_channel),
            gift_message: non_empty_opt(self.gift_message),
            coin: non_empty_opt(self.coin),
            network: non_empty_opt(self.network),
            coin_amount: non_empty_opt(self.coin_amount),
            wallet_address: non_empty_opt(self.wallet_address),
            sent_coin_amount: non_empty_opt(self.sent_coin_amount),
            payment_method: non_empty_opt(self.payment_method),
            lightning_payment_hash: non_empty_opt(self.lightning_payment_hash),
            lightning_swap_id: non_empty_opt(self.lightning_swap_id),
            lightning_chain_proof: self.lightning_chain_proof,
            cashback_code: non_empty_opt(self.cashback_code),
            cashback_code_bps: self.cashback_code_bps,
            cashback_code_max_usd: parse_micros_from_value(
                self.cashback_code_max_usd.as_ref(),
                true,
            ),
            cashback_destination: non_empty_opt(self.cashback_destination),
            is_batch: self.is_batch,
            batch_items: self.batch_items,
            lines: self.lines,
            test_mode: self.test_mode,
            anonymous: self.anonymous,
            payment_observed: self.payment_observed,
            payment_blocked: self.payment_blocked,
            order_attempts: self.order_attempts,
            nim_usd_rate: self.nim_usd_rate,
            estimated_nim: self.estimated_nim,
            fulfillment: self.fulfillment,
            refund: self.refund,
            refund_reason: non_empty_opt(self.refund_reason),
            rating: self.rating,
            rated_at: self.rated_at.as_deref().and_then(parse_go_dt_opt),
            rating_tx: non_empty_opt(self.rating_tx),
            rating_comment: non_empty_opt(self.rating_comment),
            rating_comment_hidden: self.rating_comment_hidden,
            rating_edits: self.rating_edits,
            expires_at,
            paid_at: self.paid_at.as_deref().and_then(parse_go_dt_opt),
            delivered_at: self.delivered_at.as_deref().and_then(parse_go_dt_opt),
            created_at,
            updated_at,
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoOrderDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    anonymous: bool,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    supplier_order_id: Option<String>,
    #[serde(default)]
    supplier_invoice_id: Option<String>,
    #[serde(default)]
    category_id: String,
    #[serde(default)]
    product_id: String,
    #[serde(default)]
    quantity: u32,
    #[serde(default)]
    price_usd: i64,
    #[serde(default)]
    status: String,
    #[serde(default)]
    idempotency_key: Option<String>,
    #[serde(default)]
    payload: Option<Value>,
    #[serde(default)]
    fulfillment: Option<Value>,
    #[serde(default)]
    nim_usd_rate: Option<f64>,
    #[serde(default)]
    refund: Option<Value>,
    #[serde(default)]
    rating: u8,
    #[serde(default)]
    rated_at: Option<String>,
    #[serde(default)]
    rating_tx: Option<String>,
    #[serde(default)]
    rating_comment: Option<String>,
    #[serde(default)]
    rating_comment_hidden: bool,
    #[serde(default)]
    rating_edits: u32,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    paid_at: Option<String>,
    #[serde(default)]
    delivered_at: Option<String>,
}

impl GoOrderDto {
    fn into_domain(self, key_id: &str) -> Order {
        let id = if self.id.trim().is_empty() {
            key_id.to_string()
        } else {
            self.id
        };
        let created_at = parse_go_dt_or_now(self.created_at.as_deref());
        let updated_at = self
            .updated_at
            .as_deref()
            .and_then(parse_go_dt_opt)
            .unwrap_or(created_at);
        let idempotency_key = non_empty_opt(self.idempotency_key)
            .unwrap_or_else(|| format!("migrated-order-{id}"));

        Order {
            id,
            user_id: self.user_id,
            anonymous: self.anonymous,
            kind: if self.kind.trim().is_empty() {
                "gift_card".to_string()
            } else {
                self.kind
            },
            supplier_order_id: non_empty_opt(self.supplier_order_id),
            supplier_invoice_id: non_empty_opt(self.supplier_invoice_id),
            category_id: self.category_id,
            product_id: self.product_id,
            quantity: self.quantity.max(1),
            price_usd: Micros(self.price_usd),
            status: if self.status.trim().is_empty() {
                "pending".to_string()
            } else {
                self.status
            },
            idempotency_key,
            payload: self.payload,
            fulfillment: self.fulfillment,
            nim_usd_rate: self.nim_usd_rate,
            refund: self.refund,
            rating: self.rating,
            rated_at: self.rated_at.as_deref().and_then(parse_go_dt_opt),
            rating_tx: non_empty_opt(self.rating_tx),
            rating_comment: non_empty_opt(self.rating_comment),
            rating_comment_hidden: self.rating_comment_hidden,
            rating_edits: self.rating_edits,
            created_at,
            updated_at,
            paid_at: self.paid_at.as_deref().and_then(parse_go_dt_opt),
            delivered_at: self.delivered_at.as_deref().and_then(parse_go_dt_opt),
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoRatingDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    target_id: String,
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    stars: u8,
    #[serde(default)]
    comment: Option<String>,
    #[serde(default)]
    tx_hash: Option<String>,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    test_mode: bool,
    #[serde(default)]
    anonymous: bool,
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    product: Option<String>,
    #[serde(default, alias = "at")]
    created_at: Option<String>,
}

impl GoRatingDto {
    fn into_domain(self, key_id: &str) -> Rating {
        let id = if self.id.trim().is_empty() {
            key_id.to_string()
        } else {
            self.id
        };
        let target_id = if self.target_id.trim().is_empty() {
            id.clone()
        } else {
            self.target_id
        };
        let tx_hash = non_empty_opt(self.tx_hash)
            .unwrap_or_else(|| deterministic_id("migrated_rating_tx", &[&id, &target_id]));

        Rating {
            id,
            kind: if self.kind.trim().is_empty() {
                "quote".to_string()
            } else {
                self.kind
            },
            target_id,
            user_id: self.user_id,
            stars: self.stars.clamp(1, 5),
            comment: non_empty_opt(self.comment),
            tx_hash,
            hidden: self.hidden,
            test_mode: self.test_mode,
            anonymous: self.anonymous,
            address: non_empty_opt(self.address),
            product: non_empty_opt(self.product),
            created_at: parse_go_dt_or_now(self.created_at.as_deref()),
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoRatingIntentDto {
    #[serde(default, alias = "key")]
    intent_key: String,
    #[serde(default)]
    kind: String,
    #[serde(default, alias = "id")]
    target_id: String,
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    buyer: String,
    #[serde(default)]
    recipient: String,
    #[serde(default)]
    created_at: Option<String>,
}

impl GoRatingIntentDto {
    fn into_domain(self, key_suffix: &str) -> RatingIntent {
        RatingIntent {
            intent_key: if self.intent_key.trim().is_empty() {
                key_suffix.to_string()
            } else {
                self.intent_key
            },
            kind: if self.kind.trim().is_empty() {
                "quote".to_string()
            } else {
                self.kind
            },
            target_id: self.target_id,
            user_id: self.user_id,
            buyer: normalize_nimiq_address(&self.buyer),
            recipient: normalize_nimiq_address(&self.recipient),
            created_at: parse_go_dt_or_now(self.created_at.as_deref()),
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoActivityDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    ref_id: String,
    #[serde(default)]
    product_id: String,
    #[serde(default, alias = "amount_usd_micros")]
    amount_usd: i64,
    #[serde(default)]
    estimated_nim: Option<f64>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    anonymous: bool,
    #[serde(default)]
    test_mode: bool,
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    metadata: Option<Value>,
}

impl GoActivityDto {
    fn into_domain(self, key_id: &str) -> ActivityItem {
        let id = if self.id.trim().is_empty() {
            key_id.to_string()
        } else {
            self.id
        };
        ActivityItem {
            id: id.clone(),
            user_id: self.user_id,
            kind: if self.kind.trim().is_empty() {
                "quote".to_string()
            } else {
                self.kind
            },
            ref_id: if self.ref_id.trim().is_empty() {
                id
            } else {
                self.ref_id
            },
            product_id: self.product_id,
            amount_usd: Micros(self.amount_usd),
            estimated_nim: self.estimated_nim,
            status: if self.status.trim().is_empty() {
                "fulfilled".to_string()
            } else {
                self.status
            },
            anonymous: self.anonymous,
            test_mode: self.test_mode,
            address: non_empty_opt(self.address),
            created_at: parse_go_dt_or_now(self.created_at.as_deref()),
            metadata: self.metadata,
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoExpiredAttemptDto {
    #[serde(default)]
    signed_tx_hex: String,
    #[serde(default)]
    proof_block_number: Option<u32>,
    #[serde(default)]
    proof: Option<Value>,
    #[serde(default)]
    retired_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GoCashbackDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    quote_id: String,
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    recipient: String,
    #[serde(default)]
    product_id: String,
    #[serde(default)]
    bps: u32,
    #[serde(default)]
    product_nim: f64,
    #[serde(default)]
    amount_luna: i64,
    #[serde(default)]
    memo: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    skip_reason: Option<String>,
    #[serde(default)]
    tx_hash: Option<String>,
    #[serde(default)]
    boosted: bool,
    #[serde(default)]
    stake_luna: i64,
    #[serde(default)]
    tier_min_stake_luna: i64,
    #[serde(default)]
    boost_luna: i64,
    #[serde(default)]
    cashback_source: Option<String>,
    #[serde(default)]
    cashback_code: Option<String>,
    #[serde(default)]
    test_mode: bool,
    #[serde(default)]
    cashback_destination: Option<String>,
    #[serde(default)]
    signed_tx_hex: Option<String>,
    #[serde(default)]
    expired_attempts: Vec<GoExpiredAttemptDto>,
    #[serde(default)]
    validity_start: u32,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    stake_reconciled: bool,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    sending_at: Option<String>,
    #[serde(default)]
    paid_at: Option<String>,
}

impl GoCashbackDto {
    fn into_domain(self, key_id: &str) -> CashbackRecord {
        let id = if self.id.trim().is_empty() {
            key_id.to_string()
        } else {
            self.id
        };
        let created_at = parse_go_dt_or_now(self.created_at.as_deref());
        let updated_at = self
            .updated_at
            .as_deref()
            .and_then(parse_go_dt_opt)
            .unwrap_or(created_at);

        let expired_attempts = self
            .expired_attempts
            .into_iter()
            .map(|a| {
                let proof_block_number = a.proof_block_number.unwrap_or_else(|| {
                    a.proof
                        .as_ref()
                        .and_then(|p| p.get("block_number").or_else(|| p.get("finalized_block")))
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32
                });
                ExpiredPayoutAttempt {
                    signed_tx_hex: a.signed_tx_hex,
                    proof_block_number,
                    retired_at: parse_go_dt_or_now(a.retired_at.as_deref()),
                }
            })
            .collect();

        CashbackRecord {
            id: id.clone(),
            quote_id: if self.quote_id.trim().is_empty() {
                format!("migrated-quote-{id}")
            } else {
                self.quote_id
            },
            user_id: self.user_id,
            recipient: normalize_nimiq_address(&self.recipient),
            product_id: self.product_id,
            bps: self.bps,
            product_nim: self.product_nim,
            amount_luna: Lunas(self.amount_luna),
            memo: self.memo,
            status: if self.status.trim().is_empty() {
                "queued".to_string()
            } else {
                self.status
            },
            skip_reason: non_empty_opt(self.skip_reason),
            tx_hash: non_empty_opt(self.tx_hash),
            boosted: self.boosted,
            stake_luna: Lunas(self.stake_luna),
            tier_min_stake_luna: Lunas(self.tier_min_stake_luna),
            boost_luna: Lunas(self.boost_luna),
            cashback_source: non_empty_opt(self.cashback_source),
            cashback_code: non_empty_opt(self.cashback_code),
            test_mode: self.test_mode,
            cashback_destination: non_empty_opt(self.cashback_destination),
            signed_tx_hex: non_empty_opt(self.signed_tx_hex),
            expired_attempts,
            validity_start: self.validity_start,
            last_error: non_empty_opt(self.last_error),
            stake_reconciled: self.stake_reconciled,
            created_at,
            updated_at,
            sending_at: self.sending_at.as_deref().and_then(parse_go_dt_opt),
            paid_at: self.paid_at.as_deref().and_then(parse_go_dt_opt),
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoCashbackCodeDto {
    #[serde(default)]
    code: String,
    #[serde(default)]
    cashback_bps: u32,
    #[serde(default)]
    max_order_usd: Option<Value>,
    #[serde(default)]
    only_categories: Vec<String>,
    #[serde(default)]
    only_kinds: Vec<String>,
    #[serde(default)]
    only_countries: Vec<String>,
    #[serde(default)]
    max_uses_total: u32,
    #[serde(default)]
    max_uses_per_user: u32,
    #[serde(default)]
    max_total_cashback_usd: Option<Value>,
    #[serde(default)]
    expires_at: Option<String>,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    committed: u32,
    #[serde(default)]
    reserved: u32,
    #[serde(default)]
    paid_usd: i64,
    #[serde(default)]
    reserved_usd: i64,
    #[serde(default)]
    updated_at: Option<String>,
}

fn default_true() -> bool {
    true
}

impl GoCashbackCodeDto {
    fn into_domain(self, key_code: &str) -> CashbackCode {
        let code = if self.code.trim().is_empty() {
            key_code.trim().to_ascii_uppercase()
        } else {
            self.code.trim().to_ascii_uppercase()
        };
        CashbackCode {
            code,
            cashback_bps: self.cashback_bps,
            max_order_usd: parse_micros_from_value(self.max_order_usd.as_ref(), false),
            only_categories: self.only_categories,
            only_kinds: self.only_kinds,
            only_countries: self.only_countries,
            max_uses_total: self.max_uses_total,
            max_uses_per_user: self.max_uses_per_user,
            max_total_cashback_usd: parse_micros_from_value(
                self.max_total_cashback_usd.as_ref(),
                false,
            ),
            expires_at: self.expires_at.as_deref().and_then(parse_go_dt_opt),
            enabled: self.enabled,
            committed: self.committed,
            reserved: self.reserved,
            paid_usd: Micros(self.paid_usd),
            reserved_usd: Micros(self.reserved_usd),
            updated_at: parse_go_dt_or_now(self.updated_at.as_deref()),
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoCodeCounterDto {
    #[serde(default)]
    committed: u32,
    #[serde(default)]
    reserved: u32,
    #[serde(default)]
    paid_usd: i64,
    #[serde(default)]
    reserved_usd: i64,
}

#[derive(Debug, Deserialize)]
struct GoQuizQuestionDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    options: Vec<String>,
    #[serde(default)]
    correct_index: i32,
    #[serde(default, alias = "type")]
    kind: Option<String>,
    #[serde(default)]
    min: i32,
    #[serde(default)]
    max: i32,
    #[serde(default)]
    correct_value: Option<i32>,
    #[serde(default)]
    translations: HashMap<String, QuizQuestionText>,
}

#[derive(Debug, Deserialize)]
struct GoQuizDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    prize: Option<QuizPrize>,
    #[serde(default)]
    payout: QuizPayoutConfig,
    #[serde(default)]
    tie_break: Option<String>,
    #[serde(default)]
    translations: HashMap<String, QuizText>,
    #[serde(default)]
    starts_at: Option<String>,
    #[serde(default)]
    ends_at: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    questions: Vec<GoQuizQuestionDto>,
    #[serde(default)]
    participants: u32,
    #[serde(default)]
    winner_user_id: Option<String>,
    #[serde(default)]
    winner_count: Option<u32>,
    #[serde(default)]
    winner_user_ids: Vec<String>,
    #[serde(default)]
    awards: HashMap<String, QuizAward>,
    #[serde(default)]
    decision_note: Option<String>,
    #[serde(default)]
    cancel_reason: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
}

impl GoQuizDto {
    fn into_domain(self, key_id: &str) -> Quiz {
        let id = if self.id.trim().is_empty() {
            key_id.to_string()
        } else {
            self.id
        };
        let created_at = parse_go_dt_or_now(self.created_at.as_deref());
        let updated_at = self
            .updated_at
            .as_deref()
            .and_then(parse_go_dt_opt)
            .unwrap_or(created_at);
        let starts_at = self
            .starts_at
            .as_deref()
            .and_then(parse_go_dt_opt)
            .unwrap_or(created_at);
        let ends_at = self
            .ends_at
            .as_deref()
            .and_then(parse_go_dt_opt)
            .unwrap_or(starts_at);

        Quiz {
            id,
            title: self.title,
            description: self.description,
            prize: self.prize.unwrap_or_else(|| QuizPrize {
                title: String::new(),
                value: String::new(),
                description: String::new(),
                image_url: String::new(),
                translations: HashMap::new(),
            }),
            payout: self.payout,
            tie_break: non_empty_opt(self.tie_break),
            translations: self.translations,
            starts_at,
            ends_at,
            status: if self.status.trim().is_empty() {
                "draft".to_string()
            } else {
                self.status
            },
            questions: self
                .questions
                .into_iter()
                .map(|q| QuizQuestion {
                    id: q.id,
                    prompt: q.prompt,
                    options: q.options,
                    correct_index: q.correct_index,
                    kind: non_empty_opt(q.kind),
                    min: q.min,
                    max: q.max,
                    correct_value: q.correct_value,
                    translations: q.translations,
                })
                .collect(),
            participants: self.participants,
            winner_user_id: non_empty_opt(self.winner_user_id),
            winner_count: self.winner_count,
            winner_user_ids: self.winner_user_ids,
            awards: self.awards,
            decision_note: non_empty_opt(self.decision_note),
            cancel_reason: non_empty_opt(self.cancel_reason),
            created_at,
            updated_at,
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoQuizEntryDto {
    #[serde(default)]
    competition_id: String,
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    started_at: Option<String>,
    #[serde(default)]
    answers: Vec<i32>,
    #[serde(default)]
    submitted_at: Option<String>,
    #[serde(default)]
    score: i32,
    #[serde(default, alias = "points")]
    points_micros: i64,
    #[serde(default)]
    prize_email: Option<String>,
}

impl GoQuizEntryDto {
    fn into_domain(self, key_rest: &str) -> QuizEntry {
        let (k_comp, k_user) = key_rest.split_once(':').unwrap_or((key_rest, ""));
        QuizEntry {
            competition_id: if self.competition_id.trim().is_empty() {
                k_comp.to_string()
            } else {
                self.competition_id
            },
            user_id: if self.user_id.trim().is_empty() {
                k_user.to_string()
            } else {
                self.user_id
            },
            started_at: parse_go_dt_or_now(self.started_at.as_deref()),
            answers: self.answers,
            submitted_at: self.submitted_at.as_deref().and_then(parse_go_dt_opt),
            score: self.score,
            points_micros: self.points_micros,
            prize_email: non_empty_opt(self.prize_email),
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoSupportTicketDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    user_address: String,
    #[serde(default)]
    order_id: Option<String>,
    #[serde(default)]
    order_kind: Option<String>,
    #[serde(default)]
    product_id: Option<String>,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    last_message_snippet: String,
    #[serde(default)]
    last_message_by: String,
    #[serde(default)]
    message_count: u32,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
}

impl GoSupportTicketDto {
    fn into_domain(self, key_id: &str) -> SupportTicket {
        let id = if self.id.trim().is_empty() {
            key_id.to_string()
        } else {
            self.id
        };
        let created_at = parse_go_dt_or_now(self.created_at.as_deref());
        let updated_at = self
            .updated_at
            .as_deref()
            .and_then(parse_go_dt_opt)
            .unwrap_or(created_at);

        SupportTicket {
            id,
            user_id: self.user_id,
            user_address: normalize_nimiq_address(&self.user_address),
            order_id: non_empty_opt(self.order_id),
            order_kind: non_empty_opt(self.order_kind),
            product_id: non_empty_opt(self.product_id),
            subject: self.subject,
            status: if self.status.trim().is_empty() {
                "open".to_string()
            } else {
                self.status
            },
            last_message_snippet: self.last_message_snippet,
            last_message_by: if self.last_message_by.trim().is_empty() {
                "user".to_string()
            } else {
                self.last_message_by
            },
            message_count: self.message_count.max(1),
            created_at,
            updated_at,
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoSupportMessageDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    ticket_id: String,
    #[serde(default)]
    order_id: Option<String>,
    #[serde(default)]
    sender: String,
    #[serde(default)]
    sender_id: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    created_at: Option<String>,
}

impl GoSupportMessageDto {
    fn into_domain(self, key_id: &str) -> SupportMessage {
        SupportMessage {
            id: if self.id.trim().is_empty() {
                key_id.to_string()
            } else {
                self.id
            },
            ticket_id: self.ticket_id,
            order_id: non_empty_opt(self.order_id),
            sender: if self.sender.trim().is_empty() {
                "user".to_string()
            } else {
                self.sender
            },
            sender_id: self.sender_id,
            message: self.message,
            created_at: parse_go_dt_or_now(self.created_at.as_deref()),
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoAdminUserDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password_hash: String,
    #[serde(default)]
    totp_secret: String,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    created_at: Option<String>,
}

impl GoAdminUserDto {
    fn into_domain(self, key_id: &str) -> AdminUser {
        AdminUser {
            id: if self.id.trim().is_empty() {
                key_id.to_string()
            } else {
                self.id
            },
            username: self.username,
            password_hash: self.password_hash,
            totp_secret: self.totp_secret,
            disabled: self.disabled,
            created_at: parse_go_dt_or_now(self.created_at.as_deref()),
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoAuditEntryDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    admin_id: Option<String>,
    #[serde(default)]
    action: String,
    #[serde(default)]
    ip: String,
    #[serde(default)]
    user_agent: String,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
}

impl GoAuditEntryDto {
    fn into_domain(self, key_id: &str) -> AuditEntry {
        AuditEntry {
            id: if self.id.trim().is_empty() {
                key_id.to_string()
            } else {
                self.id
            },
            admin_id: non_empty_opt(self.admin_id),
            action: if self.action.trim().is_empty() {
                "migrated_event".to_string()
            } else {
                self.action
            },
            ip: self.ip,
            user_agent: self.user_agent,
            detail: non_empty_opt(self.detail),
            created_at: parse_go_dt_or_now(self.created_at.as_deref()),
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoEnvOverrideDto {
    #[serde(default)]
    key: String,
    #[serde(default)]
    value: String,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    updated_by: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GoTestAccountDto {
    #[serde(default)]
    address: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    added_at: Option<String>,
}

impl GoTestAccountDto {
    fn into_domain(self, key_addr: &str) -> TestAccount {
        let raw_addr = if self.address.trim().is_empty() {
            key_addr
        } else {
            &self.address
        };
        TestAccount {
            address: normalize_nimiq_address(raw_addr),
            label: non_empty_opt(self.label),
            added_at: parse_go_dt_or_now(self.added_at.as_deref()),
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoNotifyPrefsDto {
    #[serde(default)]
    user_id: String,
    #[serde(default = "default_true", alias = "wallet_enabled")]
    wallet_notify_enabled: bool,
    #[serde(default = "default_true", alias = "email_enabled")]
    email_notify_enabled: bool,
    #[serde(default)]
    updated_at: Option<String>,
}

impl GoNotifyPrefsDto {
    fn into_domain(self, key_user_id: &str) -> NotificationPrefs {
        let user_id = if self.user_id.trim().is_empty() {
            key_user_id.trim().to_string()
        } else {
            self.user_id.trim().to_string()
        };
        NotificationPrefs {
            user_id,
            wallet_notify_enabled: self.wallet_notify_enabled,
            email_notify_enabled: self.email_notify_enabled,
            updated_at: parse_go_dt_or_now(self.updated_at.as_deref()),
        }
    }
}

#[allow(dead_code)]
fn _ensure_uuid_linked() -> String {
    Uuid::new_v4().to_string()
}
