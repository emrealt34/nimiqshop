//! Parameterized SQLite repository with atomic `BEGIN IMMEDIATE` transactions.

use std::path::Path;

use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use core_domain::{
    normalize_nimiq_address, ActivityItem, AdminUser, AppError, AppResult, AuditEntry,
    CashbackCode, CashbackRecord, CatalogRules, Challenge, DailyBudget, DailyUsage, EnvSetting,
    Micros, NotificationPrefs, Order, PoolStakeInvite, PoolStakeLink, Quiz, QuizEntry,
    Quote, Rating, RatingAggregate, RatingIntent, Session, SupportMessage, SupportTicket,
    TestAccount, User, MAX_LINKED_STAKE_ADDRESSES,
};
use r2d2::{Pool, PooledConnection};
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use uuid::Uuid;

use crate::schema::{run_migrations, SqlitePragmaCustomizer};

const CATALOG_RULES_KV_KEY: &str = "meta:admin:catalog-rules";
const ENV_SETTING_KV_PREFIX: &str = "env:";
const NOTIF_PREFS_KV_PREFIX: &str = "notif_pref:";
const RATING_COMMENTS_OFF_KV_KEY: &str = "meta:ratings_comments_off";

/// Policy thresholds enforced atomically when creating a new [`Quote`].
#[derive(Debug, Clone, Copy)]
pub struct LimitPolicy {
    /// Maximum paid/active orders in rolling 24h (`0` = disabled).
    pub max_daily_orders: u32,
    /// Maximum spend in rolling 24h (`Micros(0)` = disabled).
    pub max_daily_spend_usd: Micros,
    /// Maximum spend in current UTC calendar month (`Micros(0)` = disabled).
    pub max_monthly_spend_usd: Micros,
    /// Maximum total quote attempts (including unpaid) in current UTC day (`0` = disabled).
    pub max_daily_quote_attempts: u32,
}

impl Default for LimitPolicy {
    fn default() -> Self {
        Self {
            max_daily_orders: 20,
            max_daily_spend_usd: Micros(500_000_000),
            max_monthly_spend_usd: Micros(1_000_000_000),
            max_daily_quote_attempts: 50,
        }
    }
}

/// Verified on-chain rating submission persisted atomically by [`Storage::apply_rating`].
#[derive(Debug, Clone)]
pub struct RatingSubmission {
    pub intent_key: Option<String>,
    /// `"order"` or `"quote"`.
    pub kind: String,
    pub target_id: String,
    pub user_id: String,
    pub stars: u8,
    pub comment: Option<String>,
    pub tx_hash: String,
    pub max_ratings: u32,
    pub buyer_address: Option<String>,
    pub now: DateTime<Utc>,
}

/// Pooled SQLite WAL repository handle (cheaply cloneable).
#[derive(Clone)]
pub struct Storage {
    pool: Pool<SqliteConnectionManager>,
}

impl Storage {
    /// Opens (or creates) a SQLite WAL database at `path` and runs schema migrations.
    pub fn open(path: impl AsRef<Path>, pool_size: u32) -> AppResult<Self> {
        let path_ref = path.as_ref();
        if let Some(parent) = path_ref.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    AppError::Storage(format!("failed to create sqlite directory: {e}"))
                })?;
            }
        }
        let manager = SqliteConnectionManager::file(path_ref);
        Self::from_manager(manager, pool_size.clamp(1, 64))
    }

    /// Opens an isolated in-memory SQLite database (single pooled connection, ideal for unit tests).
    pub fn open_in_memory() -> AppResult<Self> {
        let manager = SqliteConnectionManager::memory();
        Self::from_manager(manager, 1)
    }

    fn from_manager(manager: SqliteConnectionManager, pool_size: u32) -> AppResult<Self> {
        let pool = Pool::builder()
            .max_size(pool_size)
            .connection_customizer(Box::new(SqlitePragmaCustomizer))
            .build(manager)
            .map_err(|e| AppError::Storage(format!("failed to build sqlite pool: {e}")))?;
        {
            let conn = pool
                .get()
                .map_err(|e| AppError::Storage(format!("failed to acquire sqlite conn: {e}")))?;
            run_migrations(&conn)?;
        }
        Ok(Self { pool })
    }

    /// Borrows a raw pooled connection (useful for health checks or custom diagnostics).
    pub fn conn(&self) -> AppResult<PooledConnection<SqliteConnectionManager>> {
        self.pool
            .get()
            .map_err(|e| AppError::Storage(format!("sqlite pool error: {e}")))
    }

    /// Executes `f` inside an atomic `BEGIN IMMEDIATE` transaction so concurrent writers
    /// serialize cleanly without read-modify-write races.
    pub fn with_immediate_tx<T, F>(&self, f: F) -> AppResult<T>
    where
        F: FnOnce(&Transaction<'_>) -> AppResult<T>,
    {
        let mut conn = self.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        let out = f(&tx)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(out)
    }

    /* =========================== Users & PoolStake =========================== */

    /// Creates or fetches a user by normalized Nimiq address atomically.
    pub fn upsert_user(&self, nimiq_address: &str) -> AppResult<User> {
        let addr = normalize_nimiq_address(nimiq_address);
        if addr.is_empty() {
            return Err(AppError::validation(
                "nimiq_address",
                "nimiq address is required",
            ));
        }
        let now = Utc::now();
        self.with_immediate_tx(|tx| {
            let existing: Option<User> = tx
                .query_row(
                    "SELECT id, nimiq_address, last_ip, last_country, last_seen_at, created_at
                     FROM users WHERE nimiq_address = ?1",
                    params![addr],
                    row_to_user,
                )
                .optional()
                .map_err(map_sql_err)?;

            if let Some(mut u) = existing {
                u.stake_addresses = load_stake_links_tx(tx, &u.id)?;
                return Ok(u);
            }

            let id = Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO users (id, nimiq_address, created_at) VALUES (?1, ?2, ?3)",
                params![id, addr, fmt_dt(now)],
            )
            .map_err(map_sql_err)?;

            Ok(User {
                id,
                nimiq_address: addr,
                created_at: now,
                last_ip: None,
                last_country: None,
                last_seen_at: None,
                stake_addresses: Vec::new(),
            })
        })
    }

    pub fn get_user(&self, id: &str) -> AppResult<User> {
        let conn = self.conn()?;
        let mut user: User = conn
            .query_row(
                "SELECT id, nimiq_address, last_ip, last_country, last_seen_at, created_at
                 FROM users WHERE id = ?1",
                params![id],
                row_to_user,
            )
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| AppError::NotFound("user not found".to_string()))?;
        user.stake_addresses = load_stake_links_conn(&conn, &user.id)?;
        Ok(user)
    }

    pub fn get_user_by_address(&self, nimiq_address: &str) -> AppResult<User> {
        let addr = normalize_nimiq_address(nimiq_address);
        let conn = self.conn()?;
        let mut user: User = conn
            .query_row(
                "SELECT id, nimiq_address, last_ip, last_country, last_seen_at, created_at
                 FROM users WHERE nimiq_address = ?1",
                params![addr],
                row_to_user,
            )
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| AppError::NotFound("user not found".to_string()))?;
        user.stake_addresses = load_stake_links_conn(&conn, &user.id)?;
        Ok(user)
    }

    pub fn update_user_last_seen(
        &self,
        user_id: &str,
        ip: Option<&str>,
        country: Option<&str>,
        now: DateTime<Utc>,
    ) -> AppResult<()> {
        let conn = self.conn()?;
        let changed = conn
            .execute(
                "UPDATE users SET last_ip = ?1, last_country = ?2, last_seen_at = ?3 WHERE id = ?4",
                params![ip, country, fmt_dt(now), user_id],
            )
            .map_err(map_sql_err)?;
        if changed == 0 {
            return Err(AppError::NotFound("user not found".to_string()));
        }
        Ok(())
    }

    /// Atomically links an extra staking wallet to a user, enforcing `MAX_LINKED_STAKE_ADDRESSES`.
    pub fn add_poolstake_link(
        &self,
        user_id: &str,
        stake_address: &str,
        now: DateTime<Utc>,
    ) -> AppResult<PoolStakeLink> {
        let norm = normalize_nimiq_address(stake_address);
        self.with_immediate_tx(|tx| {
            let user_addr: String = tx
                .query_row(
                    "SELECT nimiq_address FROM users WHERE id = ?1",
                    params![user_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?
                .ok_or_else(|| AppError::NotFound("user not found".to_string()))?;

            if user_addr == norm {
                return Ok(PoolStakeLink {
                    id: None,
                    user_id: Some(user_id.to_string()),
                    stake_address: norm,
                    linked_at: now,
                });
            }

            if let Some(existing) = tx
                .query_row(
                    "SELECT id, user_id, stake_address, linked_at FROM poolstake_links
                     WHERE user_id = ?1 AND stake_address = ?2",
                    params![user_id, norm],
                    row_to_stake_link,
                )
                .optional()
                .map_err(map_sql_err)?
            {
                return Ok(existing);
            }

            let count: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM poolstake_links WHERE user_id = ?1",
                    params![user_id],
                    |r| r.get(0),
                )
                .map_err(map_sql_err)?;
            if (count as usize) >= MAX_LINKED_STAKE_ADDRESSES {
                return Err(AppError::TooManyStakeAddresses {
                    max: MAX_LINKED_STAKE_ADDRESSES,
                });
            }

            let id = Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO poolstake_links (id, user_id, stake_address, linked_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![id, user_id, norm, fmt_dt(now)],
            )
            .map_err(map_sql_err)?;

            Ok(PoolStakeLink {
                id: Some(id),
                user_id: Some(user_id.to_string()),
                stake_address: norm,
                linked_at: now,
            })
        })
    }

    pub fn remove_poolstake_link(&self, user_id: &str, stake_address: &str) -> AppResult<bool> {
        let norm = normalize_nimiq_address(stake_address);
        let conn = self.conn()?;
        let deleted = conn
            .execute(
                "DELETE FROM poolstake_links WHERE user_id = ?1 AND stake_address = ?2",
                params![user_id, norm],
            )
            .map_err(map_sql_err)?;
        Ok(deleted > 0)
    }

    pub fn create_poolstake_invite(&self, invite: &PoolStakeInvite) -> AppResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO poolstake_invites
             (code, inviter_user_id, stake_address, max_uses, uses, expires_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                invite.code,
                invite.inviter_user_id,
                normalize_nimiq_address(&invite.stake_address),
                invite.max_uses,
                invite.uses,
                invite.expires_at.map(fmt_dt),
                fmt_dt(invite.created_at),
            ],
        )
        .map_err(map_sql_err)?;
        Ok(())
    }

    pub fn get_poolstake_invite(&self, code: &str) -> AppResult<PoolStakeInvite> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT code, inviter_user_id, stake_address, max_uses, uses, expires_at, created_at
             FROM poolstake_invites WHERE code = ?1",
            params![code],
            |r| {
                let exp: Option<String> = r.get(5)?;
                let created: String = r.get(6)?;
                Ok(PoolStakeInvite {
                    code: r.get(0)?,
                    inviter_user_id: r.get(1)?,
                    stake_address: r.get(2)?,
                    max_uses: r.get(3)?,
                    uses: r.get(4)?,
                    expires_at: exp.as_deref().and_then(parse_dt_opt),
                    created_at: parse_dt(&created),
                })
            },
        )
        .optional()
        .map_err(map_sql_err)?
        .ok_or_else(|| AppError::NotFound("poolstake invite not found".to_string()))
    }

    /* =========================== Sessions & Challenges =========================== */

    pub fn create_session(&self, session: &Session) -> AppResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO sessions
             (id, user_id, admin_id, kind, token_hash, ip, user_agent, created_at, expires_at, revoked_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                session.id,
                session.user_id,
                session.admin_id,
                session.kind,
                session.token_hash,
                session.ip,
                session.user_agent,
                fmt_dt(session.created_at),
                fmt_dt(session.expires_at),
                session.revoked_at.map(fmt_dt),
            ],
        )
        .map_err(map_sql_err)?;
        Ok(())
    }

    pub fn get_session_by_token_hash(&self, token_hash: &str) -> AppResult<Session> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT id, user_id, admin_id, kind, token_hash, ip, user_agent, created_at, expires_at, revoked_at
             FROM sessions WHERE token_hash = ?1",
            params![token_hash],
            |r| {
                let created: String = r.get(7)?;
                let expires: String = r.get(8)?;
                let revoked: Option<String> = r.get(9)?;
                Ok(Session {
                    id: r.get(0)?,
                    user_id: r.get(1)?,
                    admin_id: r.get(2)?,
                    kind: r.get(3)?,
                    token_hash: r.get(4)?,
                    ip: r.get(5)?,
                    user_agent: r.get(6)?,
                    created_at: parse_dt(&created),
                    expires_at: parse_dt(&expires),
                    revoked_at: revoked.as_deref().and_then(parse_dt_opt),
                })
            },
        )
        .optional()
        .map_err(map_sql_err)?
        .ok_or_else(|| AppError::NotFound("session not found".to_string()))
    }

    pub fn revoke_session(&self, session_id: &str, now: DateTime<Utc>) -> AppResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE sessions SET revoked_at = COALESCE(revoked_at, ?1) WHERE id = ?2",
            params![fmt_dt(now), session_id],
        )
        .map_err(map_sql_err)?;
        Ok(())
    }

    pub fn create_challenge(&self, challenge: &Challenge) -> AppResult<()> {
        let payload_json = challenge
            .payload
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(map_serde_err)?;
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO challenges
             (nonce, purpose, nimiq_address, user_id, payload_json, created_at, expires_at, consumed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                challenge.nonce,
                challenge.purpose,
                challenge.nimiq_address,
                challenge.user_id,
                payload_json,
                fmt_dt(challenge.created_at),
                fmt_dt(challenge.expires_at),
                challenge.consumed_at.map(fmt_dt),
            ],
        )
        .map_err(map_sql_err)?;
        Ok(())
    }

    /// Atomically verifies and marks a challenge nonce as consumed (replay protection).
    pub fn consume_challenge(
        &self,
        nonce: &str,
        purpose: &str,
        now: DateTime<Utc>,
    ) -> AppResult<Challenge> {
        self.with_immediate_tx(|tx| {
            let mut ch: Challenge = tx
                .query_row(
                    "SELECT nonce, purpose, nimiq_address, user_id, payload_json, created_at, expires_at, consumed_at
                     FROM challenges WHERE nonce = ?1",
                    params![nonce],
                    |r| {
                        let payload_str: Option<String> = r.get(4)?;
                        let created: String = r.get(5)?;
                        let expires: String = r.get(6)?;
                        let consumed: Option<String> = r.get(7)?;
                        Ok(Challenge {
                            nonce: r.get(0)?,
                            purpose: r.get(1)?,
                            nimiq_address: r.get(2)?,
                            user_id: r.get(3)?,
                            payload: payload_str
                                .as_deref()
                                .and_then(|s| serde_json::from_str(s).ok()),
                            created_at: parse_dt(&created),
                            expires_at: parse_dt(&expires),
                            consumed_at: consumed.as_deref().and_then(parse_dt_opt),
                        })
                    },
                )
                .optional()
                .map_err(map_sql_err)?
                .ok_or_else(|| AppError::NotFound("challenge not found".to_string()))?;

            if ch.purpose != purpose {
                return Err(AppError::Conflict("challenge purpose mismatch".to_string()));
            }
            if ch.consumed_at.is_some() {
                return Err(AppError::Conflict("challenge already used".to_string()));
            }
            if ch.expires_at < now {
                return Err(AppError::Conflict("challenge expired".to_string()));
            }

            tx.execute(
                "UPDATE challenges SET consumed_at = ?1 WHERE nonce = ?2",
                params![fmt_dt(now), nonce],
            )
            .map_err(map_sql_err)?;
            ch.consumed_at = Some(now);
            Ok(ch)
        })
    }

    /* =========================== Limits & Quotes =========================== */

    /// Returns a user's rolling usage since `since` using the indexed `quotes(user_id, created_at)` table.
    pub fn get_user_usage_since(
        &self,
        user_id: &str,
        since: DateTime<Utc>,
    ) -> AppResult<DailyUsage> {
        let conn = self.conn()?;
        compute_usage_since(&conn, user_id, since)
    }

    pub fn get_user_daily_usage(
        &self,
        user_id: &str,
        now: DateTime<Utc>,
    ) -> AppResult<DailyUsage> {
        self.get_user_usage_since(user_id, now - Duration::hours(24))
    }

    pub fn get_user_monthly_usage(
        &self,
        user_id: &str,
        now: DateTime<Utc>,
    ) -> AppResult<DailyUsage> {
        let month_start = Utc
            .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
            .single()
            .unwrap_or(now);
        self.get_user_usage_since(user_id, month_start)
    }

    pub fn daily_budget_for(
        &self,
        user_id: &str,
        max_orders: u32,
        max_spend_usd: Micros,
        now: DateTime<Utc>,
    ) -> AppResult<DailyBudget> {
        let usage = self.get_user_daily_usage(user_id, now)?;
        let resets_at = usage
            .oldest_at
            .map(|t| t + Duration::hours(24))
            .unwrap_or_else(|| now + Duration::hours(24));
        let remaining_orders = if max_orders > 0 {
            Some(max_orders.saturating_sub(usage.order_count))
        } else {
            None
        };
        let remaining_usd = if max_spend_usd.is_positive() {
            Micros((max_spend_usd.raw() - usage.spend_usd.raw()).max(0))
        } else {
            Micros::ZERO
        };
        let order_limit_hit = max_orders > 0 && usage.order_count >= max_orders;

        Ok(DailyBudget {
            usage,
            max_orders,
            max_spend_usd,
            order_limit_hit,
            remaining_usd,
            remaining_orders,
            resets_at,
        })
    }

    /// Atomically enforces daily order/spend limits, monthly spend limit, daily quote attempts,
    /// idempotency uniqueness, and optional cashback code reservation before inserting the [`Quote`].
    pub fn create_quote_with_limits(
        &self,
        quote: &Quote,
        policy: LimitPolicy,
        now: DateTime<Utc>,
    ) -> AppResult<()> {
        let data_json = serde_json::to_string(quote).map_err(map_serde_err)?;
        let day_key = now.format("%Y-%m-%d").to_string();

        self.with_immediate_tx(|tx| {
            // 1. Idempotency check
            if let Some(ref idem) = quote.idempotency_key {
                let exists: Option<String> = tx
                    .query_row(
                        "SELECT id FROM quotes WHERE idempotency_key = ?1",
                        params![idem],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(map_sql_err)?;
                if exists.is_some() {
                    return Err(AppError::Conflict(
                        "duplicate quote idempotency key".to_string(),
                    ));
                }
            }

            // 2. Enforce purchase budgets for real (non-test) quotes
            if !quote.test_mode {
                // Daily quote attempt ceiling (via daily_limits table)
                let attempts: u32 = tx
                    .query_row(
                        "SELECT quote_attempts FROM daily_limits WHERE user_id = ?1 AND window_date = ?2",
                        params![quote.user_id, day_key],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(map_sql_err)?
                    .unwrap_or(0);
                if policy.max_daily_quote_attempts > 0 && attempts >= policy.max_daily_quote_attempts
                {
                    return Err(AppError::DailyLimitExceeded {
                        message: format!(
                            "daily quote attempt limit ({}) reached",
                            policy.max_daily_quote_attempts
                        ),
                        resets_at: None,
                    });
                }

                // Rolling 24h order & spend limits
                let daily_since = now - Duration::hours(24);
                let daily = compute_usage_since(tx, &quote.user_id, daily_since)?;
                if policy.max_daily_orders > 0 && daily.order_count >= policy.max_daily_orders {
                    let resets = daily
                        .oldest_at
                        .map(|t| (t + Duration::hours(24)).to_rfc3339());
                    return Err(AppError::DailyLimitExceeded {
                        message: format!("daily order limit ({}) reached", policy.max_daily_orders),
                        resets_at: resets,
                    });
                }
                if policy.max_daily_spend_usd.is_positive() {
                    let projected = daily.spend_usd.checked_add(quote.product_usd).map_err(|_| {
                        AppError::BadRequest("spend total overflow".to_string())
                    })?;
                    if projected > policy.max_daily_spend_usd {
                        let resets = daily
                            .oldest_at
                            .map(|t| (t + Duration::hours(24)).to_rfc3339());
                        return Err(AppError::DailyLimitExceeded {
                            message: format!(
                                "daily spend limit (${}) exceeded",
                                policy.max_daily_spend_usd
                            ),
                            resets_at: resets,
                        });
                    }
                }

                // Calendar-month spend limit
                if policy.max_monthly_spend_usd.is_positive() {
                    let month_start = Utc
                        .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
                        .single()
                        .unwrap_or(now);
                    let monthly = compute_usage_since(tx, &quote.user_id, month_start)?;
                    let projected =
                        monthly.spend_usd.checked_add(quote.product_usd).map_err(|_| {
                            AppError::BadRequest("monthly spend overflow".to_string())
                        })?;
                    if projected > policy.max_monthly_spend_usd {
                        return Err(AppError::MonthlyLimitExceeded {
                            message: format!(
                                "monthly spend limit (${}) exceeded",
                                policy.max_monthly_spend_usd
                            ),
                        });
                    }
                }

                // Reserve cashback code slot atomically if code is applied
                if let Some(ref raw_code) = quote.cashback_code {
                    let code = raw_code.trim().to_ascii_uppercase();
                    if !code.is_empty() {
                        reserve_cashback_code_tx(tx, &code, &quote.user_id, quote.product_usd, now)?;
                    }
                }

                // Update daily_limits summary table
                let count_inc: i64 = if quote.counts_against_daily_budget(daily_since) {
                    1
                } else {
                    0
                };
                let spend_inc: i64 = if count_inc > 0 {
                    quote.product_usd.raw()
                } else {
                    0
                };
                tx.execute(
                    "INSERT INTO daily_limits
                     (user_id, window_date, order_count, spend_usd_micros, quote_attempts, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5)
                     ON CONFLICT(user_id, window_date) DO UPDATE SET
                        order_count = order_count + excluded.order_count,
                        spend_usd_micros = spend_usd_micros + excluded.spend_usd_micros,
                        quote_attempts = quote_attempts + 1,
                        updated_at = excluded.updated_at",
                    params![quote.user_id, day_key, count_inc, spend_inc, fmt_dt(now)],
                )
                .map_err(map_sql_err)?;
            }

            // 3. Insert quote row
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
                 )",
                params![
                    quote.id,
                    quote.user_id,
                    quote.idempotency_key,
                    quote.supplier_order_id,
                    quote.status,
                    quote.product_id,
                    quote.product_country,
                    quote.product_usd.raw(),
                    quote.payment_method,
                    quote.cashback_code,
                    quote.cashback_code_bps,
                    bool_to_int(quote.test_mode),
                    bool_to_int(quote.anonymous),
                    quote.rating,
                    quote.rating_tx,
                    fmt_dt(quote.expires_at),
                    quote.paid_at.map(fmt_dt),
                    quote.delivered_at.map(fmt_dt),
                    fmt_dt(quote.created_at),
                    fmt_dt(quote.updated_at),
                    data_json,
                ],
            )
            .map_err(map_sql_err)?;

            Ok(())
        })
    }

    pub fn get_quote(&self, id: &str) -> AppResult<Quote> {
        let conn = self.conn()?;
        let json: String = conn
            .query_row(
                "SELECT data_json FROM quotes WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| AppError::NotFound("quote not found".to_string()))?;
        serde_json::from_str(&json).map_err(map_serde_err)
    }

    pub fn get_quote_for_user(&self, id: &str, user_id: &str) -> AppResult<Quote> {
        let q = self.get_quote(id)?;
        if q.user_id != user_id {
            return Err(AppError::NotFound("quote not found".to_string()));
        }
        Ok(q)
    }

    pub fn get_quote_by_supplier_id(&self, supplier_order_id: &str) -> AppResult<Quote> {
        let conn = self.conn()?;
        let json: String = conn
            .query_row(
                "SELECT data_json FROM quotes WHERE supplier_order_id = ?1 LIMIT 1",
                params![supplier_order_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| AppError::NotFound("quote not found".to_string()))?;
        serde_json::from_str(&json).map_err(map_serde_err)
    }

    pub fn list_quotes_for_user(&self, user_id: &str, limit: usize) -> AppResult<Vec<Quote>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT data_json FROM quotes WHERE user_id = ?1 ORDER BY created_at DESC LIMIT ?2",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![user_id, limit as i64], |r| r.get::<_, String>(0))
            .map_err(map_sql_err)?;
        let mut out = Vec::new();
        for row in rows {
            let json = row.map_err(map_sql_err)?;
            out.push(serde_json::from_str(&json).map_err(map_serde_err)?);
        }
        Ok(out)
    }

    pub fn update_quote_status(
        &self,
        quote_id: &str,
        status: &str,
        supplier_status: Option<&str>,
        now: DateTime<Utc>,
    ) -> AppResult<Quote> {
        self.with_immediate_tx(|tx| {
            let json: String = tx
                .query_row(
                    "SELECT data_json FROM quotes WHERE id = ?1",
                    params![quote_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?
                .ok_or_else(|| AppError::NotFound("quote not found".to_string()))?;
            let mut q: Quote = serde_json::from_str(&json).map_err(map_serde_err)?;
            q.status = status.to_string();
            if let Some(ss) = supplier_status {
                q.supplier_status = Some(ss.to_string());
            }
            if q.paid_at.is_none()
                && matches!(status, "paid" | "processing" | "delivering" | "fulfilled")
            {
                q.paid_at = Some(now);
            }
            if q.delivered_at.is_none() && status == "fulfilled" {
                q.delivered_at = Some(now);
            }
            q.updated_at = now;
            let new_json = serde_json::to_string(&q).map_err(map_serde_err)?;
            tx.execute(
                "UPDATE quotes
                 SET status = ?1, paid_at = ?2, delivered_at = ?3, updated_at = ?4, data_json = ?5
                 WHERE id = ?6",
                params![
                    q.status,
                    q.paid_at.map(fmt_dt),
                    q.delivered_at.map(fmt_dt),
                    fmt_dt(q.updated_at),
                    new_json,
                    quote_id,
                ],
            )
            .map_err(map_sql_err)?;
            Ok(q)
        })
    }

    /* =========================== Orders =========================== */

    pub fn create_order(&self, order: &Order) -> AppResult<()> {
        let data_json = serde_json::to_string(order).map_err(map_serde_err)?;
        self.with_immediate_tx(|tx| {
            let exists: Option<String> = tx
                .query_row(
                    "SELECT id FROM orders WHERE idempotency_key = ?1",
                    params![order.idempotency_key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?;
            if exists.is_some() {
                return Err(AppError::Conflict(
                    "duplicate order idempotency key".to_string(),
                ));
            }
            tx.execute(
                "INSERT INTO orders (
                    id, user_id, idempotency_key, supplier_order_id, kind, category_id,
                    product_id, quantity, price_usd_micros, status, anonymous, rating,
                    rating_tx, created_at, updated_at, paid_at, delivered_at, data_json
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6,
                    ?7, ?8, ?9, ?10, ?11, ?12,
                    ?13, ?14, ?15, ?16, ?17, ?18
                 )",
                params![
                    order.id,
                    order.user_id,
                    order.idempotency_key,
                    order.supplier_order_id,
                    order.kind,
                    order.category_id,
                    order.product_id,
                    order.quantity,
                    order.price_usd.raw(),
                    order.status,
                    bool_to_int(order.anonymous),
                    order.rating,
                    order.rating_tx,
                    fmt_dt(order.created_at),
                    fmt_dt(order.updated_at),
                    order.paid_at.map(fmt_dt),
                    order.delivered_at.map(fmt_dt),
                    data_json,
                ],
            )
            .map_err(map_sql_err)?;
            Ok(())
        })
    }

    pub fn get_order(&self, id: &str) -> AppResult<Order> {
        let conn = self.conn()?;
        let json: String = conn
            .query_row(
                "SELECT data_json FROM orders WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| AppError::NotFound("order not found".to_string()))?;
        serde_json::from_str(&json).map_err(map_serde_err)
    }

    pub fn get_order_for_user(&self, id: &str, user_id: &str) -> AppResult<Order> {
        let o = self.get_order(id)?;
        if o.user_id != user_id {
            return Err(AppError::NotFound("order not found".to_string()));
        }
        Ok(o)
    }

    pub fn get_order_by_supplier_id(&self, supplier_order_id: &str) -> AppResult<Order> {
        let conn = self.conn()?;
        let json: String = conn
            .query_row(
                "SELECT data_json FROM orders WHERE supplier_order_id = ?1 LIMIT 1",
                params![supplier_order_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| AppError::NotFound("order not found".to_string()))?;
        serde_json::from_str(&json).map_err(map_serde_err)
    }

    pub fn list_orders_for_user(&self, user_id: &str, limit: usize) -> AppResult<Vec<Order>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT data_json FROM orders WHERE user_id = ?1 ORDER BY created_at DESC LIMIT ?2",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![user_id, limit as i64], |r| r.get::<_, String>(0))
            .map_err(map_sql_err)?;
        let mut out = Vec::new();
        for row in rows {
            let json = row.map_err(map_sql_err)?;
            out.push(serde_json::from_str(&json).map_err(map_serde_err)?);
        }
        Ok(out)
    }

    pub fn update_order_status(
        &self,
        order_id: &str,
        status: &str,
        fulfillment: Option<serde_json::Value>,
        now: DateTime<Utc>,
    ) -> AppResult<Order> {
        self.with_immediate_tx(|tx| {
            let json: String = tx
                .query_row(
                    "SELECT data_json FROM orders WHERE id = ?1",
                    params![order_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?
                .ok_or_else(|| AppError::NotFound("order not found".to_string()))?;
            let mut o: Order = serde_json::from_str(&json).map_err(map_serde_err)?;
            if let Some(f) = fulfillment {
                o.fulfillment = Some(f);
            }
            o.status = status.to_string();
            o.updated_at = now;
            if o.paid_at.is_none()
                && matches!(status, "processing" | "delivering" | "delivered" | "fulfilled")
            {
                o.paid_at = Some(now);
            }
            if o.delivered_at.is_none() && o.is_delivered() {
                o.delivered_at = Some(now);
            }
            let new_json = serde_json::to_string(&o).map_err(map_serde_err)?;
            tx.execute(
                "UPDATE orders
                 SET status = ?1, paid_at = ?2, delivered_at = ?3, updated_at = ?4, data_json = ?5
                 WHERE id = ?6",
                params![
                    o.status,
                    o.paid_at.map(fmt_dt),
                    o.delivered_at.map(fmt_dt),
                    fmt_dt(o.updated_at),
                    new_json,
                    order_id,
                ],
            )
            .map_err(map_sql_err)?;
            Ok(o)
        })
    }

    /* =========================== Ratings & Intents =========================== */

    pub fn save_rating_intent(&self, intent: &RatingIntent) -> AppResult<()> {
        self.with_immediate_tx(|tx| {
            let existing: Option<(String, String, String)> = tx
                .query_row(
                    "SELECT kind, target_id, user_id FROM rating_intents WHERE intent_key = ?1",
                    params![intent.intent_key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(map_sql_err)?;
            if let Some((k, t, u)) = existing {
                if k != intent.kind || t != intent.target_id || u != intent.user_id {
                    return Err(AppError::Conflict(
                        "finish the pending rating for your other purchase first".to_string(),
                    ));
                }
                return Ok(());
            }
            tx.execute(
                "INSERT INTO rating_intents (intent_key, kind, target_id, user_id, buyer, recipient, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    intent.intent_key,
                    intent.kind,
                    intent.target_id,
                    intent.user_id,
                    intent.buyer,
                    intent.recipient,
                    fmt_dt(intent.created_at),
                ],
            )
            .map_err(map_sql_err)?;
            Ok(())
        })
    }

    /// Atomically validates and records a verified on-chain rating, updates the parent quote/order,
    /// consumes any matching rating intent, and returns the updated [`RatingAggregate`].
    pub fn apply_rating(&self, sub: &RatingSubmission) -> AppResult<RatingAggregate> {
        if !(1..=5).contains(&sub.stars) || sub.tx_hash.trim().is_empty() {
            return Err(AppError::BadRequest(
                "stars (1-5) and tx_hash are required".to_string(),
            ));
        }
        let tx_hash_lower = sub.tx_hash.trim().to_ascii_lowercase();

        self.with_immediate_tx(|tx| {
            // Check comments toggle
            if sub.comment.as_deref().is_some_and(|c| !c.is_empty()) {
                let off: Option<String> = tx
                    .query_row(
                        "SELECT value_json FROM kv_settings WHERE key = ?1",
                        params![RATING_COMMENTS_OFF_KV_KEY],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(map_sql_err)?;
                if off.as_deref() == Some("true") {
                    return Err(AppError::comments_off());
                }
            }

            // Ensure tx_hash has never been used before
            let tx_used: Option<String> = tx
                .query_row(
                    "SELECT id FROM ratings WHERE tx_hash = ?1",
                    params![tx_hash_lower],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?;
            if tx_used.is_some() {
                return Err(AppError::rating_tx_used());
            }

            let (test_mode, anonymous, product_id) = match sub.kind.as_str() {
                "quote" => {
                    let json: String = tx
                        .query_row(
                            "SELECT data_json FROM quotes WHERE id = ?1",
                            params![sub.target_id],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(map_sql_err)?
                        .ok_or_else(|| AppError::NotFound("quote not found".to_string()))?;
                    let mut q: Quote = serde_json::from_str(&json).map_err(map_serde_err)?;
                    if q.user_id != sub.user_id {
                        return Err(AppError::NotFound("quote not found".to_string()));
                    }
                    if q.status != "fulfilled" {
                        return Err(AppError::Conflict(
                            "purchase must be delivered before rating".to_string(),
                        ));
                    }
                    if q.rating > 0 && q.rating == sub.stars && q.rating_comment == sub.comment {
                        return Err(AppError::rating_repeat());
                    }
                    if sub.max_ratings > 0 && q.rating_edits >= sub.max_ratings {
                        return Err(AppError::rating_limit());
                    }
                    q.rating = sub.stars;
                    q.rated_at = Some(sub.now);
                    q.rating_tx = Some(tx_hash_lower.clone());
                    q.rating_comment = sub.comment.clone();
                    q.rating_edits += 1;
                    q.updated_at = sub.now;
                    let updated = serde_json::to_string(&q).map_err(map_serde_err)?;
                    tx.execute(
                        "UPDATE quotes SET rating = ?1, rating_tx = ?2, updated_at = ?3, data_json = ?4
                         WHERE id = ?5",
                        params![q.rating, q.rating_tx, fmt_dt(q.updated_at), updated, q.id],
                    )
                    .map_err(map_sql_err)?;
                    (q.test_mode, q.anonymous, q.product_id)
                }
                "order" => {
                    let json: String = tx
                        .query_row(
                            "SELECT data_json FROM orders WHERE id = ?1",
                            params![sub.target_id],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(map_sql_err)?
                        .ok_or_else(|| AppError::NotFound("order not found".to_string()))?;
                    let mut o: Order = serde_json::from_str(&json).map_err(map_serde_err)?;
                    if o.user_id != sub.user_id {
                        return Err(AppError::NotFound("order not found".to_string()));
                    }
                    if !o.is_delivered() {
                        return Err(AppError::Conflict(
                            "order must be delivered before rating".to_string(),
                        ));
                    }
                    if o.rating > 0 && o.rating == sub.stars && o.rating_comment == sub.comment {
                        return Err(AppError::rating_repeat());
                    }
                    if sub.max_ratings > 0 && o.rating_edits >= sub.max_ratings {
                        return Err(AppError::rating_limit());
                    }
                    o.rating = sub.stars;
                    o.rated_at = Some(sub.now);
                    o.rating_tx = Some(tx_hash_lower.clone());
                    o.rating_comment = sub.comment.clone();
                    o.rating_edits += 1;
                    o.updated_at = sub.now;
                    let updated = serde_json::to_string(&o).map_err(map_serde_err)?;
                    tx.execute(
                        "UPDATE orders SET rating = ?1, rating_tx = ?2, updated_at = ?3, data_json = ?4
                         WHERE id = ?5",
                        params![o.rating, o.rating_tx, fmt_dt(o.updated_at), updated, o.id],
                    )
                    .map_err(map_sql_err)?;
                    (false, o.anonymous, o.product_id)
                }
                _ => {
                    return Err(AppError::BadRequest(
                        "invalid rating target kind".to_string(),
                    ))
                }
            };

            let rating_id = Uuid::new_v4().to_string();
            let public_addr = if anonymous {
                None
            } else {
                sub.buyer_address.clone()
            };
            tx.execute(
                "INSERT INTO ratings (
                    id, kind, target_id, user_id, stars, comment, tx_hash,
                    hidden, test_mode, anonymous, address, product, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9, ?10, ?11, ?12)",
                params![
                    rating_id,
                    sub.kind,
                    sub.target_id,
                    sub.user_id,
                    sub.stars,
                    sub.comment,
                    tx_hash_lower,
                    bool_to_int(test_mode),
                    bool_to_int(anonymous),
                    public_addr,
                    product_id,
                    fmt_dt(sub.now),
                ],
            )
            .map_err(map_sql_err)?;

            if let Some(ref key) = sub.intent_key {
                tx.execute(
                    "DELETE FROM rating_intents WHERE intent_key = ?1",
                    params![key],
                )
                .map_err(map_sql_err)?;
            }

            compute_rating_aggregate(tx, false)
        })
    }

    pub fn get_rating_aggregate(&self, include_test: bool) -> AppResult<RatingAggregate> {
        let conn = self.conn()?;
        compute_rating_aggregate(&conn, include_test)
    }

    pub fn list_ratings(&self, include_test: bool, limit: usize) -> AppResult<Vec<Rating>> {
        let conn = self.conn()?;
        let sql = if include_test {
            "SELECT id, kind, target_id, user_id, stars, comment, tx_hash, hidden, test_mode, anonymous, address, product, created_at
             FROM ratings ORDER BY created_at DESC LIMIT ?1"
        } else {
            "SELECT id, kind, target_id, user_id, stars, comment, tx_hash, hidden, test_mode, anonymous, address, product, created_at
             FROM ratings WHERE test_mode = 0 AND hidden = 0 ORDER BY created_at DESC LIMIT ?1"
        };
        let mut stmt = conn.prepare(sql).map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                let created: String = r.get(12)?;
                Ok(Rating {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    target_id: r.get(2)?,
                    user_id: r.get(3)?,
                    stars: r.get(4)?,
                    comment: r.get(5)?,
                    tx_hash: r.get(6)?,
                    hidden: r.get::<_, i64>(7)? != 0,
                    test_mode: r.get::<_, i64>(8)? != 0,
                    anonymous: r.get::<_, i64>(9)? != 0,
                    address: r.get(10)?,
                    product: r.get(11)?,
                    created_at: parse_dt(&created),
                })
            })
            .map_err(map_sql_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(map_sql_err)?);
        }
        Ok(out)
    }

    /* =========================== Activity Feed =========================== */

    pub fn record_activity(&self, item: &ActivityItem) -> AppResult<()> {
        let data_json = item
            .metadata
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(map_serde_err)?;
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO activity (
                id, user_id, kind, ref_id, product_id, amount_usd_micros,
                estimated_nim, status, anonymous, test_mode, address, created_at, data_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                item.id,
                item.user_id,
                item.kind,
                item.ref_id,
                item.product_id,
                item.amount_usd.raw(),
                item.estimated_nim,
                item.status,
                bool_to_int(item.anonymous),
                bool_to_int(item.test_mode),
                item.address,
                fmt_dt(item.created_at),
                data_json,
            ],
        )
        .map_err(map_sql_err)?;
        Ok(())
    }

    pub fn list_public_activity(
        &self,
        include_test: bool,
        limit: usize,
    ) -> AppResult<Vec<ActivityItem>> {
        let conn = self.conn()?;
        let sql = if include_test {
            "SELECT id, user_id, kind, ref_id, product_id, amount_usd_micros, estimated_nim,
                    status, anonymous, test_mode, address, created_at, data_json
             FROM activity ORDER BY created_at DESC LIMIT ?1"
        } else {
            "SELECT id, user_id, kind, ref_id, product_id, amount_usd_micros, estimated_nim,
                    status, anonymous, test_mode, address, created_at, data_json
             FROM activity WHERE test_mode = 0 ORDER BY created_at DESC LIMIT ?1"
        };
        let mut stmt = conn.prepare(sql).map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![limit as i64], row_to_activity)
            .map_err(map_sql_err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(map_sql_err)?);
        }
        Ok(out)
    }

    /* =========================== Cashback Ledger & Codes =========================== */

    /// Atomically enqueues a one-shot cashback payout (unique per `quote_id`).
    pub fn enqueue_cashback(&self, record: &CashbackRecord) -> AppResult<()> {
        let data_json = serde_json::to_string(record).map_err(map_serde_err)?;
        self.with_immediate_tx(|tx| {
            let exists: Option<String> = tx
                .query_row(
                    "SELECT id FROM cashback_ledger WHERE quote_id = ?1",
                    params![record.quote_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?;
            if exists.is_some() {
                return Err(AppError::Conflict(
                    "cashback already enqueued for quote".to_string(),
                ));
            }
            tx.execute(
                "INSERT INTO cashback_ledger (
                    id, quote_id, user_id, recipient, product_id, bps, amount_luna,
                    boost_luna, status, cashback_code, cashback_destination, tx_hash,
                    test_mode, created_at, updated_at, paid_at, data_json
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                    ?8, ?9, ?10, ?11, ?12,
                    ?13, ?14, ?15, ?16, ?17
                 )",
                params![
                    record.id,
                    record.quote_id,
                    record.user_id,
                    record.recipient,
                    record.product_id,
                    record.bps,
                    record.amount_luna.raw(),
                    record.boost_luna.raw(),
                    record.status,
                    record.cashback_code,
                    record.cashback_destination,
                    record.tx_hash,
                    bool_to_int(record.test_mode),
                    fmt_dt(record.created_at),
                    fmt_dt(record.updated_at),
                    record.paid_at.map(fmt_dt),
                    data_json,
                ],
            )
            .map_err(map_sql_err)?;
            Ok(())
        })
    }

    pub fn get_cashback_by_quote(&self, quote_id: &str) -> AppResult<CashbackRecord> {
        let conn = self.conn()?;
        let json: String = conn
            .query_row(
                "SELECT data_json FROM cashback_ledger WHERE quote_id = ?1",
                params![quote_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| AppError::NotFound("cashback record not found".to_string()))?;
        serde_json::from_str(&json).map_err(map_serde_err)
    }

    /// Atomically transitions a cashback payout status (e.g. `queued` -> `sending` -> `paid`).
    pub fn update_cashback_status(
        &self,
        id: &str,
        status: &str,
        tx_hash: Option<&str>,
        last_error: Option<&str>,
        now: DateTime<Utc>,
    ) -> AppResult<CashbackRecord> {
        self.with_immediate_tx(|tx| {
            let json: String = tx
                .query_row(
                    "SELECT data_json FROM cashback_ledger WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?
                .ok_or_else(|| AppError::NotFound("cashback record not found".to_string()))?;
            let mut rec: CashbackRecord = serde_json::from_str(&json).map_err(map_serde_err)?;
            rec.status = status.to_string();
            if let Some(h) = tx_hash {
                rec.tx_hash = Some(h.to_string());
            }
            rec.last_error = last_error.map(|s| s.to_string());
            rec.updated_at = now;
            if status == "sending" && rec.sending_at.is_none() {
                rec.sending_at = Some(now);
            }
            if status == "paid" && rec.paid_at.is_none() {
                rec.paid_at = Some(now);
            }
            let new_json = serde_json::to_string(&rec).map_err(map_serde_err)?;
            tx.execute(
                "UPDATE cashback_ledger
                 SET status = ?1, tx_hash = ?2, updated_at = ?3, paid_at = ?4, data_json = ?5
                 WHERE id = ?6",
                params![
                    rec.status,
                    rec.tx_hash,
                    fmt_dt(rec.updated_at),
                    rec.paid_at.map(fmt_dt),
                    new_json,
                    id,
                ],
            )
            .map_err(map_sql_err)?;
            Ok(rec)
        })
    }

    pub fn list_cashback_for_user(
        &self,
        user_id: &str,
        limit: usize,
    ) -> AppResult<Vec<CashbackRecord>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT data_json FROM cashback_ledger WHERE user_id = ?1 ORDER BY created_at DESC LIMIT ?2",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![user_id, limit as i64], |r| r.get::<_, String>(0))
            .map_err(map_sql_err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r.map_err(map_sql_err)?).map_err(map_serde_err)?);
        }
        Ok(out)
    }

    pub fn upsert_cashback_code(&self, code: &CashbackCode) -> AppResult<()> {
        let norm_code = code.code.trim().to_ascii_uppercase();
        if norm_code.is_empty() {
            return Err(AppError::validation("code", "cashback code is required"));
        }
        let mut normalized = code.clone();
        normalized.code = norm_code.clone();
        let rules_json = serde_json::to_string(&normalized).map_err(map_serde_err)?;
        let conn = self.conn()?;
        conn.execute(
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
        )
        .map_err(map_sql_err)?;
        Ok(())
    }

    pub fn get_cashback_code(&self, code: &str) -> AppResult<CashbackCode> {
        let norm = code.trim().to_ascii_uppercase();
        let conn = self.conn()?;
        conn.query_row(
            "SELECT rules_json, committed, reserved, paid_usd_micros, reserved_usd_micros, enabled
             FROM cashback_codes WHERE code = ?1",
            params![norm],
            |r| {
                let json: String = r.get(0)?;
                let committed: u32 = r.get(1)?;
                let reserved: u32 = r.get(2)?;
                let paid_usd: i64 = r.get(3)?;
                let reserved_usd: i64 = r.get(4)?;
                let enabled: i64 = r.get(5)?;
                Ok((json, committed, reserved, paid_usd, reserved_usd, enabled != 0))
            },
        )
        .optional()
        .map_err(map_sql_err)?
        .map(|(json, committed, reserved, paid_usd, reserved_usd, enabled)| {
            let mut c: CashbackCode = serde_json::from_str(&json).map_err(map_serde_err)?;
            c.committed = committed;
            c.reserved = reserved;
            c.paid_usd = Micros(paid_usd);
            c.reserved_usd = Micros(reserved_usd);
            c.enabled = enabled;
            Ok(c)
        })
        .transpose()?
        .ok_or_else(|| AppError::NotFound("cashback code not found".to_string()))
    }

    /// Atomically commits a reserved cashback code slot when the quote fulfills.
    pub fn commit_cashback_code_redemption(
        &self,
        code: &str,
        reserved_estimate_usd: Micros,
        actual_paid_usd: Micros,
        now: DateTime<Utc>,
    ) -> AppResult<()> {
        let norm = code.trim().to_ascii_uppercase();
        self.with_immediate_tx(|tx| {
            let updated = tx
                .execute(
                    "UPDATE cashback_codes
                     SET reserved = MAX(0, reserved - 1),
                         committed = committed + 1,
                         reserved_usd_micros = MAX(0, reserved_usd_micros - ?1),
                         paid_usd_micros = paid_usd_micros + ?2,
                         updated_at = ?3
                     WHERE code = ?4",
                    params![
                        reserved_estimate_usd.raw(),
                        actual_paid_usd.raw(),
                        fmt_dt(now),
                        norm
                    ],
                )
                .map_err(map_sql_err)?;
            if updated == 0 {
                return Err(AppError::NotFound("cashback code not found".to_string()));
            }
            Ok(())
        })
    }

    /// Atomically releases a reserved cashback code slot when a quote expires or fails.
    pub fn release_cashback_code_redemption(
        &self,
        code: &str,
        reserved_estimate_usd: Micros,
        now: DateTime<Utc>,
    ) -> AppResult<()> {
        let norm = code.trim().to_ascii_uppercase();
        self.with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE cashback_codes
                 SET reserved = MAX(0, reserved - 1),
                     reserved_usd_micros = MAX(0, reserved_usd_micros - ?1),
                     updated_at = ?2
                 WHERE code = ?3",
                params![reserved_estimate_usd.raw(), fmt_dt(now), norm],
            )
            .map_err(map_sql_err)?;
            Ok(())
        })
    }

    /* =========================== Quizzes & Entries =========================== */

    pub fn upsert_quiz(&self, quiz: &Quiz) -> AppResult<()> {
        let data_json = serde_json::to_string(quiz).map_err(map_serde_err)?;
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO quizzes (id, title, status, starts_at, ends_at, participants, created_at, updated_at, data_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                status = excluded.status,
                starts_at = excluded.starts_at,
                ends_at = excluded.ends_at,
                participants = excluded.participants,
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
        )
        .map_err(map_sql_err)?;
        Ok(())
    }

    pub fn get_quiz(&self, id: &str) -> AppResult<Quiz> {
        let conn = self.conn()?;
        let (json, participants): (String, u32) = conn
            .query_row(
                "SELECT data_json, participants FROM quizzes WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| AppError::NotFound("quiz not found".to_string()))?;
        let mut q: Quiz = serde_json::from_str(&json).map_err(map_serde_err)?;
        q.participants = participants;
        Ok(q)
    }

    /// Atomically records one user's quiz entry (one attempt per user per competition)
    /// and increments the quiz's participant counter.
    pub fn submit_quiz_entry(&self, entry: &QuizEntry) -> AppResult<()> {
        let answers_json = serde_json::to_string(&entry.answers).map_err(map_serde_err)?;
        self.with_immediate_tx(|tx| {
            let status: Option<String> = tx
                .query_row(
                    "SELECT status FROM quizzes WHERE id = ?1",
                    params![entry.competition_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?;
            match status.as_deref() {
                None => return Err(AppError::NotFound("quiz not found".to_string())),
                Some(s) if s != "open" && s != "published" => {
                    return Err(AppError::Conflict("quiz is not open".to_string()))
                }
                _ => {}
            }

            let exists: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM quiz_entries WHERE competition_id = ?1 AND user_id = ?2",
                    params![entry.competition_id, entry.user_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?;
            if exists.is_some() {
                return Err(AppError::Conflict(
                    "quiz entry already exists for this user".to_string(),
                ));
            }

            tx.execute(
                "INSERT INTO quiz_entries
                 (competition_id, user_id, started_at, submitted_at, score, points_micros, prize_email, answers_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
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
            )
            .map_err(map_sql_err)?;

            tx.execute(
                "UPDATE quizzes SET participants = participants + 1 WHERE id = ?1",
                params![entry.competition_id],
            )
            .map_err(map_sql_err)?;
            Ok(())
        })
    }

    pub fn list_quiz_entries(&self, competition_id: &str) -> AppResult<Vec<QuizEntry>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT competition_id, user_id, started_at, submitted_at, score, points_micros, prize_email, answers_json
                 FROM quiz_entries WHERE competition_id = ?1
                 ORDER BY points_micros DESC, submitted_at ASC",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![competition_id], |r| {
                let started: String = r.get(2)?;
                let submitted: Option<String> = r.get(3)?;
                let answers_str: String = r.get(7)?;
                Ok(QuizEntry {
                    competition_id: r.get(0)?,
                    user_id: r.get(1)?,
                    started_at: parse_dt(&started),
                    submitted_at: submitted.as_deref().and_then(parse_dt_opt),
                    score: r.get(4)?,
                    points_micros: r.get(5)?,
                    prize_email: r.get(6)?,
                    answers: serde_json::from_str(&answers_str).unwrap_or_default(),
                })
            })
            .map_err(map_sql_err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(map_sql_err)?);
        }
        Ok(out)
    }

    /* =========================== Support Tickets & Messages =========================== */

    pub fn create_support_ticket(
        &self,
        mut ticket: SupportTicket,
        first_message: &str,
    ) -> AppResult<(SupportTicket, SupportMessage)> {
        let msg_text = first_message.trim();
        if ticket.user_id.trim().is_empty()
            || ticket.subject.trim().is_empty()
            || msg_text.is_empty()
        {
            return Err(AppError::BadRequest(
                "missing required support ticket fields".to_string(),
            ));
        }

        let now = Utc::now();
        if ticket.id.is_empty() {
            ticket.id = Uuid::new_v4().to_string();
        }
        ticket.status = "open".to_string();
        ticket.last_message_by = "user".to_string();
        ticket.message_count = 1;
        ticket.last_message_snippet = make_snippet(msg_text, 120);
        ticket.created_at = now;
        ticket.updated_at = now;

        let msg = SupportMessage {
            id: Uuid::new_v4().to_string(),
            ticket_id: ticket.id.clone(),
            order_id: ticket.order_id.clone(),
            sender: "user".to_string(),
            sender_id: ticket.user_id.clone(),
            message: msg_text.to_string(),
            created_at: now,
        };

        self.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO support_tickets (
                    id, user_id, user_address, order_id, order_kind, product_id,
                    subject, status, last_message_snippet, last_message_by,
                    message_count, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    ticket.id,
                    ticket.user_id,
                    ticket.user_address,
                    ticket.order_id,
                    ticket.order_kind,
                    ticket.product_id,
                    ticket.subject,
                    ticket.status,
                    ticket.last_message_snippet,
                    ticket.last_message_by,
                    ticket.message_count,
                    fmt_dt(ticket.created_at),
                    fmt_dt(ticket.updated_at),
                ],
            )
            .map_err(map_sql_err)?;

            tx.execute(
                "INSERT INTO support_messages (id, ticket_id, order_id, sender, sender_id, message, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    msg.id,
                    msg.ticket_id,
                    msg.order_id,
                    msg.sender,
                    msg.sender_id,
                    msg.message,
                    fmt_dt(msg.created_at),
                ],
            )
            .map_err(map_sql_err)?;
            Ok(())
        })?;

        Ok((ticket, msg))
    }

    pub fn add_support_message(
        &self,
        ticket_id: &str,
        sender: &str,
        sender_id: &str,
        message_text: &str,
        new_status: Option<&str>,
    ) -> AppResult<SupportMessage> {
        let trimmed = message_text.trim();
        if trimmed.is_empty() {
            return Err(AppError::validation("message", "message cannot be empty"));
        }
        let now = Utc::now();
        self.with_immediate_tx(|tx| {
            let (order_id, cur_status): (Option<String>, String) = tx
                .query_row(
                    "SELECT order_id, status FROM support_tickets WHERE id = ?1",
                    params![ticket_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(map_sql_err)?
                .ok_or_else(|| AppError::NotFound("support ticket not found".to_string()))?;

            if sender != "admin_note" {
                let next_status = match new_status {
                    Some(s) if !s.is_empty() => s.to_string(),
                    _ if sender == "admin" => "waiting_user".to_string(),
                    _ => "waiting_admin".to_string(),
                };
                let snippet = make_snippet(trimmed, 120);
                tx.execute(
                    "UPDATE support_tickets
                     SET status = ?1, last_message_snippet = ?2, last_message_by = ?3,
                         message_count = message_count + 1, updated_at = ?4
                     WHERE id = ?5",
                    params![next_status, snippet, sender, fmt_dt(now), ticket_id],
                )
                .map_err(map_sql_err)?;
            } else {
                let _ = cur_status; // Internal admin_note leaves buyer-visible ticket meta untouched.
            }

            let msg = SupportMessage {
                id: Uuid::new_v4().to_string(),
                ticket_id: ticket_id.to_string(),
                order_id,
                sender: sender.to_string(),
                sender_id: sender_id.to_string(),
                message: trimmed.to_string(),
                created_at: now,
            };
            tx.execute(
                "INSERT INTO support_messages (id, ticket_id, order_id, sender, sender_id, message, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    msg.id,
                    msg.ticket_id,
                    msg.order_id,
                    msg.sender,
                    msg.sender_id,
                    msg.message,
                    fmt_dt(msg.created_at),
                ],
            )
            .map_err(map_sql_err)?;
            Ok(msg)
        })
    }

    pub fn get_support_ticket(&self, ticket_id: &str) -> AppResult<SupportTicket> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT id, user_id, user_address, order_id, order_kind, product_id, subject,
                    status, last_message_snippet, last_message_by, message_count, created_at, updated_at
             FROM support_tickets WHERE id = ?1",
            params![ticket_id],
            row_to_support_ticket,
        )
        .optional()
        .map_err(map_sql_err)?
        .ok_or_else(|| AppError::NotFound("support ticket not found".to_string()))
    }

    pub fn get_ticket_messages(
        &self,
        ticket_id: &str,
        include_admin_notes: bool,
    ) -> AppResult<Vec<SupportMessage>> {
        let conn = self.conn()?;
        let sql = if include_admin_notes {
            "SELECT id, ticket_id, order_id, sender, sender_id, message, created_at
             FROM support_messages WHERE ticket_id = ?1 ORDER BY created_at ASC"
        } else {
            "SELECT id, ticket_id, order_id, sender, sender_id, message, created_at
             FROM support_messages WHERE ticket_id = ?1 AND sender != 'admin_note' ORDER BY created_at ASC"
        };
        let mut stmt = conn.prepare(sql).map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![ticket_id], |r| {
                let created: String = r.get(6)?;
                Ok(SupportMessage {
                    id: r.get(0)?,
                    ticket_id: r.get(1)?,
                    order_id: r.get(2)?,
                    sender: r.get(3)?,
                    sender_id: r.get(4)?,
                    message: r.get(5)?,
                    created_at: parse_dt(&created),
                })
            })
            .map_err(map_sql_err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(map_sql_err)?);
        }
        Ok(out)
    }

    pub fn count_open_support_tickets_for_user(&self, user_id: &str) -> AppResult<u32> {
        let conn = self.conn()?;
        let count: u32 = conn
            .query_row(
                "SELECT COUNT(*) FROM support_tickets
                 WHERE user_id = ?1 AND status IN ('open', 'waiting_user', 'waiting_admin')",
                params![user_id],
                |r| r.get(0),
            )
            .map_err(map_sql_err)?;
        Ok(count)
    }

    /* =========================== Admin, Audit & Settings =========================== */

    /// CRIT-01 remediation: atomically creates the initial admin ONLY if zero admins exist.
    pub fn bootstrap_admin_once(&self, admin: &AdminUser) -> AppResult<()> {
        self.with_immediate_tx(|tx| {
            let count: i64 = tx
                .query_row("SELECT COUNT(*) FROM admin_users", [], |r| r.get(0))
                .map_err(map_sql_err)?;
            if count > 0 {
                return Err(AppError::Forbidden(
                    "admin bootstrap already completed".into(),
                ));
            }
            let trimmed = admin.username.trim();
            let lower = trimmed.to_ascii_lowercase();
            tx.execute(
                "INSERT INTO admin_users (id, username, username_lower, password_hash, totp_secret, disabled, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    admin.id,
                    trimmed,
                    lower,
                    admin.password_hash,
                    admin.totp_secret,
                    if admin.disabled { 1 } else { 0 },
                    admin.created_at.to_rfc3339(),
                ],
            )
            .map_err(map_sql_err)?;
            Ok(())
        })
    }

    pub fn create_admin_user(&self, admin: &AdminUser) -> AppResult<()> {
        let username_lower = admin.username.trim().to_ascii_lowercase();
        if username_lower.is_empty()
            || admin.password_hash.is_empty()
            || admin.totp_secret.is_empty()
        {
            return Err(AppError::BadRequest(
                "admin identity is incomplete".to_string(),
            ));
        }
        self.with_immediate_tx(|tx| {
            let exists: Option<String> = tx
                .query_row(
                    "SELECT id FROM admin_users WHERE username_lower = ?1",
                    params![username_lower],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?;
            if exists.is_some() {
                return Err(AppError::Conflict(
                    "admin username already exists".to_string(),
                ));
            }
            tx.execute(
                "INSERT INTO admin_users (id, username_lower, username, password_hash, totp_secret, disabled, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    admin.id,
                    username_lower,
                    admin.username.trim(),
                    admin.password_hash,
                    admin.totp_secret,
                    bool_to_int(admin.disabled),
                    fmt_dt(admin.created_at),
                ],
            )
            .map_err(map_sql_err)?;
            Ok(())
        })
    }

    pub fn find_admin_by_username(&self, username: &str) -> AppResult<AdminUser> {
        let lower = username.trim().to_ascii_lowercase();
        let conn = self.conn()?;
        conn.query_row(
            "SELECT id, username, password_hash, totp_secret, disabled, created_at
             FROM admin_users WHERE username_lower = ?1",
            params![lower],
            |r| {
                let created: String = r.get(5)?;
                Ok(AdminUser {
                    id: r.get(0)?,
                    username: r.get(1)?,
                    password_hash: r.get(2)?,
                    totp_secret: r.get(3)?,
                    disabled: r.get::<_, i64>(4)? != 0,
                    created_at: parse_dt(&created),
                })
            },
        )
        .optional()
        .map_err(map_sql_err)?
        .ok_or_else(|| AppError::NotFound("admin user not found".to_string()))
    }

    pub fn write_audit_entry(&self, entry: &AuditEntry) -> AppResult<()> {
        if entry.action.trim().is_empty() {
            return Err(AppError::validation("action", "audit action is required"));
        }
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO audit_log (id, admin_id, action, ip, user_agent, detail, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                entry.id,
                entry.admin_id,
                entry.action,
                entry.ip,
                entry.user_agent,
                entry.detail,
                fmt_dt(entry.created_at),
            ],
        )
        .map_err(map_sql_err)?;
        Ok(())
    }

    pub fn list_audit_entries(&self, limit: usize) -> AppResult<Vec<AuditEntry>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, admin_id, action, ip, user_agent, detail, created_at
                 FROM audit_log ORDER BY created_at DESC LIMIT ?1",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                let created: String = r.get(6)?;
                Ok(AuditEntry {
                    id: r.get(0)?,
                    admin_id: r.get(1)?,
                    action: r.get(2)?,
                    ip: r.get(3)?,
                    user_agent: r.get(4)?,
                    detail: r.get(5)?,
                    created_at: parse_dt(&created),
                })
            })
            .map_err(map_sql_err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(map_sql_err)?);
        }
        Ok(out)
    }

    pub fn set_kv_setting(
        &self,
        key: &str,
        value_json: &str,
        updated_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> AppResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO kv_settings (key, value_json, updated_at, updated_by)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(key) DO UPDATE SET
                value_json = excluded.value_json,
                updated_at = excluded.updated_at,
                updated_by = excluded.updated_by",
            params![key, value_json, fmt_dt(now), updated_by],
        )
        .map_err(map_sql_err)?;
        Ok(())
    }

    pub fn get_kv_setting(&self, key: &str) -> AppResult<Option<String>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err)
    }

    pub fn delete_kv_setting(&self, key: &str) -> AppResult<()> {
        let conn = self.conn()?;
        conn.execute("DELETE FROM kv_settings WHERE key = ?1", params![key])
            .map_err(map_sql_err)?;
        Ok(())
    }

    pub fn get_catalog_rules(&self) -> AppResult<CatalogRules> {
        match self.get_kv_setting(CATALOG_RULES_KV_KEY)? {
            None => {
                let mut r = CatalogRules::default();
                r.normalize();
                Ok(r)
            }
            Some(raw) => {
                let mut r: CatalogRules = serde_json::from_str(&raw).map_err(map_serde_err)?;
                r.normalize();
                Ok(r)
            }
        }
    }

    pub fn set_catalog_rules(
        &self,
        mut rules: CatalogRules,
        updated_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> AppResult<CatalogRules> {
        if rules.max_face_value_usd < 0.0 || rules.max_face_value_usd > 1_000_000.0 {
            return Err(AppError::validation(
                "max_face_value_usd",
                "must be between 0 and 1,000,000",
            ));
        }
        rules.normalize();
        rules.updated_at = Some(now);
        rules.updated_by = updated_by.map(|s| s.to_string());
        let json = serde_json::to_string(&rules).map_err(map_serde_err)?;
        self.set_kv_setting(CATALOG_RULES_KV_KEY, &json, updated_by, now)?;
        Ok(rules)
    }

    pub fn set_env_setting(&self, setting: &EnvSetting) -> AppResult<()> {
        let key = setting.key.trim();
        if key.len() < 3
            || key.len() > 64
            || !key.as_bytes()[0].is_ascii_uppercase()
            || !key
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(AppError::validation(
                "key",
                "environment variable name must be SCREAMING_SNAKE_CASE",
            ));
        }
        if setting.value.trim().is_empty() || setting.value.contains(['\r', '\n']) {
            return Err(AppError::validation(
                "value",
                "environment value must be a non-empty single line",
            ));
        }
        let json = serde_json::to_string(setting).map_err(map_serde_err)?;
        self.set_kv_setting(
            &format!("{ENV_SETTING_KV_PREFIX}{key}"),
            &json,
            setting.updated_by.as_deref(),
            setting.updated_at.unwrap_or_else(Utc::now),
        )
    }

    pub fn get_env_setting(&self, key: &str) -> AppResult<EnvSetting> {
        let raw = self
            .get_kv_setting(&format!("{ENV_SETTING_KV_PREFIX}{}", key.trim()))?
            .ok_or_else(|| AppError::NotFound("env setting not found".to_string()))?;
        serde_json::from_str(&raw).map_err(map_serde_err)
    }

    pub fn get_notification_prefs(&self, user_id: &str) -> AppResult<NotificationPrefs> {
        match self.get_kv_setting(&format!("{NOTIF_PREFS_KV_PREFIX}{user_id}"))? {
            None => Ok(NotificationPrefs {
                user_id: user_id.to_string(),
                wallet_notify_enabled: true,
                email_notify_enabled: true,
                updated_at: Utc::now(),
            }),
            Some(raw) => serde_json::from_str(&raw).map_err(map_serde_err),
        }
    }

    pub fn set_notification_prefs(&self, prefs: &NotificationPrefs) -> AppResult<()> {
        let json = serde_json::to_string(prefs).map_err(map_serde_err)?;
        self.set_kv_setting(
            &format!("{NOTIF_PREFS_KV_PREFIX}{}", prefs.user_id),
            &json,
            Some(&prefs.user_id),
            prefs.updated_at,
        )
    }

    pub fn add_test_account(&self, account: &TestAccount) -> AppResult<()> {
        let norm = normalize_nimiq_address(&account.address);
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO test_accounts (address, label, added_at) VALUES (?1, ?2, ?3)",
            params![norm, account.label, fmt_dt(account.added_at)],
        )
        .map_err(|e| {
            if matches!(e, rusqlite::Error::SqliteFailure(f, _) if f.extended_code == 1555 || f.extended_code == 2067) {
                AppError::Conflict("test account already listed".to_string())
            } else {
                map_sql_err(e)
            }
        })?;
        Ok(())
    }

    pub fn is_test_account(&self, address: &str) -> AppResult<bool> {
        let norm = normalize_nimiq_address(address);
        let conn = self.conn()?;
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM test_accounts WHERE address = ?1",
                params![norm],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?;
        Ok(found.is_some())
    }

    pub fn list_test_accounts(&self) -> AppResult<Vec<TestAccount>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare("SELECT address, label, added_at FROM test_accounts ORDER BY added_at DESC")
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map([], |r| {
                let added: String = r.get(2)?;
                Ok(TestAccount {
                    address: r.get(0)?,
                    label: r.get(1)?,
                    added_at: parse_dt(&added),
                })
            })
            .map_err(map_sql_err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(map_sql_err)?);
        }
        Ok(out)
    }
}

/* =========================== Internal Helpers =========================== */

fn reserve_cashback_code_tx(
    tx: &Transaction<'_>,
    code: &str,
    user_id: &str,
    product_usd: Micros,
    now: DateTime<Utc>,
) -> AppResult<()> {
    let row: Option<(u32, i64, u32, u32, i64, u32, u32, i64, i64, Option<String>, i64)> = tx
        .query_row(
            "SELECT cashback_bps, max_order_usd_micros, max_uses_total, max_uses_per_user,
                    max_total_cashback_usd_micros, committed, reserved, paid_usd_micros,
                    reserved_usd_micros, expires_at, enabled
             FROM cashback_codes WHERE code = ?1",
            params![code],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                ))
            },
        )
        .optional()
        .map_err(map_sql_err)?;

    let Some((
        bps,
        max_order_usd,
        max_uses_total,
        max_uses_per_user,
        max_total_cb_usd,
        committed,
        reserved,
        paid_usd,
        reserved_usd,
        expires_at,
        enabled,
    )) = row
    else {
        return Err(AppError::CodeLimitExceeded {
            code: code.to_string(),
            reason: "code not found".to_string(),
        });
    };

    if enabled == 0 {
        return Err(AppError::CodeLimitExceeded {
            code: code.to_string(),
            reason: "code is disabled".to_string(),
        });
    }
    if let Some(exp) = expires_at.as_deref().and_then(parse_dt_opt) {
        if now > exp {
            return Err(AppError::CodeLimitExceeded {
                code: code.to_string(),
                reason: "code has expired".to_string(),
            });
        }
    }
    if max_order_usd > 0 && product_usd.raw() > max_order_usd {
        return Err(AppError::CodeLimitExceeded {
            code: code.to_string(),
            reason: "order exceeds code maximum USD cap".to_string(),
        });
    }
    if max_uses_total > 0 && committed.saturating_add(reserved) >= max_uses_total {
        return Err(AppError::CodeLimitExceeded {
            code: code.to_string(),
            reason: "total redemption limit reached".to_string(),
        });
    }
    if max_uses_per_user > 0 {
        let user_uses: u32 = tx
            .query_row(
                "SELECT COUNT(*) FROM quotes
                 WHERE user_id = ?1 AND cashback_code = ?2
                   AND status NOT IN ('refunded', 'failed', 'expired')",
                params![user_id, code],
                |r| r.get(0),
            )
            .map_err(map_sql_err)?;
        if user_uses >= max_uses_per_user {
            return Err(AppError::CodeLimitExceeded {
                code: code.to_string(),
                reason: "per-user redemption limit reached".to_string(),
            });
        }
    }

    let est_cb = product_usd
        .apply_bps_ceil(bps)
        .map_err(|_| AppError::BadRequest("cashback estimate overflow".to_string()))?;
    if max_total_cb_usd > 0
        && paid_usd
            .saturating_add(reserved_usd)
            .saturating_add(est_cb.raw())
            > max_total_cb_usd
    {
        return Err(AppError::CodeLimitExceeded {
            code: code.to_string(),
            reason: "total cashback budget exhausted".to_string(),
        });
    }

    tx.execute(
        "UPDATE cashback_codes
         SET reserved = reserved + 1,
             reserved_usd_micros = reserved_usd_micros + ?1,
             updated_at = ?2
         WHERE code = ?3",
        params![est_cb.raw(), fmt_dt(now), code],
    )
    .map_err(map_sql_err)?;

    Ok(())
}

fn compute_usage_since(
    conn: &rusqlite::Connection,
    user_id: &str,
    since: DateTime<Utc>,
) -> AppResult<DailyUsage> {
    let mut stmt = conn
        .prepare(
            "SELECT product_usd_micros, created_at, status, test_mode
             FROM quotes
             WHERE user_id = ?1 AND created_at >= ?2
             ORDER BY created_at ASC",
        )
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![user_id, fmt_dt(since)], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)? != 0,
            ))
        })
        .map_err(map_sql_err)?;

    let mut usage = DailyUsage::default();
    for row in rows {
        let (usd, created_str, status, test_mode) = row.map_err(map_sql_err)?;
        if test_mode {
            continue;
        }
        usage.quote_attempts += 1;
        if matches!(
            status.as_str(),
            "refunded"
                | "failed"
                | "expired"
                | "manual_review"
                | "order_creating"
                | "awaiting_payment"
                | "payment_started"
        ) {
            continue;
        }
        usage.order_count += 1;
        usage.spend_usd += Micros(usd);
        let created = parse_dt(&created_str);
        if usage.oldest_at.is_none_or(|old| created < old) {
            usage.oldest_at = Some(created);
        }
    }
    Ok(usage)
}

fn compute_rating_aggregate(
    conn: &rusqlite::Connection,
    include_test: bool,
) -> AppResult<RatingAggregate> {
    let sql = if include_test {
        "SELECT stars, COUNT(*) FROM ratings GROUP BY stars"
    } else {
        "SELECT stars, COUNT(*) FROM ratings WHERE test_mode = 0 GROUP BY stars"
    };
    let mut stmt = conn.prepare(sql).map_err(map_sql_err)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, u8>(0)?, r.get::<_, u64>(1)?)))
        .map_err(map_sql_err)?;
    let mut agg = RatingAggregate::default();
    for row in rows {
        let (stars, cnt) = row.map_err(map_sql_err)?;
        if (1..=5).contains(&stars) {
            agg.dist[stars as usize] = cnt;
            agg.count += cnt;
            agg.sum += (stars as u64) * cnt;
        }
    }
    Ok(agg)
}

fn load_stake_links_tx(tx: &Transaction<'_>, user_id: &str) -> AppResult<Vec<PoolStakeLink>> {
    load_stake_links_conn(tx, user_id)
}

fn load_stake_links_conn(
    conn: &rusqlite::Connection,
    user_id: &str,
) -> AppResult<Vec<PoolStakeLink>> {
    let mut stmt = conn
        .prepare(
            "SELECT id, user_id, stake_address, linked_at FROM poolstake_links
             WHERE user_id = ?1 ORDER BY linked_at ASC",
        )
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![user_id], row_to_stake_link)
        .map_err(map_sql_err)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(map_sql_err)?);
    }
    Ok(out)
}

fn row_to_user(r: &rusqlite::Row<'_>) -> rusqlite::Result<User> {
    let last_seen: Option<String> = r.get(4)?;
    let created: String = r.get(5)?;
    Ok(User {
        id: r.get(0)?,
        nimiq_address: r.get(1)?,
        last_ip: r.get(2)?,
        last_country: r.get(3)?,
        last_seen_at: last_seen.as_deref().and_then(parse_dt_opt),
        created_at: parse_dt(&created),
        stake_addresses: Vec::new(),
    })
}

fn row_to_stake_link(r: &rusqlite::Row<'_>) -> rusqlite::Result<PoolStakeLink> {
    let linked: String = r.get(3)?;
    Ok(PoolStakeLink {
        id: Some(r.get(0)?),
        user_id: Some(r.get(1)?),
        stake_address: r.get(2)?,
        linked_at: parse_dt(&linked),
    })
}

fn row_to_activity(r: &rusqlite::Row<'_>) -> rusqlite::Result<ActivityItem> {
    let created: String = r.get(11)?;
    let meta: Option<String> = r.get(12)?;
    Ok(ActivityItem {
        id: r.get(0)?,
        user_id: r.get(1)?,
        kind: r.get(2)?,
        ref_id: r.get(3)?,
        product_id: r.get(4)?,
        amount_usd: Micros(r.get(5)?),
        estimated_nim: r.get(6)?,
        status: r.get(7)?,
        anonymous: r.get::<_, i64>(8)? != 0,
        test_mode: r.get::<_, i64>(9)? != 0,
        address: r.get(10)?,
        created_at: parse_dt(&created),
        metadata: meta.as_deref().and_then(|s| serde_json::from_str(s).ok()),
    })
}

fn row_to_support_ticket(r: &rusqlite::Row<'_>) -> rusqlite::Result<SupportTicket> {
    let created: String = r.get(11)?;
    let updated: String = r.get(12)?;
    Ok(SupportTicket {
        id: r.get(0)?,
        user_id: r.get(1)?,
        user_address: r.get(2)?,
        order_id: r.get(3)?,
        order_kind: r.get(4)?,
        product_id: r.get(5)?,
        subject: r.get(6)?,
        status: r.get(7)?,
        last_message_snippet: r.get(8)?,
        last_message_by: r.get(9)?,
        message_count: r.get(10)?,
        created_at: parse_dt(&created),
        updated_at: parse_dt(&updated),
    })
}

fn make_snippet(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        text.to_string()
    } else {
        let prefix: String = text.chars().take(max_chars.saturating_sub(3)).collect();
        format!("{prefix}...")
    }
}

fn fmt_dt(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

fn parse_dt_opt(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

fn parse_dt(s: &str) -> DateTime<Utc> {
    parse_dt_opt(s).unwrap_or_else(Utc::now)
}

fn bool_to_int(b: bool) -> i64 {
    if b {
        1
    } else {
        0
    }
}

fn map_sql_err(e: rusqlite::Error) -> AppError {
    AppError::Storage(e.to_string())
}

fn map_serde_err(e: serde_json::Error) -> AppError {
    AppError::Internal(format!("json serialization error: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_domain::Lunas;
    use crate::schema::SCHEMA_TABLES;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use tempfile::NamedTempFile;

    fn sample_quote(id: &str, user_id: &str, usd_micros: i64, status: &str, now: DateTime<Utc>) -> Quote {
        Quote {
            id: id.to_string(),
            user_id: user_id.to_string(),
            product_id: "Amazon.com".to_string(),
            product_country: Some("US".to_string()),
            denomination: Some("50 USD".to_string()),
            product_currency: Some("USD".to_string()),
            product_value: Some(50.0),
            quantity: 1,
            product_usd: Micros(usd_micros),
            status: status.to_string(),
            idempotency_key: Some(format!("idem-{id}")),
            request_fingerprint: None,
            purchase_fingerprint: None,
            supplier_request: None,
            supplier_order_id: None,
            supplier_status: None,
            supplier_cancel_state: None,
            supplier_commission_rate: None,
            customer_email: Some("buyer@example.com".to_string()),
            phone_number: None,
            beneficiary_account: Some("buyer@example.com".to_string()),
            lang: Some("en".to_string()),
            gift_channel: None,
            gift_message: None,
            coin: Some("BTC".to_string()),
            network: Some("LIGHTNING".to_string()),
            coin_amount: Some("0.0005".to_string()),
            wallet_address: None,
            sent_coin_amount: None,
            payment_method: Some("nimiq_pay".to_string()),
            lightning_payment_hash: None,
            lightning_swap_id: None,
            lightning_chain_proof: None,
            cashback_code: None,
            cashback_code_bps: 0,
            cashback_code_max_usd: Micros::ZERO,
            cashback_destination: Some("cashback".to_string()),
            is_batch: false,
            batch_items: 0,
            lines: Vec::new(),
            test_mode: false,
            anonymous: false,
            payment_observed: false,
            payment_blocked: false,
            order_attempts: 0,
            nim_usd_rate: Some(0.002),
            estimated_nim: Some(25_000.0),
            fulfillment: None,
            refund: None,
            refund_reason: None,
            rating: 0,
            rated_at: None,
            rating_tx: None,
            rating_comment: None,
            rating_comment_hidden: false,
            rating_edits: 0,
            expires_at: now + Duration::minutes(30),
            paid_at: None,
            delivered_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn schema_creates_all_21_tables_and_wal_mode() {
        let tmp = NamedTempFile::new().unwrap();
        let store = Storage::open(tmp.path(), 4).unwrap();
        let conn = store.conn().unwrap();

        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

        let fk: i64 = conn
            .query_row("PRAGMA foreign_keys;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1);

        for table in SCHEMA_TABLES {
            let exists: Option<String> = conn
                .query_row(
                    "SELECT name FROM sqlite_master WHERE type='table' AND name=?1",
                    params![table],
                    |r| r.get(0),
                )
                .optional()
                .unwrap();
            assert_eq!(exists.as_deref(), Some(*table), "missing table {table}");
        }
    }

    #[test]
    fn crud_users_orders_support_ratings_cashback_and_settings() {
        let store = Storage::open_in_memory().unwrap();
        let now = Utc::now();

        // User + stake links
        let user = store
            .upsert_user("NQ07 0000 0000 0000 0000 0000 0000 0000 0000")
            .unwrap();
        let same = store
            .upsert_user("nq0700000000000000000000000000000000")
            .unwrap();
        assert_eq!(user.id, same.id);

        store
            .add_poolstake_link(&user.id, "NQ42 1111 1111 1111 1111 1111 1111 1111 1111", now)
            .unwrap();
        let reloaded = store.get_user(&user.id).unwrap();
        assert_eq!(reloaded.stake_addresses.len(), 1);

        // Quote -> Fulfill -> Rating -> Cashback
        let q = sample_quote("q1", &user.id, 50_000_000, "fulfilled", now);
        store
            .create_quote_with_limits(&q, LimitPolicy::default(), now)
            .unwrap();
        assert_eq!(store.get_quote_for_user("q1", &user.id).unwrap().id, "q1");

        let agg = store
            .apply_rating(&RatingSubmission {
                intent_key: None,
                kind: "quote".to_string(),
                target_id: "q1".to_string(),
                user_id: user.id.clone(),
                stars: 5,
                comment: Some("fast delivery".to_string()),
                tx_hash: "tx_abc_123".to_string(),
                max_ratings: 2,
                buyer_address: Some(user.nimiq_address.clone()),
                now,
            })
            .unwrap();
        assert_eq!(agg.count, 1);
        assert_eq!(agg.sum, 5);
        assert_eq!(agg.dist[5], 1);

        // Replay of same tx_hash rejected
        let replay = store.apply_rating(&RatingSubmission {
            intent_key: None,
            kind: "quote".to_string(),
            target_id: "q1".to_string(),
            user_id: user.id.clone(),
            stars: 4,
            comment: None,
            tx_hash: "TX_ABC_123".to_string(),
            max_ratings: 2,
            buyer_address: None,
            now,
        });
        assert!(matches!(replay, Err(AppError::Rating { code: "rating_tx_used", .. })));

        // Cashback one-shot enqueue + status update
        let cb = CashbackRecord {
            id: "cb1".to_string(),
            quote_id: "q1".to_string(),
            user_id: user.id.clone(),
            recipient: user.nimiq_address.clone(),
            product_id: "Amazon.com".to_string(),
            bps: 100,
            product_nim: 25_000.0,
            amount_luna: Lunas(25_000_000),
            memo: "cashback".to_string(),
            status: "queued".to_string(),
            skip_reason: None,
            tx_hash: None,
            boosted: false,
            stake_luna: Lunas::ZERO,
            tier_min_stake_luna: Lunas::ZERO,
            boost_luna: Lunas::ZERO,
            cashback_source: Some("base".to_string()),
            cashback_code: None,
            test_mode: false,
            cashback_destination: Some("cashback".to_string()),
            signed_tx_hex: None,
            expired_attempts: Vec::new(),
            validity_start: 0,
            last_error: None,
            stake_reconciled: false,
            created_at: now,
            updated_at: now,
            sending_at: None,
            paid_at: None,
        };
        store.enqueue_cashback(&cb).unwrap();
        assert!(matches!(store.enqueue_cashback(&cb), Err(AppError::Conflict(_))));
        let paid = store
            .update_cashback_status("cb1", "paid", Some("nimtx_999"), None, now)
            .unwrap();
        assert_eq!(paid.status, "paid");
        assert_eq!(paid.tx_hash.as_deref(), Some("nimtx_999"));

        // Support ticket + public vs admin_note messages
        let (ticket, _first) = store
            .create_support_ticket(
                SupportTicket {
                    id: String::new(),
                    user_id: user.id.clone(),
                    user_address: user.nimiq_address.clone(),
                    order_id: Some("q1".to_string()),
                    order_kind: Some("quote".to_string()),
                    product_id: Some("Amazon.com".to_string()),
                    subject: "Need help".to_string(),
                    status: String::new(),
                    last_message_snippet: String::new(),
                    last_message_by: String::new(),
                    message_count: 0,
                    created_at: now,
                    updated_at: now,
                },
                "Where is my code?",
            )
            .unwrap();
        store
            .add_support_message(&ticket.id, "admin_note", "op1", "internal check", None)
            .unwrap();
        assert_eq!(store.get_ticket_messages(&ticket.id, false).unwrap().len(), 1);
        assert_eq!(store.get_ticket_messages(&ticket.id, true).unwrap().len(), 2);

        // Catalog rules + EnvSetting
        let mut rules = CatalogRules {
            max_face_value_usd: 250.0,
            hidden_countries: vec!["ru".to_string()],
            ..Default::default()
        };
        rules = store.set_catalog_rules(rules, Some("admin1"), now).unwrap();
        assert_eq!(rules.hidden_countries, vec!["RU".to_string()]);
        assert!(!store.get_catalog_rules().unwrap().country_visible("RU"));

        store
            .set_env_setting(&EnvSetting {
                key: "CRYPTOREFILLS_PARTNER_KEY".to_string(),
                value: "cr_pk_test_123".to_string(),
                updated_at: Some(now),
                updated_by: Some("admin1".to_string()),
            })
            .unwrap();
        assert_eq!(
            store
                .get_env_setting("CRYPTOREFILLS_PARTNER_KEY")
                .unwrap()
                .value,
            "cr_pk_test_123"
        );
    }

    #[test]
    fn atomic_daily_limits_and_concurrent_writers() {
        let tmp = NamedTempFile::new().unwrap();
        let store = Arc::new(Storage::open(tmp.path(), 8).unwrap());
        let now = Utc::now();
        let user = store
            .upsert_user("NQ07 0000 0000 0000 0000 0000 0000 0000 0000")
            .unwrap();

        // Allow at most 3 orders ($300 max) in 24h; spawn 8 concurrent threads each trying $100.
        let policy = LimitPolicy {
            max_daily_orders: 3,
            max_daily_spend_usd: Micros(300_000_000),
            max_monthly_spend_usd: Micros(1_000_000_000),
            max_daily_quote_attempts: 50,
        };

        let threads = 8;
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::new();
        for i in 0..threads {
            let s = Arc::clone(&store);
            let b = Arc::clone(&barrier);
            let uid = user.id.clone();
            handles.push(thread::spawn(move || {
                b.wait();
                let q = sample_quote(&format!("conc-{i}"), &uid, 100_000_000, "paid", now);
                s.create_quote_with_limits(&q, policy, now).is_ok()
            }));
        }

        let successes: usize = handles
            .into_iter()
            .map(|h| usize::from(h.join().unwrap()))
            .sum();
        assert_eq!(successes, 3, "BEGIN IMMEDIATE must allow exactly 3 quotes");

        let usage = store.get_user_daily_usage(&user.id, now).unwrap();
        assert_eq!(usage.order_count, 3);
        assert_eq!(usage.spend_usd, Micros(300_000_000));
    }
}

#[cfg(test)]
mod r2_security_tests {
    use super::*;
    use chrono::Utc;
    use core_domain::AdminUser;

    #[test]
    fn test_bootstrap_admin_once_enforces_single_admin() {
        let store = Storage::open_in_memory().unwrap();
        let a1 = AdminUser {
            id: "adm-1".into(),
            username: "RootAdmin".into(),
            password_hash: "hash1".into(),
            totp_secret: "JBSWY3DPEHPK3PXP".into(),
            disabled: false,
            created_at: Utc::now(),
        };
        store.bootstrap_admin_once(&a1).expect("first bootstrap must succeed");

        let a2 = AdminUser {
            id: "adm-2".into(),
            username: "SecondAdmin".into(),
            password_hash: "hash2".into(),
            totp_secret: "JBSWY3DPEHPK3PXP".into(),
            disabled: false,
            created_at: Utc::now(),
        };
        let err = store.bootstrap_admin_once(&a2).expect_err("second bootstrap must fail");
        assert!(matches!(err, core_domain::AppError::Forbidden(_)));
    }
}
