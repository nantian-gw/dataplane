fn basic_auth_security_policy_snapshot(
    listener_port: u16,
    backend_port: u32,
    htpasswd: Option<&str>,
) -> ntgw_ir::SharedSnapshot {
    let shared = Snapshot::shared();
    shared.store(Arc::new(Snapshot {
        listeners: vec![Listener {
            name: "default/gw/http".to_string(),
            address: "127.0.0.1".to_string(),
            addresses: vec!["127.0.0.1".to_string()],
            port: listener_port as u32,
            protocol: "LISTENER_PROTOCOL_HTTP".to_string(),
            attached_routes: vec!["default/route".to_string()],
            ..Listener::default()
        }],
        http_routes: vec![HttpRoute {
            name: "route".to_string(),
            namespace: "default".to_string(),
            hostnames: Vec::new(),
            parent_refs: vec![ParentRef {
                namespace: "default".to_string(),
                name: "gw".to_string(),
                section_name: String::new(),
                port: listener_port as u32,
                ..ParentRef::default()
            }],
            rules: vec![HttpRule {
                name: String::new(),
                matches: vec![HttpMatch {
                    path: "/protected".to_string(),
                    path_type: "Exact".to_string(),
                    ..HttpMatch::default()
                }],
                backend_refs: vec![BackendRef {
                    namespace: "default".to_string(),
                    name: "backend".to_string(),
                    port: backend_port,
                    ..BackendRef::default()
                }],
                // Non-fast-path routes run security policy filters.
                timeouts: Some(ntgw_ir::RouteTimeouts::default()),
                ..HttpRule::default()
            }],
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
        }],
        backends: vec![BackendCluster {
            ai_service: None,
            token_policy: None,
            name: format!("backend:{backend_port}"),
            namespace: "default".to_string(),
            protocol: "HTTP".to_string(),
            endpoints: vec![BackendEndpoint {
                address: "127.0.0.1".to_string(),
                port: backend_port,
                healthy: true,
            }],
            wasm_plugin: None,
            circuit_breaker: None,
            security_policy: Some(ntgw_ir::SecurityPolicyConfig {
                authn: Some(ntgw_ir::SecurityAuthNConfig {
                    basic_auth: Some(ntgw_ir::BasicAuthConfig {
                        htpasswd_ref: "users".to_string(),
                        bcrypt: true,
                        realm: "Restricted".to_string(),
                    }),
                    ..ntgw_ir::SecurityAuthNConfig::default()
                }),
                ..ntgw_ir::SecurityPolicyConfig::default()
            }),
        }],
        secrets: htpasswd
            .map(|content| {
                vec![SecretMaterial {
                    namespace: "default".to_string(),
                    name: "users".to_string(),
                    htpasswd: content.to_string(),
                    ..SecretMaterial::default()
                }]
            })
            .unwrap_or_default(),
        ..Snapshot::default()
    }));
    let mut snapshot = (**shared.load()).clone();
    snapshot.rebuild_runtime_indexes();
    shared.store(Arc::new(snapshot));
    shared
}

async fn protected_security_policy_response(
    htpasswd: Option<&str>,
    authorization: Option<&str>,
) -> String {
    install_rustls_provider();
    let _backend_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("backend bind");
    let backend_port = _backend_listener.local_addr().expect("backend addr").port();
    let gateway_port = free_tcp_port();
    let snapshot =
        basic_auth_security_policy_snapshot(gateway_port, backend_port as u32, htpasswd);
    let runtime = RuntimeOptions {
        enable_ipv6: false,
        ..RuntimeOptions::default()
    };
    let plan = build_listener_plan(&snapshot.load(), &runtime, None).expect("plan");
    let server = start_server(
        plan,
        snapshot,
        runtime,
        AccessLogOptions {
            enabled: false,
            ..AccessLogOptions::default()
        },
        SessionPersistenceOptions::build(None, None).expect("session options"),
        SharedTrafficStats::shared(),
    )
    .expect("start server");
    wait_for_listener(gateway_port).await;

    let result = async {
        let mut client = TcpStream::connect(("127.0.0.1", gateway_port)).await?;
        let request = match authorization {
            Some(value) => format!(
                "GET /protected HTTP/1.1\r\nHost: localhost\r\nAuthorization: {value}\r\nConnection: close\r\n\r\n"
            ),
            None => "GET /protected HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
                .to_string(),
        };
        client.write_all(request.as_bytes()).await?;
        read_http_response(&mut client).await
    }
    .await;
    stop_server(server);
    result.expect("response")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn basic_auth_without_credentials_returns_401_when_secret_present() {
    let response = protected_security_policy_response(Some("alice:$2b$12$hash"), None).await;
    assert!(
        response.starts_with("HTTP/1.1 401"),
        "expected 401 auth challenge, got: {response}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_htpasswd_secret_fails_closed_with_503() {
    let response =
        protected_security_policy_response(None, Some("Basic YWxpY2U6cGFzcw==")).await;
    assert!(
        response.starts_with("HTTP/1.1 503"),
        "expected 503 for missing htpasswd secret, got: {response}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_htpasswd_secret_fails_closed_with_503() {
    let response =
        protected_security_policy_response(Some("   "), Some("Basic YWxpY2U6cGFzcw==")).await;
    assert!(
        response.starts_with("HTTP/1.1 503"),
        "expected 503 for empty htpasswd secret, got: {response}"
    );
}
