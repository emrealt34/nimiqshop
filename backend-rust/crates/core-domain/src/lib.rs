//! Core domain crate for the `nimiqshop` Rust backend.
//!
//! Provides:
//! - [`config`]: Environment-driven [`AppConfig`] with secure defaults and strict bounds.
//! - [`error`]: [`AppError`] and [`AppResult`] with safe Axum JSON [`axum::response::IntoResponse`].
//! - [`models`]: All core domain entities (`User`, `Quote`, `Order`, `Rating`, `CashbackRecord`, etc.).
//! - [`money`]: Exact integer/fixed-point arithmetic for USD [`Micros`], [`Cents`], and NIM [`Lunas`].
//! - [`validation`]: Input validation and HTML/XSS sanitization helpers.

pub mod config;
pub mod error;
pub mod models;
pub mod money;
pub mod validation;

pub use config::{AppConfig, ConfigError};
pub use error::{AppError, AppResult, ErrorBody};
pub use models::*;
pub use money::{quote_nim, quote_nim_from_rate_str, Cents, Lunas, Micros, MoneyError, NimQuote};
pub use validation::{
    escape_html, normalize_nimiq_address, pretty_nimiq_address, sanitize_text, strip_html_tags,
    validate_email, validate_nimiq_address, validate_phone,
};
