mod basic_auth;
mod cache;
mod cors;
mod helpers;
mod ip_filter;
mod jwt;
mod oidc;
mod redirect;
pub(crate) use self::helpers::*;

use bytes::Bytes;
use ntgw_ir::SessionPersistence;
use ntgw_wasm::WasmError;
use pingora::prelude::Session;
use std::collections::HashMap;

use super::*;

use crate::extensions::direct_response_filter;
use crate::filters::{
    apply_response_filters, build_cors_preflight_response, ensure_supported_filters,
};
use crate::mirror::{selected_backend_from_subrequest, spawn_request_mirrors};

fn security_route_view_from_selected(selected: &SelectedBackend) -> SelectedHttpRoute {
    SelectedHttpRoute {
        route_name: selected.route_name.clone(),
        route_namespace: selected.route_namespace.clone(),
        rule_index: selected.rule_index,
        route_annotations: selected.route_annotations.clone(),
        listener_name: selected.listener_name.clone(),
        listener_protocol: selected.listener_protocol.clone(),
        filters: selected.filters.clone(),
        matched_http_path: selected.matched_http_path.clone().unwrap_or_else(|| {
            ntgw_ir::MatchedHttpPath {
                path: String::new(),
                path_type: String::new(),
            }
        }),
        backend: Some(selected.backend.clone()),
        backend_name: Some(selected.backend_name.clone()),
        backend_error: None,
        timeouts: selected.timeouts.clone(),
        retry: selected.retry.clone(),
        session_persistence: selected.session_persistence.clone(),
        backend_tls: selected.backend_tls.clone(),
        route_policy: selected.route_policy.clone(),
        security_policy: selected.security_policy.clone(),
    }
}

fn security_route_view_from_policy(
    listener_name: String,
    listener_protocol: String,
    policy: ntgw_ir::SecurityPolicyConfig,
) -> SelectedHttpRoute {
    let filters = ntgw_ir::security_policy_filters(&policy);
    SelectedHttpRoute {
        route_name: String::new(),
        route_namespace: String::new(),
        rule_index: None,
        route_annotations: std::collections::BTreeMap::new(),
        listener_name,
        listener_protocol,
        filters,
        matched_http_path: ntgw_ir::MatchedHttpPath {
            path: String::new(),
            path_type: String::new(),
        },
        backend: None,
        backend_name: None,
        backend_error: None,
        timeouts: None,
        retry: None,
        session_persistence: None,
        backend_tls: None,
        route_policy: None,
        security_policy: Some(policy),
    }
}

async fn handle_security_policy(
    proxy: &GatewayProxy,
    session: &mut Session,
    ctx: &mut RequestContext,
    route: &SelectedHttpRoute,
    filter_request: &ntgw_ir::RequestMeta,
) -> pingora::Result<bool> {
    if !proxy
        .try_rate_limit_security_policy(session, ctx, route)
        .await?
    {
        return Ok(true);
    }
    if ctx.rate_limit_applied {
        proxy.rate_limit.observe_allow();
    }
    if ip_filter::handle_ip_filter(proxy, session, ctx, route).await? {
        return Ok(true);
    }
    if cors::handle_cors_preflight(proxy, session, ctx, route, filter_request).await? {
        return Ok(true);
    }
    if oidc::handle_oidc(proxy, session, ctx, route).await? {
        return Ok(true);
    }
    if basic_auth::handle_basic_auth(proxy, session, ctx, route).await? {
        return Ok(true);
    }
    if jwt::handle_jwt_auth(proxy, session, ctx, route).await? {
        return Ok(true);
    }
    if handle_external_auth(proxy, session, ctx, route, filter_request).await? {
        return Ok(true);
    }
    Ok(false)
}

async fn handle_external_auth(
    proxy: &GatewayProxy,
    session: &mut Session,
    ctx: &mut RequestContext,
    route: &SelectedHttpRoute,
    filter_request: &ntgw_ir::RequestMeta,
) -> pingora::Result<bool> {
    let Some(auth) = external_auth_filter(&route.filters) else {
        return Ok(false);
    };

    let selection = {
        let current = ctx.cached_snapshot(proxy);
        current
            .select_backend_ref(&auth.backend_ref)
            .map(|(endpoint, backend_name)| {
                let protocol = current.backend_protocol(&backend_name);
                let validation = current
                    .backend_policy(&backend_name)
                    .and_then(|policy| policy.tls_validation.as_ref());
                let tls = resolve_external_auth_tls(&backend_name, protocol, validation);
                (endpoint, backend_name, tls)
            })
    };
    let (endpoint, tls) = match selection {
        Some((endpoint, _, Ok(tls))) => (endpoint, tls),
        Some((_, backend_name, Err(error))) => {
            warn!(
                backend = %backend_name,
                error = %error,
                "external auth backend TLS configuration is invalid"
            );
            cache_selected_http_route_context(ctx, &proxy.access_log, route);
            ctx.status = 500;
            assign_ctx_string(&mut ctx.response_flags, "EA");
            record_request_span(ctx);
            session.respond_error(500).await?;
            return Ok(true);
        }
        None => {
            cache_selected_http_route_context(ctx, &proxy.access_log, route);
            ctx.status = 500;
            assign_ctx_string(&mut ctx.response_flags, "EA");
            record_request_span(ctx);
            session.respond_error(500).await?;
            return Ok(true);
        }
    };

    // forwardBody: read downstream body for auth, buffered in Upstream's
    // retry buffer (≤64KB) for upstream replay. Bodies larger than maxSize
    // return 413 without contacting auth or backend.
    let body = if let Some(max_size) = auth.forward_body_max_size.filter(|&s| s > 0) {
        // Enable retry buffering before reading body so bytes are
        // captured into Upstream's buffer for upstream forwarding.
        // (Upstream normally enables this after request_filter.)
        session.as_downstream_mut().enable_retry_buffering();
        let mut full_body = Vec::new();
        loop {
            match session.as_downstream_mut().read_request_body().await {
                Ok(Some(chunk)) => {
                    full_body.extend_from_slice(&chunk);
                    if full_body.len() > max_size as usize {
                        cache_selected_http_route_context(ctx, &proxy.access_log, route);
                        ctx.status = 413;
                        assign_ctx_string(&mut ctx.response_flags, "EA");
                        record_request_span(ctx);
                        session.respond_error(413).await?;
                        return Ok(true);
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    cache_selected_http_route_context(ctx, &proxy.access_log, route);
                    ctx.status = 500;
                    assign_ctx_string(&mut ctx.response_flags, "EA");
                    record_request_span(ctx);
                    return Err(e);
                }
            }
        }
        if full_body.is_empty() {
            None
        } else {
            Some(Bytes::from(full_body))
        }
    } else {
        None
    };
    match run_external_auth(session.req_header(), auth, &endpoint, body.as_ref(), &tls).await {
        Ok(ExternalAuthDecision::Allow(headers)) => {
            ctx.external_auth_response_headers = headers;
        }
        Ok(ExternalAuthDecision::Deny(response, body)) => {
            let mut response = *response;
            cache_selected_http_route_context(ctx, &proxy.access_log, route);
            apply_response_filters(
                &mut response,
                &route.filters,
                Some(&filter_request.method),
                Some(&filter_request.headers),
            )?;
            ctx.status = response.status.as_u16();
            assign_ctx_string(&mut ctx.response_flags, "EA");
            record_request_span(ctx);
            if body.is_empty() {
                write_response_header_with_access_log_capture(
                    session,
                    response,
                    true,
                    ctx,
                    &proxy.access_log,
                    &route.route_annotations,
                )
                .await?;
            } else {
                write_response_header_with_access_log_capture(
                    session,
                    response,
                    false,
                    ctx,
                    &proxy.access_log,
                    &route.route_annotations,
                )
                .await?;
                session.write_response_body(Some(body), true).await?;
            }
            return Ok(true);
        }
        Err(_) => {
            cache_selected_http_route_context(ctx, &proxy.access_log, route);
            ctx.status = 500;
            assign_ctx_string(&mut ctx.response_flags, "EA");
            record_request_span(ctx);
            session.respond_error(500).await?;
            return Ok(true);
        }
    }

    Ok(false)
}

#[tracing::instrument(skip(proxy, session, ctx), fields(
    listener.name = %proxy.listener_name_hint.as_deref().unwrap_or("unknown"),
    http.method = %session.req_header().method,
    http.uri = %session.req_header().uri.path(),
))]
pub(crate) async fn do_request_filter(
    proxy: &GatewayProxy,
    session: &mut Session,
    ctx: &mut RequestContext,
) -> pingora::Result<bool> {
    reset_request_context(ctx, proxy.access_log.enabled);
    let request_has_body = !session.as_downstream_mut().is_body_empty();
    // Access log: capture HTTP version, query string, connection ID
    if proxy.access_log.enabled {
        ctx.http_version = String::from(match session.req_header().version {
            http::Version::HTTP_09 => "HTTP/0.9",
            http::Version::HTTP_10 => "HTTP/1.0",
            http::Version::HTTP_11 => "HTTP/1.1",
            http::Version::HTTP_2 => "HTTP/2.0",
            http::Version::HTTP_3 => "HTTP/3.0",
            _ => "HTTP/?",
        });
        ctx.query_string = session.req_header().uri.query().unwrap_or("").to_string();
        ctx.connection_id = ctx.request_id.clone();
    }
    let request_server_port = proxy
        .listener_port_hint
        .unwrap_or_else(|| server_port(session));
    let request_context_needs_source_ip = proxy.access_log.enabled || proxy.request_tracing_enabled;
    let initial_request_state = {
        let current = ctx.cached_snapshot(proxy);
        let request_source_ip =
            if current.request_materialization.source_ip || request_context_needs_source_ip {
                client_ip(session)
            } else {
                None
            };
        let downstream_tls_server_name = downstream_tls_server_name(session);
        prepare_initial_request_state(
            &current,
            &proxy.selected_backend_config_cache,
            ctx,
            session.req_header(),
            request_server_port,
            request_source_ip,
            downstream_tls_server_name.as_deref(),
            proxy.request_tracing_enabled,
            proxy.access_log.enabled,
            proxy.max_request_body_bytes,
            proxy.max_request_header_bytes,
        )
    }?;
    let request_header_bytes = initial_request_state.request_header_bytes;
    let misdirected_request = initial_request_state.misdirected_request;
    let mut request_source_ip = initial_request_state.request_source_ip;
    let fast_path_selected = initial_request_state.fast_path_selected;
    mark_downstream_max_connection_age_if_needed(session, ctx, proxy.downstream_max_connection_age);
    if misdirected_request {
        ctx.status = 421;
        assign_ctx_string(&mut ctx.response_flags, "MR");
        record_request_span(ctx);
        session.respond_error(421).await?;
        return Ok(true);
    }

    if let Some(selected) = selected_backend_from_subrequest(session) {
        ctx.is_mirror_subrequest = true;
        cache_selected_backend_ref(ctx, selected, proxy.access_log.enabled);
        return Ok(false);
    }

    if proxy.max_request_header_bytes > 0 && request_header_bytes > proxy.max_request_header_bytes {
        ctx.status = 431;
        assign_ctx_string(&mut ctx.response_flags, "RH");
        record_request_span(ctx);
        session.respond_error(431).await?;
        return Ok(true);
    }

    if proxy.max_request_body_bytes > 0
        && ctx.declared_request_body_bytes > proxy.max_request_body_bytes
        && request_has_body
    {
        ctx.status = 413;
        assign_ctx_string(&mut ctx.response_flags, "RB");
        record_request_span(ctx);
        session.respond_error(413).await?;
        return Ok(true);
    }

    if !proxy.try_admit_listener(session, ctx).await? {
        return Ok(true);
    }
    if !proxy.try_rate_limit_listener(session, ctx).await? {
        return Ok(true);
    }
    if let Some(fast_path_selected) = fast_path_selected {
        let InitialFastPathSelection {
            selected,
            config,
            frontend_client_certificate_requirement,
        } = fast_path_selected;
        if frontend_client_certificate_requirement
            .closes_connection_without_valid_client_certificate(
                downstream_tls_client_certificate_present(session),
            )
        {
            cache_fast_selected_backend_state(
                ctx,
                selected,
                proxy.selected_display_fields_needed(ctx),
            );
            cache_fast_path_access_log_fields(proxy, session, ctx);
            return Err(missing_frontend_client_certificate_error(ctx));
        }
        if !proxy
            .try_admit_fast_http_route(session, ctx, &selected)
            .await?
        {
            return Ok(true);
        }
        if !proxy
            .try_rate_limit_fast_http_route(session, ctx, &selected)
            .await?
        {
            return Ok(true);
        }
        if ctx.rate_limit_applied {
            proxy.rate_limit.observe_allow();
        }
        let route_namespace = selected.route_namespace.clone();
        let route_name = selected.route_name.clone();
        cache_fast_selected_backend_state(ctx, selected, proxy.selected_display_fields_needed(ctx));
        cache_fast_path_access_log_fields(proxy, session, ctx);
        tracing::trace!(
            route_name = %ctx.route_name,
            route_namespace = %ctx.route_namespace,
            "route selected"
        );
        ctx.selected_backend_config = Some(config);
        record_request_span(ctx);
        let fast_host = ctx.host.clone();
        let fast_path = ctx.path.clone();
        if try_cache_hit(
            proxy,
            session,
            ctx,
            route_namespace.as_ref(),
            route_name.as_ref(),
            fast_host.as_str(),
            fast_path.as_str(),
        )
        .await?
        {
            return Ok(true);
        }
        return Ok(false);
    }
    let (request_headers_complete, request, grpc_selection, http_selection, fallback_selection) = {
        let current = ctx.cached_snapshot(proxy);
        if request_source_ip.is_none() && current.request_materialization.source_ip {
            request_source_ip = client_ip(session);
        }
        let request_headers_complete = current.request_materialization.requires_full_headers();
        let request = build_selection_request_meta(
            session,
            request_source_ip,
            request_server_port,
            request_headers_complete,
        );
        let session_cache = SessionResolutionCache::new(&proxy.session_manager, &request.headers);
        let session_resolver = |policy: &SessionPersistence| session_cache.resolve_target(policy);
        let session_resolver_ref = &session_resolver;
        cache_snapshot_version_if_observed(
            ctx,
            current.id.as_str(),
            proxy.access_log.enabled,
            proxy.request_tracing_enabled,
        );
        record_request_span(ctx);

        let grpc_selection = if let Some(selected) =
            current.select_grpc_backend_with_session_resolver(&request, session_resolver_ref)
        {
            let config = selected_backend_config_cached(
                &proxy.selected_backend_config_cache,
                &current,
                &selected,
            )?;
            let mirrors = select_request_mirrors_for_selected_backend(&current, &selected);
            let frontend_client_certificate_requirement =
                current.frontend_client_certificate_requirement(selected.listener_name.as_ref());
            Some((
                selected,
                mirrors,
                config,
                frontend_client_certificate_requirement,
            ))
        } else {
            None
        };

        let http_selection = if grpc_selection.is_none() {
            current
                .select_http_route_with_session_resolver(&request, session_resolver_ref)
                .map(|route| {
                    let mirrors = select_request_mirrors_for_http_route(&current, &route);
                    let frontend_client_certificate_requirement = current
                        .frontend_client_certificate_requirement(route.listener_name.as_str());
                    (route, mirrors, frontend_client_certificate_requirement)
                })
        } else {
            None
        };

        let fallback_selection = if grpc_selection.is_none() && http_selection.is_none() {
            select_backend_after_http_route_miss(
                &proxy.selected_backend_config_cache,
                &current,
                &request,
                session_resolver_ref,
            )?
            .map(|(selected, config)| {
                let frontend_client_certificate_requirement = current
                    .frontend_client_certificate_requirement(selected.listener_name.as_ref());
                (selected, config, frontend_client_certificate_requirement)
            })
        } else {
            None
        };

        (
            request_headers_complete,
            request,
            grpc_selection,
            http_selection,
            fallback_selection,
        )
    };
    let mut full_request = None;
    let session_cache = SessionResolutionCache::new(&proxy.session_manager, &request.headers);

    if let Some((selected, mirrors, config, frontend_client_certificate_requirement)) =
        grpc_selection
    {
        super::request::cache_access_log_connection_fields_if_needed(
            session,
            ctx,
            &proxy.access_log,
            &selected.route_annotations,
        );
        if frontend_client_certificate_requirement
            .closes_connection_without_valid_client_certificate(
                downstream_tls_client_certificate_present(session),
            )
        {
            cache_selected_backend_ref(ctx, &selected, proxy.access_log.enabled);
            return Err(missing_frontend_client_certificate_error(ctx));
        }
        if !proxy
            .try_admit_grpc_request(session, ctx, &selected)
            .await?
        {
            return Ok(true);
        }
        if !proxy
            .try_rate_limit_grpc_request(session, ctx, &selected)
            .await?
        {
            return Ok(true);
        }
        ensure_supported_filters(&selected.filters)?;
        {
            let security_route = security_route_view_from_selected(&selected);
            let filter_request = request_for_response_filters(
                session,
                &request,
                &mut full_request,
                request_headers_complete,
                &selected.filters,
            );
            if handle_security_policy(proxy, session, ctx, &security_route, filter_request).await? {
                return Ok(true);
            }
        }
        if let Some(direct_response) = direct_response_filter(&selected.filters) {
            let response_request = request_for_response_filters(
                session,
                &request,
                &mut full_request,
                request_headers_complete,
                &selected.filters,
            );
            cache_request_headers_if_needed(ctx, session);
            super::request::cache_access_log_request_headers_from_header_if_needed(
                ctx,
                session.req_header(),
                &proxy.access_log,
                &selected.route_annotations,
            );
            cache_selected_backend_ref(ctx, &selected, proxy.access_log.enabled);
            ctx.status = write_direct_response(
                session,
                direct_response,
                &selected.filters,
                Some(&response_request.method),
                Some(&response_request.headers),
                ctx,
                &proxy.access_log,
                &selected.route_annotations,
            )
            .await?;
            return Ok(true);
        }
        ctx.request_mirrors = spawn_request_mirrors(session, mirrors, request_has_body);
        let filter_request = request_for_response_filters(
            session,
            &request,
            &mut full_request,
            request_headers_complete,
            &selected.filters,
        );
        cache_request_headers_if_needed(ctx, session);
        super::request::cache_access_log_request_headers_from_header_if_needed(
            ctx,
            session.req_header(),
            &proxy.access_log,
            &selected.route_annotations,
        );
        if let Some(response) = match build_cors_preflight_response(
            &selected.filters,
            &filter_request.method,
            &filter_request.headers,
        ) {
            Ok(response) => response,
            Err(err) => {
                cache_selected_backend_ref(ctx, &selected, proxy.access_log.enabled);
                return Err(err);
            }
        } {
            cache_selected_backend_ref(ctx, &selected, proxy.access_log.enabled);
            ctx.status = response.status.as_u16();
            record_request_span(ctx);
            write_response_header_with_access_log_capture(
                session,
                response,
                true,
                ctx,
                &proxy.access_log,
                &selected.route_annotations,
            )
            .await?;
            return Ok(true);
        }
        ctx.resolved_session = selected
            .session_persistence
            .as_ref()
            .and_then(|policy| session_cache.resolved_session(policy));
        cache_selected_backend_state(ctx, selected, config, proxy.access_log.enabled);
        record_request_span(ctx);
        return Ok(false);
    }

    let Some((route, mirrors, frontend_client_certificate_requirement)) = http_selection else {
        if let Some((selected, config, frontend_client_certificate_requirement)) =
            fallback_selection
        {
            super::request::cache_access_log_connection_fields_if_needed(
                session,
                ctx,
                &proxy.access_log,
                &selected.route_annotations,
            );
            if frontend_client_certificate_requirement
                .closes_connection_without_valid_client_certificate(
                    downstream_tls_client_certificate_present(session),
                )
            {
                cache_selected_backend_ref(ctx, &selected, proxy.access_log.enabled);
                return Err(missing_frontend_client_certificate_error(ctx));
            }
            ensure_supported_filters(&selected.filters)?;
            {
                let security_route = security_route_view_from_selected(&selected);
                let security_request = request_for_response_filters(
                    session,
                    &request,
                    &mut full_request,
                    request_headers_complete,
                    &selected.filters,
                );
                if handle_security_policy(proxy, session, ctx, &security_route, security_request)
                    .await?
                {
                    return Ok(true);
                }
            }
            let filter_request = request_for_response_filters(
                session,
                &request,
                &mut full_request,
                request_headers_complete,
                &selected.filters,
            );
            cache_request_headers_if_needed(ctx, session);
            super::request::cache_access_log_request_headers_from_header_if_needed(
                ctx,
                session.req_header(),
                &proxy.access_log,
                &selected.route_annotations,
            );
            if let Some(response) = match build_cors_preflight_response(
                &selected.filters,
                &filter_request.method,
                &filter_request.headers,
            ) {
                Ok(response) => response,
                Err(err) => {
                    cache_selected_backend_ref(ctx, &selected, proxy.access_log.enabled);
                    return Err(err);
                }
            } {
                cache_selected_backend_ref(ctx, &selected, proxy.access_log.enabled);
                ctx.status = response.status.as_u16();
                record_request_span(ctx);
                write_response_header_with_access_log_capture(
                    session,
                    response,
                    true,
                    ctx,
                    &proxy.access_log,
                    &selected.route_annotations,
                )
                .await?;
                return Ok(true);
            }
            ctx.resolved_session = selected
                .session_persistence
                .as_ref()
                .and_then(|policy| session_cache.resolved_session(policy));
            cache_selected_backend_state(ctx, selected, config, proxy.access_log.enabled);
            proxy.seed_retry_budget(ctx);
            record_request_span(ctx);
            let selected_backend = ctx.selected_backend.clone();
            let route_ns = selected_backend
                .as_ref()
                .map(|b| b.route_namespace.as_str());
            let route_name = selected_backend.as_ref().map(|b| b.route_name.as_str());
            let host = ctx.host.clone();
            let path = ctx.path.clone();
            if let (Some(route_ns), Some(route_name)) = (route_ns, route_name)
                && try_cache_hit(
                    proxy,
                    session,
                    ctx,
                    route_ns,
                    route_name,
                    host.as_str(),
                    path.as_str(),
                )
                .await?
            {
                return Ok(true);
            }
            return Ok(false);
        }
        if let Some((listener_name, listener_protocol, policy)) = ctx
            .cached_snapshot(proxy)
            .listener_security_policy_for_request(&request)
        {
            let security_route =
                security_route_view_from_policy(listener_name, listener_protocol, policy);
            let security_request = request_for_response_filters(
                session,
                &request,
                &mut full_request,
                request_headers_complete,
                &security_route.filters,
            );
            if handle_security_policy(proxy, session, ctx, &security_route, security_request)
                .await?
            {
                return Ok(true);
            }
        } else if ctx.rate_limit_applied {
            proxy.rate_limit.observe_allow();
        }
        assign_ctx_string(&mut ctx.response_flags, "NR");
        ctx.local_response_traffic_topology = proxy.unmatched_traffic_topology.clone();
        if request_is_grpc(&request) {
            ctx.status = write_grpc_no_route_response(session).await?;
        } else {
            ctx.status = {
                let body = Bytes::from_static(b"route not found");
                let mut response = ResponseHeader::build(404, None)?;
                response.insert_header("content-length", body.len().to_string())?;
                if let Some(requirements) = access_log_response_requirements(
                    &proxy.access_log,
                    access_log_route_annotations(ctx),
                ) && !requirements.sent_response_headers.is_empty()
                {
                    cache_access_log_response_headers(
                        &mut ctx.access_log_sent_response_headers,
                        &response,
                        &requirements.sent_response_headers,
                    );
                }
                session
                    .write_response_header(Box::new(response), false)
                    .await?;
                session.write_response_body(Some(body), true).await?;
                404
            };
        }
        record_request_span(ctx);
        return Ok(true);
    };

    let connection_requirements =
        access_log_response_requirements(&proxy.access_log, &route.route_annotations);
    cache_access_log_connection_fields_for_requirements(
        session,
        ctx,
        connection_requirements.as_ref(),
    );

    if frontend_client_certificate_requirement.closes_connection_without_valid_client_certificate(
        downstream_tls_client_certificate_present(session),
    ) {
        cache_selected_http_route_context(ctx, &proxy.access_log, &route);
        return Err(missing_frontend_client_certificate_error(ctx));
    }

    if !proxy.try_admit_http_route(session, ctx, &route).await? {
        return Ok(true);
    }
    if !proxy
        .try_rate_limit_http_route(session, ctx, &route)
        .await?
    {
        return Ok(true);
    }

    record_request_span(ctx);
    if let Err(err) = ensure_supported_filters(&route.filters) {
        cache_selected_http_route_context(ctx, &proxy.access_log, &route);
        return Err(err);
    }
    let filter_request = request_for_response_filters(
        session,
        &request,
        &mut full_request,
        request_headers_complete,
        &route.filters,
    );
    cache_request_headers_if_needed(ctx, session);
    super::request::cache_access_log_request_headers_from_header_if_needed(
        ctx,
        session.req_header(),
        &proxy.access_log,
        &route.route_annotations,
    );
    if handle_security_policy(proxy, session, ctx, &route, filter_request).await? {
        return Ok(true);
    }
    if let Some(direct_response) = direct_response_filter(&route.filters) {
        cache_selected_http_route_context(ctx, &proxy.access_log, &route);
        ctx.status = write_direct_response(
            session,
            direct_response,
            &route.filters,
            Some(&filter_request.method),
            Some(&filter_request.headers),
            ctx,
            &proxy.access_log,
            &route.route_annotations,
        )
        .await?;
        record_request_span(ctx);
        return Ok(true);
    }

    if redirect::handle_redirect(proxy, session, ctx, &route, &request, filter_request).await? {
        return Ok(true);
    }

    if route.backend_error.is_some() || route.backend.is_none() || route.backend_name.is_none() {
        cache_selected_http_route_context(ctx, &proxy.access_log, &route);
    }
    match selected_backend_from_http_route(route, proxy.access_log.enabled) {
        Ok(Some(selected)) => {
            let config = {
                let current = ctx.cached_snapshot(proxy);
                selected_backend_config_cached(
                    &proxy.selected_backend_config_cache,
                    &current,
                    &selected,
                )?
            };
            ctx.request_mirrors = spawn_request_mirrors(session, mirrors, request_has_body);
            ctx.resolved_session = selected
                .session_persistence
                .as_ref()
                .and_then(|policy| session_cache.resolved_session(policy));
            cache_selected_backend_state(ctx, selected, config, proxy.access_log.enabled);
            proxy.seed_retry_budget(ctx);
            let selected_backend = ctx.selected_backend.clone();
            let route_ns = selected_backend
                .as_ref()
                .map(|b| b.route_namespace.as_str());
            let route_name = selected_backend.as_ref().map(|b| b.route_name.as_str());
            if let (Some(route_ns), Some(route_name)) = (route_ns, route_name) {
                let host = ctx.host.clone();
                let path = ctx.path.clone();
                if try_cache_hit(
                    proxy,
                    session,
                    ctx,
                    route_ns,
                    route_name,
                    host.as_str(),
                    path.as_str(),
                )
                .await?
                {
                    return Ok(true);
                }
            }
        }
        Ok(None) => {}
        Err(err) => return Err(error_for_backend_selection(err)),
    }

    if let Some(ref wasm) = proxy.wasm_filter
        && wasm.has_on_request()
    {
        let request_headers: HashMap<String, String> = session
            .req_header()
            .headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
            .collect();
        match wasm.pre_process(request_headers, vec![]).await {
            Ok(headers) => {
                if !headers.is_empty() {
                    ctx.wasm_response_headers = headers;
                }
            }
            Err(WasmError::PluginRejected(_name, code)) => {
                let status = code.clamp(400, 599) as u16;
                ctx.status = status;
                assign_ctx_string(&mut ctx.response_flags, "WR");
                record_request_span(ctx);
                session.respond_error(status).await?;
                return Ok(true);
            }
            Err(e) => {
                tracing::warn!(
                    target: "wasm_filter",
                    error = %e,
                    "wasm pre_process failed, continuing"
                );
            }
        }
    }

    // AI Gateway pre-processing
    if let Some(ref ai_filter) = proxy.ai_filter {
        let ai_path = session.req_header().uri.path().to_string();
        if !ai_gateway_should_process_path(&ai_path) {
            return Ok(false);
        }

        session.as_downstream_mut().enable_retry_buffering();
        let mut body = Vec::new();
        loop {
            match session.as_downstream_mut().read_request_body().await {
                Ok(Some(chunk)) => {
                    if ai_request_body_limit_exceeded(
                        body.len(),
                        chunk.len(),
                        proxy.ai_gateway_max_request_body_bytes,
                    ) {
                        ctx.status = 413;
                        assign_ctx_string(&mut ctx.response_flags, "RB");
                        record_request_span(ctx);
                        session.respond_error(413).await?;
                        return Ok(true);
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(
                        target: "ai_gateway",
                        error = %e,
                        "AI gateway failed to read request body"
                    );
                    ctx.status = 500;
                    assign_ctx_string(&mut ctx.response_flags, "AR");
                    record_request_span(ctx);
                    session.respond_error(500).await?;
                    return Ok(true);
                }
            }
        }

        ctx.path = ai_path;
        // Extract API key from Authorization: Bearer <key> or x-api-key header.
        let api_key: Option<String> = session
            .req_header()
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(|k| k.to_string())
            .or_else(|| {
                session
                    .req_header()
                    .headers
                    .get("x-api-key")
                    .and_then(|v| v.to_str().ok())
                    .map(|k| k.to_string())
            });
        match ai_filter
            .pre_process_owned(ctx.path.as_str(), body, api_key.as_deref())
            .await
        {
            Ok(ai_ctx) => {
                ctx.ai_context = Some(ai_ctx);
            }
            Err(e) => {
                if matches!(e, ntgw_ai::error::AIError::UnsupportedFormat(_)) {
                    // Not an AI route — skip AI processing silently
                } else {
                    tracing::warn!(
                        target: "ai_gateway",
                        error = %e,
                        path = %ctx.path,
                        "AI gateway pre_process failed, rejecting request"
                    );
                    ctx.status = 500;
                    assign_ctx_string(&mut ctx.response_flags, "AR");
                    record_request_span(ctx);
                    session.respond_error(500).await?;
                }
            }
        }
    }

    Ok(false)
}
