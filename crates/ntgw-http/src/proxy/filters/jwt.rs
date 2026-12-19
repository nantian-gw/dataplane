use bytes::Bytes;
use ntgw_ir::JwtAuthFilter;
use pingora::http::RequestHeader;
use pingora::prelude::Session;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::filters::jwt::{JwtError, JwtValidator};

use super::super::{
    GatewayProxy, RequestContext, SelectedHttpRoute, assign_ctx_string,
    cache_selected_http_route_context, record_request_span,
};
use crate::filters::jwt_auth_filter;

const MAX_CACHED_JWT_VALIDATORS: usize = 64;
const JWT_VALIDATOR_IDLE_TTL: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct JwtValidatorKey {
    jwks_url: String,
    issuer: Option<String>,
    audience: Option<String>,
    cache_ttl_secs: Option<u64>,
}

impl JwtValidatorKey {
    fn from_filter(filter: &JwtAuthFilter) -> Self {
        Self {
            jwks_url: filter.jwks_url.clone(),
            issuer: filter.issuer.clone(),
            audience: filter.audience.clone(),
            cache_ttl_secs: filter.cache_ttl_secs,
        }
    }
}

struct CachedJwtValidator {
    validator: Arc<JwtValidator>,
    last_used: Instant,
}

struct JwtValidatorCache {
    entries: HashMap<JwtValidatorKey, CachedJwtValidator>,
    max_entries: usize,
    idle_ttl: Duration,
}

impl JwtValidatorCache {
    fn new(max_entries: usize, idle_ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            max_entries,
            idle_ttl,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn evict_idle(&mut self, now: Instant) {
        let idle_ttl = self.idle_ttl;
        self.entries
            .retain(|_, entry| now.saturating_duration_since(entry.last_used) < idle_ttl);
    }

    fn evict_least_recently_used(&mut self) {
        if let Some(oldest_key) = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(key, _)| key.clone())
        {
            self.entries.remove(&oldest_key);
        }
    }

    fn get_or_create(
        &mut self,
        filter: &JwtAuthFilter,
        now: Instant,
    ) -> Result<Arc<JwtValidator>, String> {
        self.evict_idle(now);

        let key = JwtValidatorKey::from_filter(filter);
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_used = now;
            return Ok(Arc::clone(&entry.validator));
        }

        let validator = Arc::new(
            JwtValidator::new(filter)
                .map_err(|e| format!("failed to create JWT validator: {e}"))?,
        );

        if self.max_entries > 0 && self.entries.len() >= self.max_entries {
            self.evict_least_recently_used();
        }

        self.entries.insert(
            key,
            CachedJwtValidator {
                validator: Arc::clone(&validator),
                last_used: now,
            },
        );
        Ok(validator)
    }
}

static JWT_VALIDATORS: LazyLock<Mutex<JwtValidatorCache>> = LazyLock::new(|| {
    Mutex::new(JwtValidatorCache::new(
        MAX_CACHED_JWT_VALIDATORS,
        JWT_VALIDATOR_IDLE_TTL,
    ))
});

pub(super) fn get_or_create_validator(
    jwt_auth: &JwtAuthFilter,
) -> Result<Arc<JwtValidator>, String> {
    let mut validators = JWT_VALIDATORS
        .lock()
        .map_err(|_| "JWT_VALIDATORS lock poisoned".to_string())?;
    validators.get_or_create(jwt_auth, Instant::now())
}

fn extract_bearer_token(request: &RequestHeader, jwt_auth: &JwtAuthFilter) -> Option<String> {
    let header_value = request.headers.get(&jwt_auth.header_name)?.to_str().ok()?;

    if header_value.starts_with(&jwt_auth.token_prefix) {
        Some(header_value[jwt_auth.token_prefix.len()..].to_string())
    } else {
        None
    }
}

/// Handles JWT authentication for a selected HTTP route.
/// Returns `Ok(true)` if the request was handled (early return, e.g. denied),
/// `Ok(false)` if processing should continue past JWT validation.
pub(super) async fn handle_jwt_auth(
    proxy: &GatewayProxy,
    session: &mut Session,
    ctx: &mut RequestContext,
    route: &SelectedHttpRoute,
) -> pingora::Result<bool> {
    let jwt_auth = match jwt_auth_filter(&route.filters) {
        Some(jwt) => jwt,
        None => return Ok(false),
    };

    let token = extract_bearer_token(session.req_header(), jwt_auth);
    let token = match token {
        Some(t) => t,
        None => {
            cache_selected_http_route_context(ctx, &proxy.access_log, route);
            ctx.status = 401;
            assign_ctx_string(&mut ctx.response_flags, "JWT");
            record_request_span(ctx);
            session
                .write_response_body(Some(Bytes::from("missing JWT token")), false)
                .await?;
            return Ok(true);
        }
    };

    let validator = match get_or_create_validator(jwt_auth) {
        Ok(v) => v,
        Err(e) => {
            ctx.status = 500;
            assign_ctx_string(&mut ctx.response_flags, "JWT");
            record_request_span(ctx);
            session
                .write_response_body(
                    Some(Bytes::from(format!("JWT validator error: {e}"))),
                    false,
                )
                .await?;
            return Ok(true);
        }
    };
    match validator
        .validate(&token, &jwt_auth.claims_to_headers)
        .await
    {
        Ok(claims) => {
            let req_header = session.req_header_mut();
            for (header_name, header_value) in claims {
                let _ = req_header.insert_header(header_name, header_value);
            }
        }
        Err(JwtError::Expired) => {
            cache_selected_http_route_context(ctx, &proxy.access_log, route);
            ctx.status = 401;
            assign_ctx_string(&mut ctx.response_flags, "JWT");
            record_request_span(ctx);
            session
                .write_response_body(Some(Bytes::from("JWT token expired")), false)
                .await?;
            return Ok(true);
        }
        Err(e) => {
            cache_selected_http_route_context(ctx, &proxy.access_log, route);
            ctx.status = 401;
            assign_ctx_string(&mut ctx.response_flags, "JWT");
            record_request_span(ctx);
            let body = Bytes::from(format!("JWT validation failed: {e}"));
            session.write_response_body(Some(body), false).await?;
            return Ok(true);
        }
    }

    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filters::jwt::tests::{TestKeypair, start_jwks_server};

    fn test_filter(jwks_url: &str) -> JwtAuthFilter {
        JwtAuthFilter {
            jwks_url: jwks_url.to_string(),
            issuer: None,
            audience: None,
            header_name: "Authorization".to_string(),
            token_prefix: "Bearer ".to_string(),
            claims_to_headers: vec![],
            cache_ttl_secs: Some(3600),
        }
    }

    #[test]
    fn validator_cache_keys_on_all_construction_inputs() {
        let mut cache = JwtValidatorCache::new(MAX_CACHED_JWT_VALIDATORS, JWT_VALIDATOR_IDLE_TTL);
        let now = Instant::now();

        let base = test_filter("https://idp.example.com/.well-known/jwks.json");
        let v1 = cache.get_or_create(&base, now).unwrap();
        let v1_again = cache.get_or_create(&base, now).unwrap();
        assert!(Arc::ptr_eq(&v1, &v1_again));
        assert_eq!(cache.len(), 1);

        let mut different_audience = base.clone();
        different_audience.audience = Some("audience-b".to_string());
        let v_audience = cache.get_or_create(&different_audience, now).unwrap();
        assert!(!Arc::ptr_eq(&v1, &v_audience));

        let mut different_issuer = base.clone();
        different_issuer.issuer = Some("https://issuer-b.example.com".to_string());
        let v_issuer = cache.get_or_create(&different_issuer, now).unwrap();
        assert!(!Arc::ptr_eq(&v1, &v_issuer));

        let mut different_ttl = base.clone();
        different_ttl.cache_ttl_secs = Some(60);
        let v_ttl = cache.get_or_create(&different_ttl, now).unwrap();
        assert!(!Arc::ptr_eq(&v1, &v_ttl));

        let mut different_url = base.clone();
        different_url.jwks_url = "https://idp.example.com/other/.well-known/jwks.json".to_string();
        let v_url = cache.get_or_create(&different_url, now).unwrap();
        assert!(!Arc::ptr_eq(&v1, &v_url));

        assert_eq!(cache.len(), 5);
    }

    #[test]
    fn validator_cache_is_bounded_and_reclaims_idle_entries() {
        let now = Instant::now();
        let idle_ttl = Duration::from_secs(60);
        let mut cache = JwtValidatorCache::new(2, idle_ttl);

        let f1 = test_filter("https://idp.example.com/jwks/one");
        let f2 = test_filter("https://idp.example.com/jwks/two");
        let f3 = test_filter("https://idp.example.com/jwks/three");

        let v1 = cache.get_or_create(&f1, now).unwrap();
        let v2 = cache
            .get_or_create(&f2, now + Duration::from_secs(1))
            .unwrap();
        assert_eq!(cache.len(), 2);

        // Touch f1 so f2 becomes the least recently used entry.
        let v1_again = cache
            .get_or_create(&f1, now + Duration::from_secs(2))
            .unwrap();
        assert!(Arc::ptr_eq(&v1, &v1_again));
        let v3 = cache
            .get_or_create(&f3, now + Duration::from_secs(3))
            .unwrap();
        assert_eq!(cache.len(), 2);

        // f2 was evicted, so recreating it yields a new validator.
        let v2_new = cache
            .get_or_create(&f2, now + Duration::from_secs(4))
            .unwrap();
        assert!(!Arc::ptr_eq(&v2, &v2_new));
        assert_eq!(cache.len(), 2);

        // Once the idle TTL elapses, unreferenced entries are reclaimed.
        let later = now + Duration::from_secs(10) + idle_ttl;
        let v3_new = cache.get_or_create(&f3, later).unwrap();
        assert!(!Arc::ptr_eq(&v3, &v3_new));
        assert_eq!(cache.len(), 1);
    }

    #[tokio::test]
    async fn validators_sharing_jwks_url_enforce_distinct_audience() {
        let keypair = TestKeypair::generate();
        let addr = start_jwks_server(&keypair).await;
        let jwks_url = format!("http://{addr}/.well-known/jwks.json");

        let mut filter_a = test_filter(&jwks_url);
        filter_a.audience = Some("audience-a".to_string());
        let mut filter_b = test_filter(&jwks_url);
        filter_b.audience = Some("audience-b".to_string());

        let mut cache = JwtValidatorCache::new(MAX_CACHED_JWT_VALIDATORS, JWT_VALIDATOR_IDLE_TTL);
        let now = Instant::now();
        let validator_a = cache.get_or_create(&filter_a, now).unwrap();
        let validator_b = cache.get_or_create(&filter_b, now).unwrap();
        assert!(!Arc::ptr_eq(&validator_a, &validator_b));

        let token = keypair.sign_token(&serde_json::json!({
            "aud": "audience-a",
            "exp": 9999999999_i64,
        }));

        assert!(validator_a.validate(&token, &[]).await.is_ok());
        let result = validator_b.validate(&token, &[]).await;
        assert!(
            matches!(result, Err(JwtError::InvalidToken(_))),
            "expected audience rejection, got: {result:?}"
        );
    }
}
