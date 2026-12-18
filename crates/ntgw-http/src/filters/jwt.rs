use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use ntgw_ir::{ClaimToHeader, JwtAuthFilter};
use parking_lot::{Mutex, RwLock};
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;

/// Upper bound for the forced-refresh cooldown triggered by unknown `kid` values.
const MAX_FORCED_REFRESH_COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub(crate) enum JwtError {
    MissingToken,
    InvalidToken(String),
    NoMatchingKey(String),
    Expired,
    JwksFetchFailed(String),
}

impl fmt::Display for JwtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JwtError::MissingToken => write!(f, "missing JWT token"),
            JwtError::InvalidToken(msg) => write!(f, "invalid JWT token: {msg}"),
            JwtError::NoMatchingKey(kid) => write!(f, "no matching JWK for kid: {kid}"),
            JwtError::Expired => write!(f, "JWT token expired"),
            JwtError::JwksFetchFailed(msg) => write!(f, "JWKS fetch failed: {msg}"),
        }
    }
}

impl std::error::Error for JwtError {}

#[derive(Debug, Deserialize)]
struct JwksResponse {
    keys: Vec<JwkKey>,
}

#[derive(Debug, Deserialize)]
struct JwkKey {
    kid: String,
    kty: String,
    n: String,
    e: String,
}

struct KeyCache {
    keys: HashMap<String, DecodingKey>,
    fetched_at: Instant,
}

#[derive(Default)]
struct RefreshState {
    last_forced_attempt: Option<Instant>,
    last_failure: Option<(Instant, String)>,
}

enum RefreshTrigger {
    Expired,
    UnknownKid(String),
}

pub(crate) struct JwtValidator {
    jwks_url: String,
    issuer: Option<String>,
    audience: Option<String>,
    cache: RwLock<KeyCache>,
    cache_ttl: Duration,
    refresh_cooldown: Duration,
    refresh_lock: AsyncMutex<()>,
    refresh_state: Mutex<RefreshState>,
    http_client: reqwest::Client,
}

impl JwtValidator {
    pub(crate) fn new(filter: &JwtAuthFilter) -> Result<Self, JwtError> {
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| JwtError::JwksFetchFailed(format!("failed to build HTTP client: {e}")))?;

        let cache_ttl = Duration::from_secs(filter.cache_ttl_secs.unwrap_or(3600));
        let refresh_cooldown = cache_ttl.min(MAX_FORCED_REFRESH_COOLDOWN);

        Ok(Self {
            jwks_url: filter.jwks_url.clone(),
            issuer: filter.issuer.clone(),
            audience: filter.audience.clone(),
            cache: RwLock::new(KeyCache {
                keys: HashMap::new(),
                // Force initial JWKS fetch on first use by backdating the cache timestamp
                fetched_at: Instant::now() - cache_ttl,
            }),
            cache_ttl,
            refresh_cooldown,
            refresh_lock: AsyncMutex::new(()),
            refresh_state: Mutex::new(RefreshState::default()),
            http_client,
        })
    }

    fn needs_refresh(&self) -> bool {
        self.cache.read().fetched_at.elapsed() >= self.cache_ttl
    }

    fn get_key(&self, kid: &str) -> Result<Option<DecodingKey>, JwtError> {
        Ok(self.cache.read().keys.get(kid).cloned())
    }

    fn cache_is_empty(&self) -> bool {
        self.cache.read().keys.is_empty()
    }

    fn failure_within_cooldown(&self) -> Option<String> {
        let state = self.refresh_state.lock();
        state.last_failure.as_ref().and_then(|(at, message)| {
            (at.elapsed() < self.refresh_cooldown).then(|| message.clone())
        })
    }

    fn forced_refresh_within_cooldown(&self) -> bool {
        self.refresh_state
            .lock()
            .last_forced_attempt
            .is_some_and(|at| at.elapsed() < self.refresh_cooldown)
    }

    fn cooldown_skip(&self, trigger: &RefreshTrigger) -> Result<(), JwtError> {
        if matches!(trigger, RefreshTrigger::Expired)
            && self.cache_is_empty()
            && let Some((_, message)) = self.refresh_state.lock().last_failure.clone()
        {
            return Err(JwtError::JwksFetchFailed(message));
        }
        Ok(())
    }

    async fn refresh_jwks(&self, trigger: RefreshTrigger) -> Result<(), JwtError> {
        let forced = matches!(trigger, RefreshTrigger::UnknownKid(_));

        if self.failure_within_cooldown().is_some()
            || (forced && self.forced_refresh_within_cooldown())
        {
            return self.cooldown_skip(&trigger);
        }

        let _guard = self.refresh_lock.lock().await;

        let already_satisfied = match &trigger {
            RefreshTrigger::Expired => !self.needs_refresh(),
            RefreshTrigger::UnknownKid(kid) => self.get_key(kid)?.is_some(),
        };
        if already_satisfied {
            return Ok(());
        }

        if self.failure_within_cooldown().is_some()
            || (forced && self.forced_refresh_within_cooldown())
        {
            return self.cooldown_skip(&trigger);
        }

        if forced {
            self.refresh_state.lock().last_forced_attempt = Some(Instant::now());
        }

        match self.fetch_and_cache_jwks().await {
            Ok(()) => {
                self.refresh_state.lock().last_failure = None;
                Ok(())
            }
            Err(e) => {
                tracing::warn!(
                    jwks_url = %self.jwks_url,
                    error = %e,
                    "JWKS refresh failed; keeping cached keys",
                );
                self.refresh_state.lock().last_failure = Some((Instant::now(), e.to_string()));
                Err(e)
            }
        }
    }

    async fn resolve_key(&self, kid: &str) -> Result<DecodingKey, JwtError> {
        let mut refreshed = false;
        if self.needs_refresh() {
            match self.refresh_jwks(RefreshTrigger::Expired).await {
                Ok(()) => {}
                Err(e) => {
                    if let Some(key) = self.get_key(kid)? {
                        tracing::warn!(
                            kid = %kid,
                            error = %e,
                            "JWKS refresh failed; validating with stale cached key",
                        );
                        return Ok(key);
                    }
                    return Err(e);
                }
            }
            refreshed = true;
        }

        if let Some(key) = self.get_key(kid)? {
            return Ok(key);
        }

        if !refreshed {
            self.refresh_jwks(RefreshTrigger::UnknownKid(kid.to_string()))
                .await?;
        }

        self.get_key(kid)?
            .ok_or_else(|| JwtError::NoMatchingKey(kid.to_string()))
    }

    pub(crate) async fn validate(
        &self,
        token: &str,
        claims_to_headers: &[ClaimToHeader],
    ) -> Result<HashMap<String, String>, JwtError> {
        if token.is_empty() {
            return Err(JwtError::MissingToken);
        }

        let header = decode_header(token)
            .map_err(|e| JwtError::InvalidToken(format!("failed to decode header: {e}")))?;

        let kid = header.kid.ok_or_else(|| {
            JwtError::InvalidToken("token header missing 'kid' claim".to_string())
        })?;

        let key = self.resolve_key(&kid).await?;

        let mut validation = Validation::new(Algorithm::RS256);
        validation.algorithms = vec![Algorithm::RS256];
        validation.validate_exp = true;

        if let Some(ref issuer) = self.issuer {
            validation.set_issuer(&[issuer]);
        }
        if let Some(ref audience) = self.audience {
            validation.set_audience(&[audience]);
        }

        let token_data = match decode::<serde_json::Value>(token, &key, &validation) {
            Ok(data) => data,
            Err(e) => match e.kind() {
                ErrorKind::ExpiredSignature => return Err(JwtError::Expired),
                _ => return Err(JwtError::InvalidToken(e.to_string())),
            },
        };

        let mut headers = HashMap::new();
        if let Some(claims) = token_data.claims.as_object() {
            for mapping in claims_to_headers {
                if let Some(value) = claims.get(&mapping.claim) {
                    let header_value = match value {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    headers.insert(mapping.header.clone(), header_value);
                }
            }
        }

        Ok(headers)
    }

    async fn fetch_and_cache_jwks(&self) -> Result<(), JwtError> {
        let response = self
            .http_client
            .get(&self.jwks_url)
            .send()
            .await
            .map_err(|e| JwtError::JwksFetchFailed(format!("HTTP request failed: {e}")))?;

        if !response.status().is_success() {
            return Err(JwtError::JwksFetchFailed(format!(
                "HTTP {} from JWKS endpoint",
                response.status()
            )));
        }

        let jwks: JwksResponse = response
            .json()
            .await
            .map_err(|e| JwtError::JwksFetchFailed(format!("failed to parse JWKS: {e}")))?;

        let mut keys = HashMap::new();
        for key in &jwks.keys {
            if key.kty != "RSA" {
                continue;
            }
            match DecodingKey::from_rsa_components(&key.n, &key.e) {
                Ok(decoding_key) => {
                    keys.insert(key.kid.clone(), decoding_key);
                }
                Err(e) => {
                    // Skip invalid keys and continue — a subsequent key may be valid
                    tracing::warn!(
                        kid = %key.kid,
                        error = %e,
                        "failed to create decoding key from JWK",
                    );
                }
            }
        }

        if keys.is_empty() {
            return Err(JwtError::JwksFetchFailed(
                "no valid RSA keys in JWKS response".to_string(),
            ));
        }

        let mut cache = self.cache.write();
        cache.keys = keys;
        cache.fetched_at = Instant::now();
        Ok(())
    }
}

#[cfg(test)]
mod tests;
