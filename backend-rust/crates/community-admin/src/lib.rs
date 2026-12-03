//! `community-admin` — modular domain crate for `nimiqshop` community features
//! and operator administration.
//!
//! Modules:
//! - [`ratings`]: On-chain star rating validation, strict comment sanitization,
//!   intent/confirm flow, summary aggregation, and moderation hide/unhide.
//! - [`cashback`]: Integer bps/luna tiered cashback calculation, leaderboard
//!   ranking, and promo/cashback code validation with expiration & usage limits.
//! - [`poolstake`]: Staker position & validator DTOs, stake-address
//!   linking/unlinking, and single-use expiring invite-claim token validation.
//! - [`quiz`]: Quiz lifecycle (`draft` -> `published` -> `finalized` | `cancelled`),
//!   server-side grading without leaking answers, time-window validation, and
//!   prize claim guards.
//! - [`support`]: Support ticket/message validation & sanitization, strict
//!   customer ownership (anti-IDOR) checks, and status transition guards.
//! - [`presence`]: Lock-free `DashMap` active-visitor presence tracker with TTL
//!   sweep and bounded max capacity.
//! - [`admin`]: Admin dashboard KPIs, audit log entry builder, secret-redacting
//!   env var filter, and safe reset preview/confirmation guard.

pub mod admin;
pub mod cashback;
pub mod poolstake;
pub mod presence;
pub mod quiz;
pub mod ratings;
pub mod support;
