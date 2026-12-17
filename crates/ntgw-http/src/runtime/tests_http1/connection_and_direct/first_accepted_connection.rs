#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pingora_http_listener_serves_first_accepted_connection_under_tokio_1_54() {
    install_rustls_provider();
    let gateway_port = free_tcp_port();
    let snapshot = direct_response_snapshot(gateway_port, "/direct");
    let runtime = RuntimeOptions {
        enable_ipv6: false,
        ..RuntimeOptions::default()
    };
    let plan = build_listener_plan(&snapshot.load(), &runtime, None).expect("plan");
    let server = start_server(
        plan,
        snapshot.clone(),
        runtime,
        AccessLogOptions::default(),
        SessionPersistenceOptions::build(None, None).expect("session options"),
        SharedTrafficStats::shared(),
    )
    .expect("start server");

    wait_for_listener(gateway_port).await;

    let result = async {
        let mut client = TcpStream::connect(("127.0.0.1", gateway_port)).await?;
        client
            .write_all(
                b"GET /direct HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n",
            )
            .await?;
        let response = read_http_response(&mut client).await?;
        assert!(response.starts_with("HTTP/1.1 202"));
        assert!(response.ends_with("\r\n\r\ndirect response"));
        Ok::<(), anyhow::Error>(())
    }
    .await;

    stop_server(server);
    result.expect("first accepted connection is served");
}
