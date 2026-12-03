//! Embedded SQLite WAL configuration and indexed relational schema.

use core_domain::{AppError, AppResult};
use r2d2::CustomizeConnection;
use rusqlite::Connection;

/// All 21 tables provisioned by [`run_migrations`].
pub const SCHEMA_TABLES: &[&str] = &[
    "users",
    "sessions",
    "challenges",
    "quotes",
    "orders",
    "ratings",
    "rating_intents",
    "activity",
    "cashback_ledger",
    "cashback_codes",
    "poolstake_links",
    "poolstake_invites",
    "quizzes",
    "quiz_entries",
    "support_tickets",
    "support_messages",
    "admin_users",
    "audit_log",
    "kv_settings",
    "test_accounts",
    "daily_limits",
];

/// Connection customizer applying ultra-low-RAM WAL pragmas to every pooled SQLite connection.
#[derive(Debug, Clone, Copy, Default)]
pub struct SqlitePragmaCustomizer;

impl CustomizeConnection<Connection, rusqlite::Error> for SqlitePragmaCustomizer {
    fn on_acquire(&self, conn: &mut Connection) -> Result<(), rusqlite::Error> {
        conn.execute_batch(
            "
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA cache_size=-4000;
            PRAGMA temp_store=MEMORY;
            PRAGMA busy_timeout=5000;
            PRAGMA foreign_keys=ON;
            ",
        )?;
        Ok(())
    }
}

/// Applies the full indexed schema idempotently (`CREATE TABLE IF NOT EXISTS` / `CREATE INDEX IF NOT EXISTS`).
pub fn run_migrations(conn: &Connection) -> AppResult<()> {
    conn.execute_batch(SCHEMA_SQL)
        .map_err(|e| AppError::Storage(format!("schema migration failed: {e}")))?;
    Ok(())
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS users (
    id              TEXT PRIMARY KEY,
    nimiq_address   TEXT NOT NULL UNIQUE,
    last_ip         TEXT,
    last_country    TEXT,
    last_seen_at    TEXT,
    created_at      TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_users_created_at ON users(created_at DESC);

CREATE TABLE IF NOT EXISTS sessions (
    id              TEXT PRIMARY KEY,
    user_id         TEXT,
    admin_id        TEXT,
    kind            TEXT NOT NULL,
    token_hash      TEXT NOT NULL UNIQUE,
    ip              TEXT NOT NULL DEFAULT '',
    user_agent      TEXT NOT NULL DEFAULT '',
    created_at      TEXT NOT NULL,
    expires_at      TEXT NOT NULL,
    revoked_at      TEXT
);
CREATE INDEX IF NOT EXISTS idx_sessions_user_id ON sessions(user_id);
CREATE INDEX IF NOT EXISTS idx_sessions_admin_id ON sessions(admin_id);
CREATE INDEX IF NOT EXISTS idx_sessions_expires_at ON sessions(expires_at);

CREATE TABLE IF NOT EXISTS challenges (
    nonce           TEXT PRIMARY KEY,
    purpose         TEXT NOT NULL,
    nimiq_address   TEXT,
    user_id         TEXT,
    payload_json    TEXT,
    created_at      TEXT NOT NULL,
    expires_at      TEXT NOT NULL,
    consumed_at     TEXT
);
CREATE INDEX IF NOT EXISTS idx_challenges_expires_at ON challenges(expires_at);

CREATE TABLE IF NOT EXISTS quotes (
    id                      TEXT PRIMARY KEY,
    user_id                 TEXT NOT NULL,
    idempotency_key         TEXT UNIQUE,
    supplier_order_id       TEXT,
    status                  TEXT NOT NULL,
    product_id              TEXT NOT NULL,
    product_country         TEXT,
    product_usd_micros      INTEGER NOT NULL,
    payment_method          TEXT,
    cashback_code           TEXT,
    cashback_code_bps       INTEGER NOT NULL DEFAULT 0,
    test_mode               INTEGER NOT NULL DEFAULT 0,
    anonymous               INTEGER NOT NULL DEFAULT 0,
    rating                  INTEGER NOT NULL DEFAULT 0,
    rating_tx               TEXT,
    expires_at              TEXT NOT NULL,
    paid_at                 TEXT,
    delivered_at            TEXT,
    created_at              TEXT NOT NULL,
    updated_at              TEXT NOT NULL,
    data_json               TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_quotes_user_created ON quotes(user_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_quotes_status_updated ON quotes(status, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_quotes_supplier_order ON quotes(supplier_order_id);
CREATE INDEX IF NOT EXISTS idx_quotes_cashback_code ON quotes(cashback_code);

CREATE TABLE IF NOT EXISTS orders (
    id                      TEXT PRIMARY KEY,
    user_id                 TEXT NOT NULL,
    idempotency_key         TEXT NOT NULL UNIQUE,
    supplier_order_id       TEXT,
    kind                    TEXT NOT NULL,
    category_id             TEXT NOT NULL,
    product_id              TEXT NOT NULL,
    quantity                INTEGER NOT NULL DEFAULT 1,
    price_usd_micros        INTEGER NOT NULL,
    status                  TEXT NOT NULL,
    anonymous               INTEGER NOT NULL DEFAULT 0,
    rating                  INTEGER NOT NULL DEFAULT 0,
    rating_tx               TEXT,
    created_at              TEXT NOT NULL,
    updated_at              TEXT NOT NULL,
    paid_at                 TEXT,
    delivered_at            TEXT,
    data_json               TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_orders_user_created ON orders(user_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_orders_status ON orders(status);
CREATE INDEX IF NOT EXISTS idx_orders_supplier_order ON orders(supplier_order_id);

CREATE TABLE IF NOT EXISTS ratings (
    id              TEXT PRIMARY KEY,
    kind            TEXT NOT NULL,
    target_id       TEXT NOT NULL,
    user_id         TEXT NOT NULL,
    stars           INTEGER NOT NULL CHECK (stars BETWEEN 1 AND 5),
    comment         TEXT,
    tx_hash         TEXT NOT NULL UNIQUE,
    hidden          INTEGER NOT NULL DEFAULT 0,
    test_mode       INTEGER NOT NULL DEFAULT 0,
    anonymous       INTEGER NOT NULL DEFAULT 0,
    address         TEXT,
    product         TEXT,
    created_at      TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_ratings_target ON ratings(kind, target_id);
CREATE INDEX IF NOT EXISTS idx_ratings_created ON ratings(created_at DESC);

CREATE TABLE IF NOT EXISTS rating_intents (
    intent_key      TEXT PRIMARY KEY,
    kind            TEXT NOT NULL,
    target_id       TEXT NOT NULL,
    user_id         TEXT NOT NULL,
    buyer           TEXT NOT NULL,
    recipient       TEXT NOT NULL,
    created_at      TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_rating_intents_target ON rating_intents(kind, target_id);

CREATE TABLE IF NOT EXISTS activity (
    id                  TEXT PRIMARY KEY,
    user_id             TEXT NOT NULL,
    kind                TEXT NOT NULL,
    ref_id              TEXT NOT NULL,
    product_id          TEXT NOT NULL,
    amount_usd_micros   INTEGER NOT NULL,
    estimated_nim       REAL,
    status              TEXT NOT NULL,
    anonymous           INTEGER NOT NULL DEFAULT 0,
    test_mode           INTEGER NOT NULL DEFAULT 0,
    address             TEXT,
    created_at          TEXT NOT NULL,
    data_json           TEXT
);
CREATE INDEX IF NOT EXISTS idx_activity_created ON activity(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_activity_user_created ON activity(user_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_activity_public_feed ON activity(test_mode, created_at DESC);

CREATE TABLE IF NOT EXISTS cashback_ledger (
    id                      TEXT PRIMARY KEY,
    quote_id                TEXT NOT NULL UNIQUE,
    user_id                 TEXT NOT NULL,
    recipient               TEXT NOT NULL,
    product_id              TEXT NOT NULL,
    bps                     INTEGER NOT NULL,
    amount_luna             INTEGER NOT NULL,
    boost_luna              INTEGER NOT NULL DEFAULT 0,
    status                  TEXT NOT NULL,
    cashback_code           TEXT,
    cashback_destination    TEXT,
    tx_hash                 TEXT,
    test_mode               INTEGER NOT NULL DEFAULT 0,
    created_at              TEXT NOT NULL,
    updated_at              TEXT NOT NULL,
    paid_at                 TEXT,
    data_json               TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cashback_user_created ON cashback_ledger(user_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_cashback_status_created ON cashback_ledger(status, created_at ASC);

CREATE TABLE IF NOT EXISTS cashback_codes (
    code                            TEXT PRIMARY KEY,
    cashback_bps                    INTEGER NOT NULL,
    max_order_usd_micros            INTEGER NOT NULL DEFAULT 0,
    max_uses_total                  INTEGER NOT NULL DEFAULT 0,
    max_uses_per_user               INTEGER NOT NULL DEFAULT 0,
    max_total_cashback_usd_micros   INTEGER NOT NULL DEFAULT 0,
    committed                       INTEGER NOT NULL DEFAULT 0,
    reserved                        INTEGER NOT NULL DEFAULT 0,
    paid_usd_micros                 INTEGER NOT NULL DEFAULT 0,
    reserved_usd_micros             INTEGER NOT NULL DEFAULT 0,
    expires_at                      TEXT,
    enabled                         INTEGER NOT NULL DEFAULT 1,
    rules_json                      TEXT NOT NULL,
    updated_at                      TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS poolstake_links (
    id              TEXT PRIMARY KEY,
    user_id         TEXT NOT NULL,
    stake_address   TEXT NOT NULL,
    linked_at       TEXT NOT NULL,
    UNIQUE(user_id, stake_address)
);
CREATE INDEX IF NOT EXISTS idx_poolstake_links_user ON poolstake_links(user_id, linked_at ASC);
CREATE INDEX IF NOT EXISTS idx_poolstake_links_addr ON poolstake_links(stake_address);

CREATE TABLE IF NOT EXISTS poolstake_invites (
    code                TEXT PRIMARY KEY,
    inviter_user_id     TEXT NOT NULL,
    stake_address       TEXT NOT NULL,
    max_uses            INTEGER NOT NULL DEFAULT 0,
    uses                INTEGER NOT NULL DEFAULT 0,
    expires_at          TEXT,
    created_at          TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_poolstake_invites_inviter ON poolstake_invites(inviter_user_id);

CREATE TABLE IF NOT EXISTS quizzes (
    id              TEXT PRIMARY KEY,
    title           TEXT NOT NULL,
    status          TEXT NOT NULL,
    starts_at       TEXT NOT NULL,
    ends_at         TEXT NOT NULL,
    participants    INTEGER NOT NULL DEFAULT 0,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    data_json       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_quizzes_status_ends ON quizzes(status, ends_at DESC);
CREATE INDEX IF NOT EXISTS idx_quizzes_created ON quizzes(created_at DESC);

CREATE TABLE IF NOT EXISTS quiz_entries (
    competition_id  TEXT NOT NULL,
    user_id         TEXT NOT NULL,
    started_at      TEXT NOT NULL,
    submitted_at    TEXT,
    score           INTEGER NOT NULL DEFAULT 0,
    points_micros   INTEGER NOT NULL DEFAULT 0,
    prize_email     TEXT,
    answers_json    TEXT NOT NULL,
    PRIMARY KEY (competition_id, user_id),
    FOREIGN KEY (competition_id) REFERENCES quizzes(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_quiz_entries_user ON quiz_entries(user_id);

CREATE TABLE IF NOT EXISTS support_tickets (
    id                      TEXT PRIMARY KEY,
    user_id                 TEXT NOT NULL,
    user_address            TEXT NOT NULL,
    order_id                TEXT,
    order_kind              TEXT,
    product_id              TEXT,
    subject                 TEXT NOT NULL,
    status                  TEXT NOT NULL,
    last_message_snippet    TEXT NOT NULL,
    last_message_by         TEXT NOT NULL,
    message_count           INTEGER NOT NULL DEFAULT 1,
    created_at              TEXT NOT NULL,
    updated_at              TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_support_tickets_user ON support_tickets(user_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_support_tickets_status ON support_tickets(status, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_support_tickets_order ON support_tickets(order_id);

CREATE TABLE IF NOT EXISTS support_messages (
    id              TEXT PRIMARY KEY,
    ticket_id       TEXT NOT NULL,
    order_id        TEXT,
    sender          TEXT NOT NULL,
    sender_id       TEXT NOT NULL,
    message         TEXT NOT NULL,
    created_at      TEXT NOT NULL,
    FOREIGN KEY (ticket_id) REFERENCES support_tickets(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_support_messages_ticket ON support_messages(ticket_id, created_at ASC);

CREATE TABLE IF NOT EXISTS admin_users (
    id              TEXT PRIMARY KEY,
    username_lower  TEXT NOT NULL UNIQUE,
    username        TEXT NOT NULL,
    password_hash   TEXT NOT NULL,
    totp_secret     TEXT NOT NULL,
    disabled        INTEGER NOT NULL DEFAULT 0,
    created_at      TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS audit_log (
    id              TEXT PRIMARY KEY,
    admin_id        TEXT,
    action          TEXT NOT NULL,
    ip              TEXT NOT NULL DEFAULT '',
    user_agent      TEXT NOT NULL DEFAULT '',
    detail          TEXT,
    created_at      TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_audit_log_created ON audit_log(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_audit_log_admin ON audit_log(admin_id, created_at DESC);

CREATE TABLE IF NOT EXISTS kv_settings (
    key             TEXT PRIMARY KEY,
    value_json      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    updated_by      TEXT
);

CREATE TABLE IF NOT EXISTS test_accounts (
    address         TEXT PRIMARY KEY,
    label           TEXT,
    added_at        TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS daily_limits (
    user_id             TEXT NOT NULL,
    window_date         TEXT NOT NULL,
    order_count         INTEGER NOT NULL DEFAULT 0,
    spend_usd_micros    INTEGER NOT NULL DEFAULT 0,
    quote_attempts      INTEGER NOT NULL DEFAULT 0,
    updated_at          TEXT NOT NULL,
    PRIMARY KEY (user_id, window_date)
);
CREATE INDEX IF NOT EXISTS idx_daily_limits_date ON daily_limits(window_date);
"#;
