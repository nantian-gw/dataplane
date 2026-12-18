fn security_policy_http_snapshot(
    listener_port: u16,
    backend_port: u32,
    listener_policy: Option<ntgw_ir::SecurityPolicyConfig>,
    route_policy: Option<ntgw_ir::SecurityPolicyConfig>,
    backend_policy: Option<ntgw_ir::SecurityPolicyConfig>,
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
            security_policy: listener_policy,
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
                ..HttpRule::default()
            }],
            security_policy: route_policy,
            ..HttpRoute::default()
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
            security_policy: backend_policy,
        }],
        ..Snapshot::default()
    }));
    let mut snapshot = (**shared.load()).clone();
    snapshot.rebuild_runtime_indexes();
    shared.store(Arc::new(snapshot));
    shared
}

async fn start_security_policy_gateway(
    snapshot: &ntgw_ir::SharedSnapshot,
) -> (u16, super::ActiveServer) {
    let runtime = RuntimeOptions {
        enable_ipv6: false,
        ..RuntimeOptions::default()
    };
    let plan = build_listener_plan(&snapshot.load(), &runtime, None).expect("plan");
    let server = start_server(
        plan,
        snapshot.clone(),
        runtime,
        AccessLogOptions {
            enabled: false,
            ..AccessLogOptions::default()
        },
        SessionPersistenceOptions::build(None, None).expect("session options"),
        SharedTrafficStats::shared(),
    )
    .expect("start server");
    let port = snapshot.load().listeners[0].port as u16;
    (port, server)
}

async fn assert_backend_not_contacted(backend_listener: TcpListener) {
    match timeout(
        Duration::from_millis(200),
        backend_listener.accept(),
    )
    .await
    {
        Ok(Ok(_)) => panic!("security-policy-denied request reached the backend"),
        Ok(Err(err)) => panic!("backend accept failed: {err}"),
        Err(_) => {}
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backend_ip_deny_security_policy_rejects_fast_path_eligible_request() {
    install_rustls_provider();
    let backend_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("backend bind");
    let backend_port = backend_listener
        .local_addr()
        .expect("backend addr")
        .port();
    let gateway_port = free_tcp_port();
    let snapshot = security_policy_http_snapshot(
        gateway_port,
        backend_port as u32,
        None,
        None,
        Some(ntgw_ir::SecurityPolicyConfig {
            ip: Some(ntgw_ir::SecurityIpConfig {
                allow_cidrs: Vec::new(),
                deny_cidrs: vec!["127.0.0.0/8".to_string()],
            }),
            ..ntgw_ir::SecurityPolicyConfig::default()
        }),
    );
    let (gateway_port, server) = start_security_policy_gateway(&snapshot).await;
    wait_for_listener(gateway_port).await;

    let mut client = TcpStream::connect(("127.0.0.1", gateway_port))
        .await
        .expect("connect gateway");
    client
        .write_all(
            b"GET /protected HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("write request");
    let response = read_http_response(&mut client).await.expect("response");
    assert!(
        response.starts_with("HTTP/1.1 403"),
        "expected 403, got: {response}"
    );
    stop_server(server);
    assert_backend_not_contacted(backend_listener).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backend_basic_auth_security_policy_rejects_fast_path_eligible_request() {
    install_rustls_provider();
    let backend_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("backend bind");
    let backend_port = backend_listener
        .local_addr()
        .expect("backend addr")
        .port();
    let gateway_port = free_tcp_port();
    let snapshot = security_policy_http_snapshot(
        gateway_port,
        backend_port as u32,
        None,
        None,
        Some(ntgw_ir::SecurityPolicyConfig {
            authn: Some(ntgw_ir::SecurityAuthNConfig {
                basic_auth: Some(ntgw_ir::BasicAuthConfig {
                    htpasswd_ref: "default/users".to_string(),
                    bcrypt: true,
                    realm: "Restricted".to_string(),
                }),
                ..ntgw_ir::SecurityAuthNConfig::default()
            }),
            ..ntgw_ir::SecurityPolicyConfig::default()
        }),
    );
    let (gateway_port, server) = start_security_policy_gateway(&snapshot).await;
    wait_for_listener(gateway_port).await;

    let mut client = TcpStream::connect(("127.0.0.1", gateway_port))
        .await
        .expect("connect gateway");
    client
        .write_all(
            b"GET /protected HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("write request");
    let response = read_http_response(&mut client).await.expect("response");
    assert!(
        response.starts_with("HTTP/1.1 401"),
        "expected 401, got: {response}"
    );
    assert!(
        response
            .to_ascii_lowercase()
            .contains("www-authenticate: basic realm=\"restricted\"")
    );
    stop_server(server);
    assert_backend_not_contacted(backend_listener).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listener_ip_deny_security_policy_rejects_fast_path_eligible_request() {
    install_rustls_provider();
    let backend_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("backend bind");
    let backend_port = backend_listener
        .local_addr()
        .expect("backend addr")
        .port();
    let gateway_port = free_tcp_port();
    let snapshot = security_policy_http_snapshot(
        gateway_port,
        backend_port as u32,
        Some(ntgw_ir::SecurityPolicyConfig {
            ip: Some(ntgw_ir::SecurityIpConfig {
                allow_cidrs: Vec::new(),
                deny_cidrs: vec!["127.0.0.0/8".to_string()],
            }),
            ..ntgw_ir::SecurityPolicyConfig::default()
        }),
        None,
        None,
    );
    let (gateway_port, server) = start_security_policy_gateway(&snapshot).await;
    wait_for_listener(gateway_port).await;

    let mut client = TcpStream::connect(("127.0.0.1", gateway_port))
        .await
        .expect("connect gateway");
    client
        .write_all(
            b"GET /protected HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("write request");
    let response = read_http_response(&mut client).await.expect("response");
    assert!(
        response.starts_with("HTTP/1.1 403"),
        "expected 403, got: {response}"
    );
    stop_server(server);
    assert_backend_not_contacted(backend_listener).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_basic_auth_security_policy_rejects_fast_path_eligible_request() {
    install_rustls_provider();
    let backend_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("backend bind");
    let backend_port = backend_listener
        .local_addr()
        .expect("backend addr")
        .port();
    let gateway_port = free_tcp_port();
    let snapshot = security_policy_http_snapshot(
        gateway_port,
        backend_port as u32,
        None,
        Some(ntgw_ir::SecurityPolicyConfig {
            authn: Some(ntgw_ir::SecurityAuthNConfig {
                basic_auth: Some(ntgw_ir::BasicAuthConfig {
                    htpasswd_ref: "default/users".to_string(),
                    bcrypt: true,
                    realm: "Restricted".to_string(),
                }),
                ..ntgw_ir::SecurityAuthNConfig::default()
            }),
            ..ntgw_ir::SecurityPolicyConfig::default()
        }),
        None,
    );
    let (gateway_port, server) = start_security_policy_gateway(&snapshot).await;
    wait_for_listener(gateway_port).await;

    let mut client = TcpStream::connect(("127.0.0.1", gateway_port))
        .await
        .expect("connect gateway");
    client
        .write_all(
            b"GET /protected HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("write request");
    let response = read_http_response(&mut client).await.expect("response");
    assert!(
        response.starts_with("HTTP/1.1 401"),
        "expected 401, got: {response}"
    );
    assert!(
        response
            .to_ascii_lowercase()
            .contains("www-authenticate: basic realm=\"restricted\"")
    );
    stop_server(server);
    assert_backend_not_contacted(backend_listener).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listener_ip_deny_security_policy_rejects_unmatched_request() {
    install_rustls_provider();
    let backend_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("backend bind");
    let backend_port = backend_listener
        .local_addr()
        .expect("backend addr")
        .port();
    let gateway_port = free_tcp_port();
    let snapshot = security_policy_http_snapshot(
        gateway_port,
        backend_port as u32,
        Some(ntgw_ir::SecurityPolicyConfig {
            ip: Some(ntgw_ir::SecurityIpConfig {
                allow_cidrs: Vec::new(),
                deny_cidrs: vec!["127.0.0.0/8".to_string()],
            }),
            ..ntgw_ir::SecurityPolicyConfig::default()
        }),
        None,
        None,
    );
    let (gateway_port, server) = start_security_policy_gateway(&snapshot).await;
    wait_for_listener(gateway_port).await;

    let mut client = TcpStream::connect(("127.0.0.1", gateway_port))
        .await
        .expect("connect gateway");
    client
        .write_all(
            b"GET /unmatched HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("write request");
    let response = read_http_response(&mut client).await.expect("response");
    assert!(
        response.starts_with("HTTP/1.1 403"),
        "expected 403 for unmatched request, got: {response}"
    );
    stop_server(server);
    assert_backend_not_contacted(backend_listener).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_rate_limit_security_policy_isolates_header_keys() {
    install_rustls_provider();
    let backend_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("backend bind");
    let backend_port = backend_listener
        .local_addr()
        .expect("backend addr")
        .port();
    let gateway_port = free_tcp_port();
    let snapshot = security_policy_http_snapshot(
        gateway_port,
        backend_port as u32,
        None,
        Some(ntgw_ir::SecurityPolicyConfig {
            rate_limit: vec![ntgw_ir::RateLimitRule {
                scope: "route".to_string(),
                requests_per_second: 1,
                burst: 1,
                key_type: "header".to_string(),
                on_limit: "reject".to_string(),
                key_header_name: "x-api-key".to_string(),
            }],
            ..ntgw_ir::SecurityPolicyConfig::default()
        }),
        None,
    );
    let backend = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = timeout(Duration::from_secs(2), backend_listener.accept())
                .await
                .expect("backend accept timeout")
                .expect("backend accept");
            let _ = read_http_headers(&mut stream).await.expect("backend request");
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                )
                .await
                .expect("backend response");
        }
    });
    let (gateway_port, server) = start_security_policy_gateway(&snapshot).await;
    wait_for_listener(gateway_port).await;

    let mut first = TcpStream::connect(("127.0.0.1", gateway_port))
        .await
        .expect("connect gateway");
    first
        .write_all(
            b"GET /protected HTTP/1.1\r\nHost: localhost\r\nX-Api-Key: client-a\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("write request");
    let response = read_http_response(&mut first).await.expect("response");
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");

    let mut limited = TcpStream::connect(("127.0.0.1", gateway_port))
        .await
        .expect("connect gateway");
    limited
        .write_all(
            b"GET /protected HTTP/1.1\r\nHost: localhost\r\nX-Api-Key: client-a\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("write request");
    let response = read_http_response(&mut limited).await.expect("response");
    assert!(
        response.starts_with("HTTP/1.1 429"),
        "expected 429 for second client-a request, got: {response}"
    );

    let mut other = TcpStream::connect(("127.0.0.1", gateway_port))
        .await
        .expect("connect gateway");
    other
        .write_all(
            b"GET /protected HTTP/1.1\r\nHost: localhost\r\nX-Api-Key: client-b\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("write request");
    let response = read_http_response(&mut other).await.expect("response");
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "different key must have an independent bucket: {response}"
    );
    stop_server(server);
    backend.await.expect("backend task");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_less_listener_ip_deny_security_policy_rejects_request() {
    install_rustls_provider();
    let backend_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("backend bind");
    let backend_port = backend_listener
        .local_addr()
        .expect("backend addr")
        .port();
    let gateway_port = free_tcp_port();
    let shared = Snapshot::shared();
    shared.store(Arc::new(Snapshot {
        listeners: vec![Listener {
            name: "default/gw/http".to_string(),
            address: "127.0.0.1".to_string(),
            addresses: vec!["127.0.0.1".to_string()],
            port: gateway_port as u32,
            protocol: "LISTENER_PROTOCOL_HTTP".to_string(),
            attached_routes: Vec::new(),
            security_policy: Some(ntgw_ir::SecurityPolicyConfig {
                ip: Some(ntgw_ir::SecurityIpConfig {
                    allow_cidrs: Vec::new(),
                    deny_cidrs: vec!["127.0.0.0/8".to_string()],
                }),
                ..ntgw_ir::SecurityPolicyConfig::default()
            }),
            ..Listener::default()
        }],
        http_routes: Vec::new(),
        backends: vec![BackendCluster {
            ai_service: None,
            token_policy: None,
            name: format!("backend:{backend_port}"),
            namespace: "default".to_string(),
            protocol: "HTTP".to_string(),
            endpoints: vec![BackendEndpoint {
                address: "127.0.0.1".to_string(),
                port: backend_port as u32,
                healthy: true,
            }],
            wasm_plugin: None,
            circuit_breaker: None,
            security_policy: None,
        }],
        ..Snapshot::default()
    }));
    let mut snapshot = (**shared.load()).clone();
    snapshot.rebuild_runtime_indexes();
    shared.store(Arc::new(snapshot));

    let (gateway_port, server) = start_security_policy_gateway(&shared).await;
    wait_for_listener(gateway_port).await;

    let mut client = TcpStream::connect(("127.0.0.1", gateway_port))
        .await
        .expect("connect gateway");
    client
        .write_all(b"GET /any HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write request");
    let response = read_http_response(&mut client).await.expect("response");
    assert!(
        response.starts_with("HTTP/1.1 403"),
        "expected 403 for route-less request, got: {response}"
    );
    stop_server(server);
    assert_backend_not_contacted(backend_listener).await;
}
