use crate::{
    GrpcPath, GrpcRule, HostnameRouteIndex, HttpBackendResolution, HttpRule, Listener,
    MatchedHttpPath, PersistentSessionTarget, RequestMeta, RouteKind, SelectedBackend,
    SelectedHttpRoute, SessionPersistence, Snapshot, default_http_path_match,
    has_non_backend_http_filter, hostname_matches, is_grpc_request, matches_grpc_rule,
    matches_http_rule, mesh, normalize_host_ref, normalize_http_path_match, parse_grpc_path,
};

mod candidates;
mod scoring;
mod selection;

use self::candidates::{
    ListenerKind, MatchedListener, matched_listeners, route_listener_match,
    visit_grpc_route_candidates, visit_http_route_candidates,
};
use self::scoring::{
    GrpcCandidateScore, HostnameScore, HttpCandidateScore, best_grpc_rule_match,
    best_hostname_score, best_http_rule_match, listener_hostname_score,
};

pub(super) fn select_http_route(
    snapshot: &Snapshot,
    request: &RequestMeta,
    session_resolver: &impl Fn(&SessionPersistence) -> Option<PersistentSessionTarget>,
) -> Option<SelectedHttpRoute> {
    selection::select_http_route(snapshot, request, session_resolver)
}

pub(super) fn select_grpc_backend(
    snapshot: &Snapshot,
    request: &RequestMeta,
    session_resolver: &impl Fn(&SessionPersistence) -> Option<PersistentSessionTarget>,
) -> Option<SelectedBackend> {
    selection::select_grpc_backend(snapshot, request, session_resolver)
}

pub(super) fn has_service_frontend_http_route_candidate(
    snapshot: &Snapshot,
    request: &RequestMeta,
) -> bool {
    candidates::has_service_frontend_http_route_candidate(snapshot, request)
}

pub(super) fn has_service_frontend_grpc_route_candidate(
    snapshot: &Snapshot,
    request: &RequestMeta,
) -> bool {
    candidates::has_service_frontend_grpc_route_candidate(snapshot, request)
}

pub(super) fn matches_service_frontend_http_listener(
    snapshot: &Snapshot,
    request: &RequestMeta,
) -> bool {
    candidates::matches_service_frontend_http_listener(snapshot, request)
}

pub(super) fn matches_service_frontend_grpc_listener(
    snapshot: &Snapshot,
    request: &RequestMeta,
) -> bool {
    candidates::matches_service_frontend_grpc_listener(snapshot, request)
}

pub(super) fn https_request_is_misdirected(
    snapshot: &Snapshot,
    request: &RequestMeta,
    server_name: Option<&str>,
) -> bool {
    candidates::https_request_is_misdirected(snapshot, request, server_name)
}

pub(crate) fn is_http_listener(protocol: &str) -> bool {
    candidates::is_http_listener(protocol)
}

pub(crate) fn is_grpc_listener(protocol: &str) -> bool {
    candidates::is_grpc_listener(protocol)
}

pub(super) fn listener_security_policy_for_request(
    snapshot: &Snapshot,
    request: &RequestMeta,
) -> Option<(String, String, crate::SecurityPolicyConfig)> {
    let kind = if is_grpc_request(request) {
        ListenerKind::Grpc
    } else {
        ListenerKind::Http
    };
    let matched = matched_listeners(snapshot, request.host.as_deref(), request.port, kind);
    matched.listeners.into_iter().find_map(|item| {
        let policy =
            selection::resolve_security_policy(None, item.listener.security_policy.as_ref(), None)?;
        Some((
            item.listener.name.clone(),
            item.listener.protocol.clone(),
            policy,
        ))
    })
}

pub(super) fn route_less_fallback_security_policy(
    snapshot: &Snapshot,
    request: &RequestMeta,
    backend_policy: Option<&crate::SecurityPolicyConfig>,
) -> Option<(String, String, crate::SecurityPolicyConfig)> {
    let kind = if is_grpc_request(request) {
        ListenerKind::Grpc
    } else {
        ListenerKind::Http
    };
    let matched = matched_listeners(snapshot, request.host.as_deref(), request.port, kind);
    for item in matched.listeners {
        if item.listener.security_policy.is_none() && backend_policy.is_none() {
            continue;
        }
        if let Some(policy) = selection::resolve_security_policy(
            None,
            item.listener.security_policy.as_ref(),
            backend_policy,
        ) {
            return Some((
                item.listener.name.clone(),
                item.listener.protocol.clone(),
                policy,
            ));
        }
    }
    backend_policy.map(|policy| (String::new(), String::new(), policy.clone()))
}

pub(super) fn resolve_security_policy_for_listener(
    listener: Option<&crate::SecurityPolicyConfig>,
    backend: Option<&crate::SecurityPolicyConfig>,
) -> Option<crate::SecurityPolicyConfig> {
    selection::resolve_security_policy(None, listener, backend)
}
