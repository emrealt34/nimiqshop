use std::sync::Arc;

use auth_security::{SessionClaims, VerifiedTunnelClient};
use axum::extract::{FromRef, FromRequestParts};
use axum::http::{header, request::Parts, Method};
use core_domain::AppError;

use crate::state::AppState;

#[derive(Debug, Clone)]
pub struct AuthedUser {
    pub user_id: String,
    pub jti: String,
    pub exp: u64,
    pub claims: SessionClaims,
}

#[derive(Debug, Clone)]
pub struct OptionalUser(pub Option<AuthedUser>);

#[derive(Debug, Clone)]
pub struct AuthedAdmin {
    pub admin_id: String,
    pub username: String,
    pub jti: String,
    pub exp: u64,
    pub client_ip: String,
    pub user_agent: String,
}

fn is_allowed_origin(origin: &str, app: &AppState) -> bool {
    let trimmed = origin.trim();
    if app.config.allowed_origins.iter().any(|o| o == trimmed) || trimmed == app.config.frontend_url {
        return true;
    }
    if app.config.allow_http_local {
        // Strict exact localhost/127.0.0.1 authority check (prevents http://localhost.evil.com bypass)
        if let Some(rest) = trimmed.strip_prefix("http://") {
            let host = rest.split('/').next().unwrap_or("");
            let host_only = host.split(':').next().unwrap_or("");
            if host_only == "localhost" || host_only == "127.0.0.1" {
                return true;
            }
        }
    }
    false
}

/// Returns (token, came_from_cookie)
fn extract_bearer_or_cookie(parts: &Parts, cookie_name: &str) -> Option<(String, bool)> {
    if let Some(auth_hdr) = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(token) = auth_hdr
            .strip_prefix("Bearer ")
            .or_else(|| auth_hdr.strip_prefix("bearer "))
        {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                return Some((trimmed.to_string(), false));
            }
        }
    }

    if let Some(cookie_hdr) = parts
        .headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
    {
        for part in cookie_hdr.split(';') {
            let mut kv = part.trim().splitn(2, '=');
            if let (Some(k), Some(v)) = (kv.next(), kv.next()) {
                if k.trim() == cookie_name && !v.trim().is_empty() {
                    return Some((v.trim().to_string(), true));
                }
            }
        }
    }

    None
}

fn verify_csrf_if_mutating(parts: &Parts, from_cookie: bool, app: &AppState) -> Result<(), AppError> {
    if !matches!(
        parts.method,
        Method::POST | Method::PUT | Method::DELETE | Method::PATCH
    ) {
        return Ok(());
    }
    if let Some(origin) = parts.headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        if !is_allowed_origin(origin, app) {
            return Err(AppError::Forbidden("CSRF origin check failed".into()));
        }
    } else if from_cookie {
        // HIGH-02 remediation: cookie-authenticated mutations MUST carry a valid Origin header
        return Err(AppError::Forbidden("missing Origin header for cookie-authenticated mutation".into()));
    }
    Ok(())
}

impl<S> FromRequestParts<S> for AuthedUser
where
    Arc<AppState>: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let app = Arc::<AppState>::from_ref(state);
        let (token, from_cookie) = extract_bearer_or_cookie(parts, "nimshop_session")
            .ok_or_else(|| AppError::Unauthorized("authentication required".into()))?;

        verify_csrf_if_mutating(parts, from_cookie, &app)?;

        let claims = app
            .user_jwt
            .verify_session_token(&token)
            .map_err(|_| AppError::Unauthorized("invalid or expired session".into()))?;

        if claims.role.as_deref() != Some("user") {
            return Err(AppError::Unauthorized("invalid token role".into()));
        }

        Ok(AuthedUser {
            user_id: claims.sub.clone(),
            jti: claims.jti.clone(),
            exp: claims.exp,
            claims,
        })
    }
}

impl<S> FromRequestParts<S> for OptionalUser
where
    Arc<AppState>: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Ok(OptionalUser(
            AuthedUser::from_request_parts(parts, state).await.ok(),
        ))
    }
}

impl<S> FromRequestParts<S> for AuthedAdmin
where
    Arc<AppState>: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let app = Arc::<AppState>::from_ref(state);
        let (token, from_cookie) = extract_bearer_or_cookie(parts, "nimshop_admin")
            .ok_or_else(|| AppError::Unauthorized("admin authentication required".into()))?;

        verify_csrf_if_mutating(parts, from_cookie, &app)?;

        let claims = app
            .admin_jwt
            .verify_session_token(&token)
            .map_err(|_| AppError::Unauthorized("invalid or expired admin session".into()))?;

        if claims.role.as_deref() != Some("admin") {
            return Err(AppError::Forbidden("admin role required".into()));
        }

        let client_ip = parts
            .extensions
            .get::<VerifiedTunnelClient>()
            .map(|c| c.ip.to_string())
            .unwrap_or_else(|| "127.0.0.1".into());

        let user_agent = parts
            .headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(|s| core_domain::sanitize_text(s, 180))
            .unwrap_or_default();

        Ok(AuthedAdmin {
            admin_id: claims.sub.clone(),
            username: claims.uid.clone(),
            jti: claims.jti,
            exp: claims.exp,
            client_ip,
            user_agent,
        })
    }
}
