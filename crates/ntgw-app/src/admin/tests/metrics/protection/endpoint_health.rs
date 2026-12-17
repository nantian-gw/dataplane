#[test]
fn render_metrics_exposes_endpoint_health_runtime_state() {
    let state = test_state(None);
    {
        let s = (**state.snapshot.load()).clone();
        let endpoint = s.backends[0].endpoints[0].clone();
        let selected = SelectedBackend { route_policy: None,
            route_kind: RouteKind::Http,
            route_name: String::new(),
            route_namespace: String::new(),
            rule_index: None,
            route_annotations: Default::default(),
            listener_name: String::new(),
            listener_protocol: String::new(),
            backend: endpoint.clone(),
            backend_name: "default/api:80".to_string(),
            filters: Vec::new(),
            matched_http_path: None,
            timeouts: None,
            retry: None,
            session_persistence: None,
            backend_tls: None,
            security_policy: None,
        };

        for _ in 0..PASSIVE_EJECTION_CONSECUTIVE_FAILURES {
            s.record_endpoint_failure(&selected);
        }
        s.record_endpoint_active_probe_failure(selected.backend_name.as_str(), &endpoint, 1);
        state.snapshot.store(Arc::new(s));
    }

    let metrics = render_metrics(&state);

    assert!(metrics.contains("nantian_gateway_dataplane_endpoint_runtime_tracked_current 1"));
    assert!(metrics.contains("nantian_gateway_dataplane_endpoint_passive_ejected_current 1"));
    assert!(metrics.contains("nantian_gateway_dataplane_endpoint_active_unhealthy_current 1"));
}

#[test]
fn render_metrics_exposes_endpoint_recovery_latency_histogram() {
    let state = test_state(None);
    {
        let s = (**state.snapshot.load()).clone();
        let endpoint = s.backends[0].endpoints[0].clone();
        let selected = SelectedBackend { route_policy: None,
            route_kind: RouteKind::Http,
            route_name: String::new(),
            route_namespace: String::new(),
            rule_index: None,
            route_annotations: Default::default(),
            listener_name: String::new(),
            listener_protocol: String::new(),
            backend: endpoint.clone(),
            backend_name: "default/api:80".to_string(),
            filters: Vec::new(),
            matched_http_path: None,
            timeouts: None,
            retry: None,
            session_persistence: None,
            backend_tls: None,
            security_policy: None,
        };

        for _ in 0..PASSIVE_EJECTION_CONSECUTIVE_FAILURES {
            s.record_endpoint_failure(&selected);
        }
        s.record_endpoint_success(&selected);
        state.snapshot.store(Arc::new(s));
    }

    let metrics = render_metrics(&state);

    assert!(
        metrics.contains("# TYPE nantian_gateway_dataplane_endpoint_recovery_latency_ms histogram")
    );
    assert!(metrics
        .contains("nantian_gateway_dataplane_endpoint_recovery_latency_ms_bucket{le=\"+Inf\"} 1"));
    assert!(metrics.contains("nantian_gateway_dataplane_endpoint_recovery_latency_ms_count 1"));
}
