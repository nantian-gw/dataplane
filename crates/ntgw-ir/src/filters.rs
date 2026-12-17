use serde::{Deserialize, Serialize};

use crate::{BackendRef, SecurityPolicyConfig};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Filter {
    #[serde(rename = "type")]
    pub filter_type: String,
    pub header_modifier: Option<HeaderModifier>,
    pub cors: Option<CorsFilter>,
    pub request_redirect: Option<RequestRedirectFilter>,
    pub url_rewrite: Option<UrlRewriteFilter>,
    pub request_mirror: Option<RequestMirrorFilter>,
    pub external_auth: Option<ExternalAuthFilter>,
    pub extension_ref: Option<ExtensionFilter>,
    pub jwt_auth: Option<JwtAuthFilter>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HeaderModifier {
    pub set: Vec<HeaderOperation>,
    pub add: Vec<HeaderOperation>,
    pub remove: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HeaderOperation {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CorsFilter {
    pub allow_origins: Vec<String>,
    pub allow_methods: Vec<String>,
    pub allow_headers: Vec<String>,
    pub expose_headers: Vec<String>,
    pub allow_credentials: bool,
    pub max_age: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RequestRedirectFilter {
    pub scheme: String,
    pub hostname: String,
    pub path: Option<PathModifier>,
    pub port: u32,
    pub status_code: u16,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UrlRewriteFilter {
    pub hostname: String,
    pub path: Option<PathModifier>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PathModifier {
    pub modifier_type: String,
    pub replace_full_path: String,
    pub replace_prefix_match: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RequestMirrorFilter {
    pub backend_ref: BackendRef,
    pub percent: Option<u32>,
    pub fraction: Option<Fraction>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExternalAuthFilter {
    pub protocol: String,
    pub backend_ref: BackendRef,
    pub http: ExternalHTTPAuthConfig,
    pub grpc: ExternalGRPCAuthConfig,
    pub forward_body_max_size: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExternalHTTPAuthConfig {
    pub path: String,
    pub allowed_headers: Vec<String>,
    pub allowed_response_headers: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExternalGRPCAuthConfig {
    pub allowed_headers: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtensionFilter {
    pub resolved: bool,
    pub message: String,
    pub extension_type: String,
    pub direct_response: Option<DirectResponseFilter>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DirectResponseFilter {
    pub status_code: u16,
    pub body: String,
    pub content_type: String,
    pub headers: Vec<HeaderOperation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fraction {
    pub numerator: u32,
    pub denominator: u32,
}

impl Default for Fraction {
    fn default() -> Self {
        Self {
            numerator: 0,
            denominator: 100,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MatchedHttpPath {
    pub path: String,
    pub path_type: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JwtAuthFilter {
    pub jwks_url: String,
    pub issuer: Option<String>,
    pub audience: Option<String>,
    #[serde(default = "default_header_name")]
    pub header_name: String,
    #[serde(default = "default_token_prefix")]
    pub token_prefix: String,
    pub claims_to_headers: Vec<ClaimToHeader>,
    pub cache_ttl_secs: Option<u64>,
}

fn default_header_name() -> String {
    "Authorization".to_string()
}

fn default_token_prefix() -> String {
    "Bearer ".to_string()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClaimToHeader {
    pub claim: String,
    pub header: String,
}

/// Builds request/response filters derived from a resolved security policy.
///
/// SecurityPolicy is a separate CRD from the Gateway API filter list, so its
/// JWT, CORS and external-authorization settings are translated into the same
/// filter representation the proxy already enforces.
pub fn security_policy_filters(policy: &SecurityPolicyConfig) -> Vec<Filter> {
    let mut filters = Vec::new();
    if let Some(jwt) = policy.authn.as_ref().and_then(|authn| authn.jwt.as_ref()) {
        filters.push(Filter {
            filter_type: "JwtAuth".to_string(),
            jwt_auth: Some(JwtAuthFilter {
                jwks_url: jwt.jwks_url.clone(),
                issuer: (!jwt.issuer.is_empty()).then(|| jwt.issuer.clone()),
                audience: (!jwt.audience.is_empty()).then(|| jwt.audience.clone()),
                header_name: if jwt.header_name.is_empty() {
                    default_header_name()
                } else {
                    jwt.header_name.clone()
                },
                token_prefix: if jwt.token_prefix.is_empty() {
                    default_token_prefix()
                } else {
                    jwt.token_prefix.clone()
                },
                claims_to_headers: jwt
                    .claims_to_headers
                    .iter()
                    .map(|(claim, header)| ClaimToHeader {
                        claim: claim.clone(),
                        header: header.clone(),
                    })
                    .collect(),
                cache_ttl_secs: (jwt.cache_ttl_secs > 0).then_some(jwt.cache_ttl_secs as u64),
            }),
            ..Filter::default()
        });
    }
    if let Some(cors) = policy.cors.as_ref() {
        filters.push(Filter {
            filter_type: "CORS".to_string(),
            cors: Some(CorsFilter {
                allow_origins: cors.allow_origins.clone(),
                allow_methods: cors.allow_methods.clone(),
                allow_headers: cors.allow_headers.clone(),
                expose_headers: cors.expose_headers.clone(),
                allow_credentials: cors.allow_credentials,
                max_age: (cors.max_age > 0).then_some(cors.max_age as u32),
            }),
            ..Filter::default()
        });
    }
    if let Some(external) = policy
        .authz
        .as_ref()
        .and_then(|authz| authz.external.as_ref())
    {
        let http = external.http.as_ref();
        filters.push(Filter {
            filter_type: "ExternalAuth".to_string(),
            external_auth: Some(ExternalAuthFilter {
                protocol: external.protocol.clone(),
                backend_ref: external.backend_ref.clone().unwrap_or_default(),
                http: ExternalHTTPAuthConfig {
                    path: http.map(|h| h.path_prefix.clone()).unwrap_or_default(),
                    allowed_headers: http.map(|h| h.headers_to_add.clone()).unwrap_or_default(),
                    allowed_response_headers: Vec::new(),
                },
                grpc: ExternalGRPCAuthConfig {
                    allowed_headers: Vec::new(),
                },
                forward_body_max_size: (external.forward_body_max_size > 0)
                    .then_some(external.forward_body_max_size as u32),
            }),
            ..Filter::default()
        });
    }
    filters
}

/// Adds policy-derived filters to a route's filter list, replacing any
/// same-type filter so the resolved policy always wins.
pub fn merge_security_policy_filters(filters: &mut Vec<Filter>, policy: &SecurityPolicyConfig) {
    let policy_filters = security_policy_filters(policy);
    if policy_filters.is_empty() {
        return;
    }
    let policy_types: Vec<String> = policy_filters
        .iter()
        .map(|filter| filter.filter_type.to_ascii_lowercase())
        .collect();
    filters.retain(|filter| {
        let filter_type = filter.filter_type.to_ascii_lowercase();
        !policy_types.contains(&filter_type)
    });
    filters.extend(policy_filters);
}
