use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::error;

/// Standardized JSON error envelope returned to API clients.
///
/// Internal implementation details (SQL errors, stack traces, file paths, secrets)
/// are intentionally excluded from this structure.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ErrorBody {
    pub error: String,
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
}

/// Application-wide error enum mapping cleanly to HTTP status codes and safe JSON payloads.
#[derive(Debug, Error)]
pub enum AppError {
    #[error("bad request: {0}")]
    BadRequest(String),

    #[error("validation error on {field}: {message}")]
    Validation { field: String, message: String },

    #[error("unauthorized: {0}")]
    Unauthorized(String),

    #[error("forbidden: {0}")]
    Forbidden(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("conflict: {0}")]
    Conflict(String),

    #[error("stake wallet limit reached (max {max})")]
    TooManyStakeAddresses { max: usize },

    #[error("rating error ({code}): {message}")]
    Rating {
        code: &'static str,
        message: String,
    },

    #[error("rate limited: {message}")]
    RateLimited {
        message: String,
        retry_after_secs: Option<u64>,
    },

    #[error("daily purchase limit exceeded: {message}")]
    DailyLimitExceeded {
        message: String,
        resets_at: Option<String>,
    },

    #[error("monthly purchase limit exceeded: {message}")]
    MonthlyLimitExceeded { message: String },

    #[error("cashback code {code}: {reason}")]
    CodeLimitExceeded { code: String, reason: String },

    #[error("service unavailable: {0}")]
    ServiceUnavailable(String),

    #[error("configuration error: {0}")]
    Config(String),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("internal error: {0}")]
    Internal(String),
}

pub type AppResult<T> = Result<T, AppError>;

impl AppError {
    pub fn validation(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Validation {
            field: field.into(),
            message: message.into(),
        }
    }

    pub fn rating_repeat() -> Self {
        Self::Rating {
            code: "rating_repeat",
            message: "same rating already saved".to_string(),
        }
    }

    pub fn rating_limit() -> Self {
        Self::Rating {
            code: "rating_limit",
            message: "rating limit reached for this purchase".to_string(),
        }
    }

    pub fn rating_tx_used() -> Self {
        Self::Rating {
            code: "rating_tx_used",
            message: "transaction already used for a rating".to_string(),
        }
    }

    pub fn comments_off() -> Self {
        Self::Rating {
            code: "comments_off",
            message: "rating comments are switched off".to_string(),
        }
    }

    /// Returns the HTTP status code and safe client-facing error body.
    pub fn to_http_parts(&self) -> (StatusCode, ErrorBody, Option<u64>) {
        match self {
            AppError::BadRequest(msg) => (
                StatusCode::BAD_REQUEST,
                ErrorBody {
                    error: msg.clone(),
                    code: "bad_request".to_string(),
                    field: None,
                    resets_at: None,
                },
                None,
            ),
            AppError::Validation { field, message } => (
                StatusCode::BAD_REQUEST,
                ErrorBody {
                    error: message.clone(),
                    code: "validation_error".to_string(),
                    field: Some(field.clone()),
                    resets_at: None,
                },
                None,
            ),
            AppError::Unauthorized(msg) => (
                StatusCode::UNAUTHORIZED,
                ErrorBody {
                    error: msg.clone(),
                    code: "unauthorized".to_string(),
                    field: None,
                    resets_at: None,
                },
                None,
            ),
            AppError::Forbidden(msg) => (
                StatusCode::FORBIDDEN,
                ErrorBody {
                    error: msg.clone(),
                    code: "forbidden".to_string(),
                    field: None,
                    resets_at: None,
                },
                None,
            ),
            AppError::NotFound(msg) => (
                StatusCode::NOT_FOUND,
                ErrorBody {
                    error: msg.clone(),
                    code: "not_found".to_string(),
                    field: None,
                    resets_at: None,
                },
                None,
            ),
            AppError::Conflict(msg) => (
                StatusCode::CONFLICT,
                ErrorBody {
                    error: msg.clone(),
                    code: "conflict".to_string(),
                    field: None,
                    resets_at: None,
                },
                None,
            ),
            AppError::TooManyStakeAddresses { max } => (
                StatusCode::CONFLICT,
                ErrorBody {
                    error: format!("at most {max} extra stake wallets may be linked"),
                    code: "stake_wallet_limit".to_string(),
                    field: None,
                    resets_at: None,
                },
                None,
            ),
            AppError::Rating { code, message } => (
                StatusCode::CONFLICT,
                ErrorBody {
                    error: message.clone(),
                    code: (*code).to_string(),
                    field: None,
                    resets_at: None,
                },
                None,
            ),
            AppError::RateLimited {
                message,
                retry_after_secs,
            } => (
                StatusCode::TOO_MANY_REQUESTS,
                ErrorBody {
                    error: message.clone(),
                    code: "rate_limited".to_string(),
                    field: None,
                    resets_at: None,
                },
                *retry_after_secs,
            ),
            AppError::DailyLimitExceeded { message, resets_at } => (
                StatusCode::TOO_MANY_REQUESTS,
                ErrorBody {
                    error: message.clone(),
                    code: "daily_limit_exceeded".to_string(),
                    field: None,
                    resets_at: resets_at.clone(),
                },
                None,
            ),
            AppError::MonthlyLimitExceeded { message } => (
                StatusCode::TOO_MANY_REQUESTS,
                ErrorBody {
                    error: message.clone(),
                    code: "monthly_limit_exceeded".to_string(),
                    field: None,
                    resets_at: None,
                },
                None,
            ),
            AppError::CodeLimitExceeded { code, reason } => (
                StatusCode::CONFLICT,
                ErrorBody {
                    error: format!("cashback code {code}: {reason}"),
                    code: "cashback_code_limit".to_string(),
                    field: Some("cashback_code".to_string()),
                    resets_at: None,
                },
                None,
            ),
            AppError::ServiceUnavailable(msg) => (
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorBody {
                    error: msg.clone(),
                    code: "service_unavailable".to_string(),
                    field: None,
                    resets_at: None,
                },
                None,
            ),
            // Internal variants log full detail server-side and NEVER expose internals to clients.
            AppError::Config(detail) => {
                error!(error_kind = "config", detail = %detail, "internal configuration error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ErrorBody {
                        error: "internal server error".to_string(),
                        code: "internal_error".to_string(),
                        field: None,
                        resets_at: None,
                    },
                    None,
                )
            }
            AppError::Storage(detail) => {
                error!(error_kind = "storage", detail = %detail, "internal storage error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ErrorBody {
                        error: "internal server error".to_string(),
                        code: "internal_error".to_string(),
                        field: None,
                        resets_at: None,
                    },
                    None,
                )
            }
            AppError::Internal(detail) => {
                error!(error_kind = "internal", detail = %detail, "internal server error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ErrorBody {
                        error: "internal server error".to_string(),
                        code: "internal_error".to_string(),
                        field: None,
                        resets_at: None,
                    },
                    None,
                )
            }
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, body, retry_after) = self.to_http_parts();
        let mut resp = (status, Json(body)).into_response();
        if let Some(secs) = retry_after {
            if let Ok(val) = HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
        }
        resp
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_error_never_leaks_sql_details() {
        let err = AppError::Storage(
            "sqlite error: UNIQUE constraint failed: users.nimiq_address at /var/lib/db.sqlite"
                .to_string(),
        );
        let (status, body, _) = err.to_http_parts();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body.code, "internal_error");
        assert_eq!(body.error, "internal server error");
        assert!(!body.error.contains("sqlite"));
        assert!(!body.error.contains("/var/lib"));
    }

    #[test]
    fn validation_and_limit_errors_map_cleanly() {
        let err = AppError::validation("email", "invalid email format");
        let (status, body, _) = err.to_http_parts();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body.code, "validation_error");
        assert_eq!(body.field.as_deref(), Some("email"));

        let rl = AppError::RateLimited {
            message: "slow down".to_string(),
            retry_after_secs: Some(30),
        };
        let resp = rl.into_response();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            resp.headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("30")
        );
    }
}
