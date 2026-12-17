use parking_lot::{Mutex, RwLock};
use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Result, anyhow};
use axum::{
    extract::State,
    http::{HeaderValue, Request, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use ntgw_observability::ReloadingFile;
use subtle::ConstantTimeEq;

use super::AdminRuntimeConfig;

const ADMIN_BEARER_TOKEN_REFRESH_INTERVAL: Duration = Duration::ZERO;

#[derive(Clone)]
pub(crate) struct AdminAuth {
    config: Arc<RwLock<AdminRuntimeConfig>>,
    token_file: Arc<Mutex<Option<TokenFileCache>>>,
}

struct TokenFileCache {
    path: String,
    file: ReloadingFile<Arc<str>>,
    last_good: Option<Arc<str>>,
}

enum BearerTokenResolution {
    NotConfigured,
    Token(Arc<str>),
    Unavailable,
}

impl AdminAuth {
    pub(crate) fn new(config: Arc<RwLock<AdminRuntimeConfig>>) -> Self {
        Self {
            config,
            token_file: Arc::new(Mutex::new(None)),
        }
    }

    fn resolve_bearer_token(&self) -> BearerTokenResolution {
        let config = self.config.read().clone();

        if let Some(path) = trimmed_non_empty(config.admin_bearer_token_file.as_deref()) {
            return self.resolve_token_file(path);
        }

        match trimmed_non_empty(config.admin_bearer_token.as_deref()) {
            Some(token) => BearerTokenResolution::Token(Arc::<str>::from(token)),
            None => BearerTokenResolution::NotConfigured,
        }
    }

    fn resolve_token_file(&self, path: &str) -> BearerTokenResolution {
        let mut guard = self.token_file.lock();
        if guard
            .as_ref()
            .is_none_or(|cache| cache.path.as_str() != path)
        {
            *guard = Some(TokenFileCache {
                path: path.to_string(),
                file: ReloadingFile::new_lazy(
                    PathBuf::from(path),
                    ADMIN_BEARER_TOKEN_REFRESH_INTERVAL,
                    parse_admin_bearer_token,
                ),
                last_good: None,
            });
        }
        let Some(cache) = guard.as_mut() else {
            return BearerTokenResolution::Unavailable;
        };

        match cache.file.load() {
            Ok(token) => {
                cache.last_good = Some(token.clone());
                BearerTokenResolution::Token(token)
            }
            Err(err) => {
                if let Some(token) = cache.last_good.clone() {
                    tracing::warn!(
                        path = %path,
                        error = %err,
                        "failed to reload admin bearer token file; keeping last known good token"
                    );
                    BearerTokenResolution::Token(token)
                } else {
                    tracing::error!(
                        path = %path,
                        error = %err,
                        "failed to load admin bearer token file; admin API is unavailable"
                    );
                    BearerTokenResolution::Unavailable
                }
            }
        }
    }
}

pub(crate) async fn require_bearer_auth(
    State(auth): State<AdminAuth>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let expected = match auth.resolve_bearer_token() {
        BearerTokenResolution::NotConfigured => return next.run(request).await,
        BearerTokenResolution::Token(expected) => expected,
        BearerTokenResolution::Unavailable => return unavailable_response(),
    };
    let authorized = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| is_authorized(value, expected.as_ref()));

    if authorized {
        next.run(request).await
    } else {
        unauthorized_response()
    }
}

pub(crate) fn is_authorized(value: &str, expected: &str) -> bool {
    let mut parts = value.split_whitespace();
    let Some(scheme) = parts.next() else {
        return false;
    };
    let Some(token) = parts.next() else {
        return false;
    };
    if parts.next().is_some() || !scheme.eq_ignore_ascii_case("Bearer") {
        return false;
    }

    token.as_bytes().ct_eq(expected.as_bytes()).into()
}

fn unauthorized_response() -> Response {
    let mut response = StatusCode::UNAUTHORIZED.into_response();
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Bearer realm=\"nantian-dataplane-admin\""),
    );
    response
}

fn unavailable_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "admin authentication unavailable",
    )
        .into_response()
}

fn trimmed_non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn parse_admin_bearer_token(bytes: &[u8]) -> Result<Arc<str>> {
    let raw = std::str::from_utf8(bytes)?;
    let token = raw.trim();
    if token.is_empty() {
        return Err(anyhow!("admin bearer token file is empty"));
    }
    #[cfg(test)]
    if token.starts_with("cache-count-") {
        TOKEN_FILE_PARSE_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    Ok(Arc::<str>::from(token))
}

#[cfg(test)]
pub(crate) static TOKEN_FILE_PARSE_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
