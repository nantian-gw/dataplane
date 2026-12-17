#[test]
fn selects_http_backend_by_host_path_method_header_and_query() {
    let snapshot = Snapshot {
        http_routes: vec![HttpRoute {
            name: "route".to_string(),
            namespace: "default".to_string(),
            hostnames: vec!["api.example.com".to_string()],
            parent_refs: vec![],
            rules: vec![HttpRule {
                name: String::new(),
                matches: vec![HttpMatch {
                    path: "/users".to_string(),
                    path_type: "PathPrefix".to_string(),
                    method: "GET".to_string(),
                    headers: vec![HeaderMatch {
                        name: "x-env".to_string(),
                        value: "prod".to_string(),
                        match_type: "Exact".to_string(),
                        ..HeaderMatch::default()
                    }],
                    query_params: vec![QueryMatch {
                        name: "debug".to_string(),
                        value: "false".to_string(),
                        match_type: "Exact".to_string(),
                        ..QueryMatch::default()
                    }],
                    ..HttpMatch::default()
                }],
                filters: vec![],
                backend_refs: vec![backend_ref("default", "users", 8080)],
                timeouts: None,
                retry: None,
                session_persistence: None,
            }],
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
            security_policy: None,
        }],
        backends: vec![BackendCluster {
            name: "users:8080".to_string(),
            namespace: "default".to_string(),
            protocol: "HTTP".to_string(),
            endpoints: vec![BackendEndpoint {
                address: "10.0.0.10".to_string(),
                port: 8080,
                healthy: true,
            }],
            wasm_plugin: None,
                ai_service: None,
                token_policy: None,

                circuit_breaker: None,

                security_policy: None,

                }],
        ..Snapshot::default()
    };

    let request = RequestMeta::new(
        Some("api.example.com".to_string()),
        "/users?id=123&debug=false",
        "GET",
        headers(&[("x-env", "prod"), ("content-type", "application/json")]),
    );

    let selected = snapshot.select_backend(&request).expect("backend");
    assert_eq!(selected.route_kind, RouteKind::Http);
    assert_eq!(selected.route_name, "route");
    assert_eq!(selected.backend.address, "10.0.0.10");
}

fn security_policy_snapshot(
    listener_policy: Option<crate::SecurityPolicyConfig>,
    route_policy: Option<crate::SecurityPolicyConfig>,
    backend_policy: Option<crate::SecurityPolicyConfig>,
) -> Snapshot {
    Snapshot {
        listeners: vec![Listener {
            name: "default/gw/http".to_string(),
            port: 80,
            protocol: "HTTP".to_string(),
            attached_routes: vec!["default/orders".to_string()],
            security_policy: listener_policy,
            ..Listener::default()
        }],
        http_routes: vec![HttpRoute {
            name: "orders".to_string(),
            namespace: "default".to_string(),
            parent_refs: vec![],
            rules: vec![HttpRule {
                name: String::new(),
                matches: vec![HttpMatch {
                    path: "/orders".to_string(),
                    path_type: "PathPrefix".to_string(),
                    method: "GET".to_string(),
                    ..HttpMatch::default()
                }],
                backend_refs: vec![backend_ref("default", "orders", 8080)],
                ..HttpRule::default()
            }],
            security_policy: route_policy,
            ..HttpRoute::default()
        }],
        backends: vec![BackendCluster {
            name: "orders:8080".to_string(),
            namespace: "default".to_string(),
            protocol: "HTTP".to_string(),
            endpoints: vec![BackendEndpoint {
                address: "10.0.0.10".to_string(),
                port: 8080,
                healthy: true,
            }],
            security_policy: backend_policy,
            ..BackendCluster::default()
        }],
        ..Snapshot::default()
    }
}

#[test]
fn select_http_backend_merges_listener_route_and_backend_security_policies() {
    let mut snapshot = security_policy_snapshot(
        Some(crate::SecurityPolicyConfig {
            authn: Some(crate::SecurityAuthNConfig {
                basic_auth: Some(crate::BasicAuthConfig {
                    htpasswd_ref: "default/users".to_string(),
                    bcrypt: true,
                    realm: "Listener".to_string(),
                }),
                ..crate::SecurityAuthNConfig::default()
            }),
            ip: Some(crate::SecurityIpConfig {
                allow_cidrs: vec!["10.1.0.0/16".to_string()],
                deny_cidrs: Vec::new(),
            }),
            ..crate::SecurityPolicyConfig::default()
        }),
        Some(crate::SecurityPolicyConfig {
            authn: Some(crate::SecurityAuthNConfig {
                basic_auth: Some(crate::BasicAuthConfig {
                    htpasswd_ref: "default/route-users".to_string(),
                    bcrypt: true,
                    realm: "Route".to_string(),
                }),
                ..crate::SecurityAuthNConfig::default()
            }),
            cors: Some(crate::SecurityCorsConfig {
                allow_origins: vec!["https://app.example".to_string()],
                allow_methods: vec!["GET".to_string()],
                ..crate::SecurityCorsConfig::default()
            }),
            ..crate::SecurityPolicyConfig::default()
        }),
        Some(crate::SecurityPolicyConfig {
            authn: Some(crate::SecurityAuthNConfig {
                jwt: Some(crate::JwtAuthConfig {
                    issuer: "https://issuer.example".to_string(),
                    jwks_url: "https://issuer.example/jwks".to_string(),
                    ..crate::JwtAuthConfig::default()
                }),
                ..crate::SecurityAuthNConfig::default()
            }),
            ip: Some(crate::SecurityIpConfig {
                allow_cidrs: Vec::new(),
                deny_cidrs: vec!["10.0.0.0/8".to_string()],
            }),
            ..crate::SecurityPolicyConfig::default()
        }),
    );
    snapshot.rebuild_runtime_indexes();

    let selected = snapshot
        .select_http_route(&RequestMeta::with_port(
            None,
            80,
            "/orders/1",
            "GET",
            BTreeMap::new(),
        ))
        .expect("selected route");
    let policy = selected.security_policy.expect("effective security policy");

    let authn = policy.authn.expect("merged authn");
    assert_eq!(
        authn.jwt.as_ref().map(|jwt| jwt.issuer.as_str()),
        Some("https://issuer.example")
    );
    assert_eq!(
        authn
            .basic_auth
            .as_ref()
            .map(|basic_auth| basic_auth.realm.as_str()),
        Some("Route")
    );
    assert_eq!(
        policy
            .cors
            .as_ref()
            .map(|cors| cors.allow_origins.as_slice()),
        Some(["https://app.example".to_string()].as_slice())
    );
    let ip = policy.ip.expect("merged ip");
    assert_eq!(ip.allow_cidrs, vec!["10.1.0.0/16"]);
    assert!(ip.deny_cidrs.is_empty());
    let filter_types = selected
        .filters
        .iter()
        .map(|filter| filter.filter_type.as_str())
        .collect::<Vec<_>>();
    assert!(filter_types.contains(&"JwtAuth"));
    assert!(filter_types.contains(&"CORS"));
}

#[test]
fn security_policy_filters_include_jwt_cors_and_external_auth() {
    let policy = crate::SecurityPolicyConfig {
        authn: Some(crate::SecurityAuthNConfig {
            jwt: Some(crate::JwtAuthConfig {
                issuer: "https://issuer.example".to_string(),
                jwks_url: "https://issuer.example/jwks".to_string(),
                ..crate::JwtAuthConfig::default()
            }),
            ..crate::SecurityAuthNConfig::default()
        }),
        authz: Some(crate::SecurityAuthZConfig {
            external: Some(crate::ExternalAuthConfig {
                protocol: "HTTP".to_string(),
                backend_ref: Some(backend_ref("default", "ext-auth", 8080)),
                http: Some(crate::ExternalHttpAuth {
                    path_prefix: "/verify".to_string(),
                    headers_to_add: vec!["x-user".to_string()],
                }),
                ..crate::ExternalAuthConfig::default()
            }),
        }),
        cors: Some(crate::SecurityCorsConfig {
            allow_origins: vec!["https://app.example".to_string()],
            allow_methods: vec!["GET".to_string()],
            ..crate::SecurityCorsConfig::default()
        }),
        ..crate::SecurityPolicyConfig::default()
    };

    let filters = crate::security_policy_filters(&policy);
    let jwt = filters
        .iter()
        .find(|filter| filter.filter_type == "JwtAuth")
        .and_then(|filter| filter.jwt_auth.as_ref())
        .expect("jwt filter");
    assert_eq!(jwt.issuer.as_deref(), Some("https://issuer.example"));
    assert_eq!(jwt.jwks_url, "https://issuer.example/jwks");

    let cors = filters
        .iter()
        .find(|filter| filter.filter_type == "CORS")
        .and_then(|filter| filter.cors.as_ref())
        .expect("cors filter");
    assert_eq!(cors.allow_origins, vec!["https://app.example"]);

    let external = filters
        .iter()
        .find(|filter| filter.filter_type == "ExternalAuth")
        .and_then(|filter| filter.external_auth.as_ref())
        .expect("external auth filter");
    assert_eq!(external.http.path, "/verify");
    assert_eq!(external.http.allowed_headers, vec!["x-user"]);
}

#[test]
fn select_http_backend_preserves_listener_only_security_policy() {
    let mut snapshot = security_policy_snapshot(
        Some(crate::SecurityPolicyConfig {
            ip: Some(crate::SecurityIpConfig {
                allow_cidrs: vec!["10.1.0.0/16".to_string()],
                deny_cidrs: Vec::new(),
            }),
            ..crate::SecurityPolicyConfig::default()
        }),
        None,
        None,
    );
    snapshot.rebuild_runtime_indexes();

    let selected = snapshot
        .select_http_route(&RequestMeta::with_port(
            None,
            80,
            "/orders/1",
            "GET",
            BTreeMap::new(),
        ))
        .expect("selected route");
    let policy = selected.security_policy.expect("listener security policy");
    assert_eq!(
        policy
            .ip
            .as_ref()
            .map(|ip| ip.allow_cidrs.as_slice()),
        Some(["10.1.0.0/16".to_string()].as_slice())
    );
}
