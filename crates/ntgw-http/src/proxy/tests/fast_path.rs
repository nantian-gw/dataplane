use std::{collections::BTreeMap, sync::Arc};

use crate::proxy::UpstreamTuningOptions;
use crate::proxy::fast_path_request_features_are_safe;
use ntgw_ir::{
    BackendCluster, BackendEndpoint, BackendRef, CompiledSelectedHttpBackend, HttpMatch, HttpRoute,
    HttpRule, Listener, RouteKind, SelectedBackendRuntimeIds, Snapshot,
};
use pingora::http::RequestHeader;

use super::super::selection::SelectedBackendConfigCache;
use super::super::{
    RequestContext, SelectedBackendConfig, UpstreamPeerAddress, access_log_route_annotations,
    build_upstream_peer_for_fast_path, cache_fast_selected_backend_state,
    fast_path_request_from_header, prepare_initial_request_state,
};

#[test]
fn fast_path_request_from_header_borrows_routing_fields_without_materializing_headers() {
    let mut request = RequestHeader::build("GET", b"/orders?id=123", None).expect("request header");
    request.insert_header("host", "example.com").expect("host");

    let view = fast_path_request_from_header(&request, 80);

    assert_eq!(view.host, Some("example.com"));
    assert_eq!(view.port, 80);
    assert_eq!(view.path, "/orders");
    assert_eq!(view.method, "GET");
    assert!(!view.is_grpc);
}

#[test]
fn fast_path_request_from_header_detects_grpc_content_type() {
    let mut request =
        RequestHeader::build("POST", b"/pkg.Service/Call", None).expect("request header");
    request
        .insert_header("content-type", "application/grpc")
        .expect("content-type");

    let view = fast_path_request_from_header(&request, 80);

    assert!(view.is_grpc);
}

#[test]
fn fast_path_is_allowed_with_request_tracing_without_materialization_requirements() {
    assert!(fast_path_request_features_are_safe(false, false, false));
    assert!(fast_path_request_features_are_safe(true, false, false));
    assert!(!fast_path_request_features_are_safe(false, true, false));
    assert!(!fast_path_request_features_are_safe(false, false, true));
}

#[test]
fn initial_request_state_carries_fast_path_selection_from_current_snapshot() {
    let mut snapshot = sample_fast_path_snapshot();
    snapshot.rebuild_runtime_indexes();
    let cache = SelectedBackendConfigCache;
    let mut request = RequestHeader::build("GET", b"/orders?id=123", None).expect("request header");
    request.insert_header("host", "example.com").expect("host");
    request
        .insert_header("content-length", "123")
        .expect("content-length");
    let mut ctx = RequestContext::default();

    let state = prepare_initial_request_state(
        &snapshot, &cache, &mut ctx, &request, 80, None, None, false, false, 0, 0,
    )
    .expect("initial request state");

    assert_eq!(ctx.method, "GET");
    assert_eq!(ctx.declared_request_body_bytes, 0);
    assert_eq!(state.request_header_bytes, 0);
    assert!(!state.misdirected_request);
    assert!(state.request_source_ip.is_none());
    let selected = state
        .fast_path_selected
        .as_ref()
        .map(|selected| selected.selected.backend_name.as_ref());
    assert_eq!(selected, Some("default/orders:8080"));
}

#[test]
fn initial_request_state_keeps_fast_path_selection_when_access_log_is_enabled() {
    let mut snapshot = sample_fast_path_snapshot();
    snapshot.rebuild_runtime_indexes();
    let cache = SelectedBackendConfigCache;
    let mut request = RequestHeader::build("GET", b"/orders?id=123", None).expect("request header");
    request.insert_header("host", "example.com").expect("host");
    let mut ctx = RequestContext::default();

    let state = prepare_initial_request_state(
        &snapshot,
        &cache,
        &mut ctx,
        &request,
        80,
        Some("192.0.2.10".to_string()),
        None,
        false,
        true,
        0,
        0,
    )
    .expect("initial request state");

    assert!(state.fast_path_selected.is_some());
    assert_eq!(ctx.client_ip, "192.0.2.10");
    assert_eq!(ctx.host, "example.com");
    assert_eq!(ctx.path, "/orders");
    assert!(ctx.request_id.is_empty());
    assert_eq!(ctx.snapshot_version, "snapshot-1");
}

#[test]
fn initial_request_state_keeps_fast_path_selection_when_request_tracing_is_enabled() {
    let mut snapshot = sample_fast_path_snapshot();
    snapshot.rebuild_runtime_indexes();
    let cache = SelectedBackendConfigCache;
    let mut request = RequestHeader::build("GET", b"/orders?id=123", None).expect("request header");
    request.insert_header("host", "example.com").expect("host");
    request
        .insert_header(
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        )
        .expect("traceparent");
    let mut ctx = RequestContext::default();

    let state = prepare_initial_request_state(
        &snapshot,
        &cache,
        &mut ctx,
        &request,
        80,
        Some("192.0.2.10".to_string()),
        None,
        true,
        false,
        0,
        0,
    )
    .expect("initial request state");

    assert!(state.fast_path_selected.is_some());
    assert!(ctx.request_span.is_some());
    assert_eq!(ctx.client_ip, "192.0.2.10");
    assert_eq!(ctx.host, "example.com");
    assert_eq!(ctx.path, "/orders");
    assert_eq!(ctx.snapshot_version, "snapshot-1");
}

#[test]
fn initial_request_state_skips_snapshot_version_when_unobserved() {
    let mut snapshot = sample_fast_path_snapshot();
    snapshot.rebuild_runtime_indexes();
    let cache = SelectedBackendConfigCache;
    let mut request = RequestHeader::build("GET", b"/orders", None).expect("request header");
    request.insert_header("host", "example.com").expect("host");
    let mut ctx = RequestContext::default();

    let state = prepare_initial_request_state(
        &snapshot, &cache, &mut ctx, &request, 80, None, None, false, false, 0, 0,
    )
    .expect("initial request state");

    assert!(state.fast_path_selected.is_some());
    assert!(ctx.snapshot_version.is_empty());
}

#[test]
fn cache_fast_selected_backend_state_fills_context_without_full_selected_backend() {
    let selected = CompiledSelectedHttpBackend {
        route_kind: RouteKind::Http,
        route_name: "orders".into(),
        route_namespace: "default".into(),
        rule_index: Some(0),
        route_annotations: Default::default(),
        listener_name: "default/gw/http".into(),
        listener_protocol: "HTTP".into(),
        backend: BackendEndpoint {
            address: "10.0.0.10".to_string(),
            port: 8080,
            healthy: true,
        }
        .into(),
        backend_name: "default/orders:8080".into(),
        matched_http_path: ntgw_ir::MatchedHttpPath {
            path: "/".to_string(),
            path_type: "PathPrefix".to_string(),
        }
        .into(),
        runtime_ids: SelectedBackendRuntimeIds::default(),
    };
    let mut ctx = RequestContext::default();

    cache_fast_selected_backend_state(&mut ctx, selected, true);

    assert_eq!(ctx.route_kind, "Http");
    assert_eq!(ctx.route_name, "orders");
    assert_eq!(ctx.route_namespace, "default");
    assert_eq!(ctx.listener_name, "default/gw/http");
    assert_eq!(ctx.listener_protocol, "HTTP");
    assert_eq!(ctx.backend, "default/orders:8080");
    assert!(ctx.selected_backend.is_none());
    assert!(ctx.fast_selected_backend.is_some());
}

#[test]
fn cache_fast_selected_backend_state_keeps_route_annotations_for_access_log() {
    let selected = CompiledSelectedHttpBackend {
        route_kind: RouteKind::Http,
        route_name: "orders".into(),
        route_namespace: "default".into(),
        rule_index: Some(0),
        route_annotations: Arc::new(BTreeMap::from([(
            "gateway.nantian.dev/access-log-mode".to_string(),
            "text".to_string(),
        )])),
        listener_name: "default/gw/http".into(),
        listener_protocol: "HTTP".into(),
        backend: BackendEndpoint {
            address: "10.0.0.10".to_string(),
            port: 8080,
            healthy: true,
        }
        .into(),
        backend_name: "default/orders:8080".into(),
        matched_http_path: ntgw_ir::MatchedHttpPath::default().into(),
        runtime_ids: SelectedBackendRuntimeIds::default(),
    };
    let mut ctx = RequestContext {
        route_annotations: BTreeMap::from([("stale".to_string(), "1".to_string())]),
        ..RequestContext::default()
    };

    cache_fast_selected_backend_state(&mut ctx, selected, true);

    let annotations = access_log_route_annotations(&ctx);
    assert_eq!(
        annotations
            .get("gateway.nantian.dev/access-log-mode")
            .map(String::as_str),
        Some("text")
    );
    assert!(!annotations.contains_key("stale"));
}

#[test]
fn cache_fast_selected_backend_state_can_skip_context_display_strings() {
    let selected = CompiledSelectedHttpBackend {
        route_kind: RouteKind::Http,
        route_name: "orders".into(),
        route_namespace: "default".into(),
        rule_index: Some(0),
        route_annotations: Default::default(),
        listener_name: "default/gw/http".into(),
        listener_protocol: "HTTP".into(),
        backend: BackendEndpoint {
            address: "10.0.0.10".to_string(),
            port: 8080,
            healthy: true,
        }
        .into(),
        backend_name: "default/orders:8080".into(),
        matched_http_path: ntgw_ir::MatchedHttpPath::default().into(),
        runtime_ids: SelectedBackendRuntimeIds::default(),
    };
    let mut ctx = RequestContext::default();

    cache_fast_selected_backend_state(&mut ctx, selected, false);

    assert!(ctx.route_kind.is_empty());
    assert!(ctx.route_name.is_empty());
    assert!(ctx.route_namespace.is_empty());
    assert!(ctx.listener_name.is_empty());
    assert!(ctx.listener_protocol.is_empty());
    assert!(ctx.backend.is_empty());
    assert!(ctx.selected_backend.is_none());
    assert!(ctx.fast_selected_backend.is_some());
}

#[test]
fn fast_path_state_builds_upstream_peer_from_cached_config() {
    let selected = CompiledSelectedHttpBackend {
        route_kind: RouteKind::Http,
        route_name: "orders".into(),
        route_namespace: "default".into(),
        rule_index: Some(0),
        route_annotations: Default::default(),
        listener_name: "default/gw/http".into(),
        listener_protocol: "HTTP".into(),
        backend: BackendEndpoint {
            address: "10.0.0.10".to_string(),
            port: 8080,
            healthy: true,
        }
        .into(),
        backend_name: "default/orders:8080".into(),
        matched_http_path: ntgw_ir::MatchedHttpPath::default().into(),
        runtime_ids: SelectedBackendRuntimeIds::default(),
    };
    let config = sample_fast_selected_backend_config("10.0.0.10", 8080);

    let peer = build_upstream_peer_for_fast_path(
        &selected,
        &config,
        None,
        &UpstreamTuningOptions::default(),
    )
    .expect("fast path upstream peer");

    assert_eq!(peer.options.connection_timeout, config.connect_timeout);
    assert_eq!(peer.options.read_timeout, config.request_timeout);
}

fn sample_fast_selected_backend_config(address: &str, port: u16) -> SelectedBackendConfig {
    let selected_backend = ntgw_ir::SelectedBackend {
        route_policy: None,
        route_kind: RouteKind::Http,
        route_name: "orders".into(),
        route_namespace: "default".into(),
        rule_index: Some(0),
        route_annotations: Default::default(),
        listener_name: "default/gw/http".into(),
        listener_protocol: "HTTP".into(),
        backend: BackendEndpoint {
            address: address.to_string(),
            port: u32::from(port),
            healthy: true,
        },
        backend_name: "default/orders:8080".into(),
        filters: Vec::new(),
        matched_http_path: None,
        timeouts: None,
        retry: None,
        session_persistence: None,
        backend_tls: None,
        security_policy: None,
    };
    let snapshot = ntgw_ir::Snapshot::default();

    SelectedBackendConfig {
        runtime: snapshot.endpoint_runtime_handle(&selected_backend),
        runtime_ids: SelectedBackendRuntimeIds::default(),
        peer_address: UpstreamPeerAddress::from_backend_address(address),
        peer_port: port,
        tls_enabled: false,
        sni: String::new(),
        use_http2: false,
        connect_timeout: Some(std::time::Duration::from_millis(500)),
        request_timeout: Some(std::time::Duration::from_secs(2)),
        backend_tls_validation: None,
        client_cert_key: None,
        traffic_topology: ntgw_observability::TrafficTopology::from_parts(
            "default/gw/http",
            "Http",
            "default",
            "orders",
            "default/orders:8080",
        ),
    }
}

fn sample_fast_path_snapshot() -> Snapshot {
    Snapshot {
        id: "snapshot-1".to_string(),
        listeners: vec![Listener {
            name: "default/gw/http".to_string(),
            port: 80,
            protocol: "HTTP".to_string(),
            attached_routes: vec!["default/orders".to_string()],
            ..Listener::default()
        }],
        http_routes: vec![HttpRoute {
            name: "orders".to_string(),
            namespace: "default".to_string(),
            hostnames: vec!["example.com".to_string()],
            rules: vec![HttpRule {
                matches: vec![HttpMatch {
                    path: "/orders".to_string(),
                    path_type: "PathPrefix".to_string(),
                    method: "GET".to_string(),
                    ..HttpMatch::default()
                }],
                backend_refs: vec![BackendRef {
                    namespace: "default".to_string(),
                    name: "orders".to_string(),
                    port: 8080,
                    weight: 1,
                    ..BackendRef::default()
                }],
                ..HttpRule::default()
            }],
            ..HttpRoute::default()
        }],
        backends: vec![BackendCluster {
            ai_service: None,
            token_policy: None,
            namespace: "default".to_string(),
            name: "orders:8080".to_string(),
            protocol: "HTTP".to_string(),
            endpoints: vec![BackendEndpoint {
                address: "10.0.0.10".to_string(),
                port: 8080,
                healthy: true,
            }],
            wasm_plugin: None,

            circuit_breaker: None,
            security_policy: None,
        }],
        ..Snapshot::default()
    }
}
