//! Ultra-low-RAM embedded SQLite (WAL mode) persistence layer for `nimiqshop`.
//!
//! Replaces BadgerDB's full-prefix scans with an indexed relational schema,
//! connection pooling via `r2d2` + `r2d2_sqlite`, parameterized SQL queries,
//! and `BEGIN IMMEDIATE` atomic transactions for financial invariants.

pub mod repo;
pub mod schema;

pub use repo::{LimitPolicy, RatingSubmission, Storage};
pub use schema::{run_migrations, SqlitePragmaCustomizer, SCHEMA_TABLES};
