#[test]
fn decodes_http_route_timeouts_from_proto() {
    let snapshot = Snapshot::from(proto::ConfigSnapshot {
        http_routes: vec![proto::HttpRoute {
            name: "route".to_string(),
            namespace: "default".to_string(),
            rules: vec![proto::HttpRule {
                name: String::new(),
                timeouts: Some(proto::HttpRouteTimeouts {
                    request: Some(prost_types::Duration {
                        seconds: 12,
                        nanos: 0,
                    }),
                    backend_request: Some(prost_types::Duration {
                        seconds: 3,
                        nanos: 0,
                    }),
                }),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    });

    let timeouts = snapshot.http_routes[0].rules[0]
        .timeouts
        .as_ref()
        .expect("route timeouts");

    assert_eq!(timeouts.request, Some(std::time::Duration::from_secs(12)));
    assert_eq!(
        timeouts.backend_request,
        Some(std::time::Duration::from_secs(3))
    );
}

#[test]
fn from_proto_retains_http_grpc_and_stream_route_labels() {
    let snapshot = Snapshot::from(proto::ConfigSnapshot {
        http_routes: vec![proto::HttpRoute {
            name: "http-route".to_string(),
            namespace: "default".to_string(),
            labels: std::collections::HashMap::from([("team".to_string(), "edge".to_string())]),
            ..Default::default()
        }],
        grpc_routes: vec![proto::GrpcRoute {
            name: "grpc-route".to_string(),
            namespace: "default".to_string(),
            labels: std::collections::HashMap::from([("team".to_string(), "api".to_string())]),
            ..Default::default()
        }],
        stream_routes: vec![proto::StreamRoute {
            name: "stream-route".to_string(),
            namespace: "default".to_string(),
            labels: std::collections::HashMap::from([("team".to_string(), "tcp".to_string())]),
            ..Default::default()
        }],
        ..Default::default()
    });

    assert_eq!(
        snapshot.http_routes[0].labels.get("team"),
        Some(&"edge".to_string())
    );
    assert_eq!(
        snapshot.grpc_routes[0].labels.get("team"),
        Some(&"api".to_string())
    );
    assert_eq!(
        snapshot.stream_routes[0].labels.get("team"),
        Some(&"tcp".to_string())
    );
}

#[test]
fn selects_http_route_without_backend_for_redirect_rule() {
    let snapshot = Snapshot {
        http_routes: vec![HttpRoute {
            name: "redirect".to_string(),
            namespace: "default".to_string(),
            hostnames: vec!["example.com".to_string()],
            parent_refs: vec![],
            rules: vec![HttpRule {
                name: String::new(),
                matches: vec![HttpMatch {
                    path: "/legacy".to_string(),
                    path_type: "PathPrefix".to_string(),
                    ..HttpMatch::default()
                }],
                filters: vec![Filter {
                    filter_type: "RequestRedirect".to_string(),
                    request_redirect: Some(crate::RequestRedirectFilter {
                        scheme: "https".to_string(),
                        ..crate::RequestRedirectFilter::default()
                    }),
                    ..Filter::default()
                }],
                backend_refs: vec![],
                timeouts: None,
                retry: None,
                session_persistence: None,
            }],
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
            security_policy: None,
        }],
        ..Snapshot::default()
    };

    let route = snapshot
        .select_http_route(&RequestMeta::new(
            Some("example.com".to_string()),
            "/legacy/docs",
            "GET",
            BTreeMap::new(),
        ))
        .expect("route");

    assert_eq!(route.route_name, "redirect");
    assert!(route.backend.is_none());
    assert_eq!(route.matched_http_path.path, "/legacy");
    assert_eq!(
        route.filters[0]
            .request_redirect
            .as_ref()
            .expect("request redirect")
            .scheme,
        "https"
    );
}

#[test]
fn select_http_route_preserves_rule_then_backend_filter_order() {
    let snapshot = Snapshot {
        http_routes: vec![HttpRoute {
            name: "route".to_string(),
            namespace: "default".to_string(),
            hostnames: vec!["example.com".to_string()],
            parent_refs: vec![],
            rules: vec![HttpRule {
                name: String::new(),
                matches: vec![HttpMatch {
                    path: "/".to_string(),
                    path_type: "PathPrefix".to_string(),
                    ..HttpMatch::default()
                }],
                filters: vec![Filter {
                    filter_type: "RequestHeaderModifier".to_string(),
                    header_modifier: Some(crate::HeaderModifier {
                        set: vec![crate::HeaderOperation {
                            name: "x-rule".to_string(),
                            value: "1".to_string(),
                        }],
                        ..crate::HeaderModifier::default()
                    }),
                    ..Filter::default()
                }],
                backend_refs: vec![BackendRef {
                    namespace: "default".to_string(),
                    name: "echo".to_string(),
                    port: 8080,
                    filters: vec![Filter {
                        filter_type: "ResponseHeaderModifier".to_string(),
                        header_modifier: Some(crate::HeaderModifier {
                            set: vec![crate::HeaderOperation {
                                name: "x-backend".to_string(),
                                value: "1".to_string(),
                            }],
                            ..crate::HeaderModifier::default()
                        }),
                        ..Filter::default()
                    }],
                    ..BackendRef::default()
                }],
                ..HttpRule::default()
            }],
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
            security_policy: None,
        }],
        backends: vec![BackendCluster {
            name: "echo:8080".to_string(),
            namespace: "default".to_string(),
            protocol: "HTTP".to_string(),
            endpoints: vec![BackendEndpoint {
                address: "127.0.0.1".to_string(),
                port: 8080,
                healthy: true,
            }],
            wasm_plugin: None,
                ai_service: None,
                token_policy: None,

                security_policy: None,
                circuit_breaker: None,
                }],
        ..Snapshot::default()
    };

    let route = snapshot
        .select_http_route(&RequestMeta::new(
            Some("example.com".to_string()),
            "/",
            "GET",
            BTreeMap::new(),
        ))
        .expect("route");

    assert_eq!(route.filters.len(), 2);
    assert_eq!(route.filters[0].filter_type, "RequestHeaderModifier");
    assert_eq!(route.filters[1].filter_type, "ResponseHeaderModifier");
}

#[test]
fn decodes_security_policy_from_listener_route_and_backend_proto() {
    let listener_policy = proto::SecurityPolicyConfig {
        ip: Some(proto::SecurityIpConfig {
            allow_cidrs: vec!["10.1.0.0/16".to_string()],
            deny_cidrs: Vec::new(),
        }),
        ..Default::default()
    };
    let route_policy = proto::SecurityPolicyConfig {
        cors: Some(proto::SecurityCorsConfig {
            allow_origins: vec!["https://app.example".to_string()],
            allow_methods: vec!["GET".to_string()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let backend_policy = proto::SecurityPolicyConfig {
        authn: Some(proto::SecurityAuthNConfig {
            basic_auth: Some(proto::BasicAuthConfig {
                htpasswd_ref: "default/users".to_string(),
                bcrypt: true,
                realm: "Backend".to_string(),
            }),
            ..Default::default()
        }),
        rate_limit: vec![proto::RateLimitRule {
            scope: proto::RateLimitScope::Route as i32,
            requests_per_second: 10,
            burst: 20,
            key_type: "header".to_string(),
            on_limit: proto::RateLimitAction::Queue as i32,
            key_header_name: "x-client".to_string(),
        }],
        ..Default::default()
    };

    let snapshot = Snapshot::from(proto::ConfigSnapshot {
        listeners: vec![proto::Listener {
            name: "default/gw/http".to_string(),
            security_policy: Some(listener_policy),
            ..Default::default()
        }],
        http_routes: vec![proto::HttpRoute {
            name: "route".to_string(),
            namespace: "default".to_string(),
            security_policy: Some(route_policy),
            ..Default::default()
        }],
        backends: vec![proto::BackendCluster {
            name: "orders:8080".to_string(),
            namespace: "default".to_string(),
            security_policy: Some(backend_policy),
            ..Default::default()
        }],
        ..Default::default()
    });

    let listener_ip = snapshot.listeners[0]
        .security_policy
        .as_ref()
        .and_then(|policy| policy.ip.as_ref())
        .expect("listener ip policy");
    assert_eq!(listener_ip.allow_cidrs, vec!["10.1.0.0/16"]);

    let route_cors = snapshot.http_routes[0]
        .security_policy
        .as_ref()
        .and_then(|policy| policy.cors.as_ref())
        .expect("route cors policy");
    assert_eq!(route_cors.allow_origins, vec!["https://app.example"]);

    let backend_basic_auth = snapshot.backends[0]
        .security_policy
        .as_ref()
        .and_then(|policy| policy.authn.as_ref())
        .and_then(|authn| authn.basic_auth.as_ref())
        .expect("backend basic auth policy");
    assert_eq!(backend_basic_auth.htpasswd_ref, "default/users");
    assert_eq!(backend_basic_auth.realm, "Backend");
    let backend_rate_limit = snapshot.backends[0]
        .security_policy
        .as_ref()
        .map(|policy| policy.rate_limit.as_slice())
        .expect("backend rate limit policy");
    assert_eq!(backend_rate_limit.len(), 1);
    assert_eq!(backend_rate_limit[0].scope, "route");
    assert_eq!(backend_rate_limit[0].requests_per_second, 10);
    assert_eq!(backend_rate_limit[0].burst, 20);
    assert_eq!(backend_rate_limit[0].key_type, "header");
    assert_eq!(backend_rate_limit[0].key_header_name, "x-client");
    assert_eq!(
        backend_rate_limit[0].on_limit, "reject",
        "Queue is mapped to reject because the data plane does not implement queueing"
    );
}
