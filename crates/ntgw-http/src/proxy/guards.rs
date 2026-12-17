use super::*;

fn policy_rate_limit_scope_key(
    scope: &str,
    namespace: &str,
    listener_name: &str,
    route_name: &str,
    backend_name: Option<&str>,
) -> String {
    match scope {
        "global" => "global".to_string(),
        "listener" => match listener_name.trim() {
            "" => "listener:unresolved".to_string(),
            name => format!("listener:{name}"),
        },
        "route" => format!("route:{namespace}:{route_name}"),
        "backend" => match backend_name.filter(|name| !name.is_empty()) {
            Some(name) => format!("backend:{name}"),
            None => format!("backend:{namespace}:{route_name}"),
        },
        _ => format!("route:{namespace}:{route_name}"),
    }
}

fn security_policy_rate_limit_scope_key(
    route: &SelectedHttpRoute,
    rule: &ntgw_ir::RateLimitRule,
) -> String {
    policy_rate_limit_scope_key(
        &rule.scope.to_ascii_lowercase(),
        &route.route_namespace,
        &route.listener_name,
        &route.route_name,
        route.backend_name.as_deref(),
    )
}

fn security_policy_rate_limit_key(
    route: &SelectedHttpRoute,
    session: &Session,
    rule: &ntgw_ir::RateLimitRule,
    rule_index: usize,
    scope_key: &str,
) -> String {
    let key_type = rule.key_type.to_ascii_lowercase();
    let client_key = if key_type == "header" {
        session
            .req_header()
            .headers
            .get(rule.key_header_name.as_str())
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| value.chars().take(256).collect::<String>())
            .unwrap_or_else(|| client_ip(session).unwrap_or_else(|| "unknown-client".to_string()))
    } else if key_type == "route" {
        format!("{}/{}", route.route_namespace, route.route_name)
    } else {
        client_ip(session).unwrap_or_else(|| "unknown-client".to_string())
    };
    format!(
        "{}:{}:{}:{}:{}:{}",
        scope_key, rule_index, rule.requests_per_second, rule.burst, key_type, client_key
    )
}

impl GatewayProxy {
    pub(crate) fn seed_retry_budget(&self, ctx: &mut RequestContext) {
        if ctx.retry_budget_seeded
            || selected_retry_policy(ctx).is_none()
            || !request_is_retry_replayable(ctx)
        {
            return;
        }

        self.retry_budget.observe_retryable_request();
        ctx.retry_budget_seeded = true;
    }

    pub(crate) async fn try_admit_listener(
        &self,
        session: &mut Session,
        ctx: &mut RequestContext,
    ) -> pingora::Result<bool> {
        let Some(listener_name) = self.listener_name_hint.as_deref() else {
            return Ok(true);
        };

        match self.admission.try_acquire_listener(listener_name) {
            Ok(permit) => {
                assign_ctx_string(&mut ctx.listener_name, listener_name);
                store_admission_permit(ctx, permit);
                Ok(true)
            }
            Err(_) => {
                assign_ctx_string(&mut ctx.listener_name, listener_name);
                respond_overloaded(session, ctx).await?;
                Ok(false)
            }
        }
    }

    pub(crate) async fn try_admit_grpc_request(
        &self,
        session: &mut Session,
        ctx: &mut RequestContext,
        selected: &SelectedBackend,
    ) -> pingora::Result<bool> {
        let route_key = route_budget_key_if_enabled(
            self.admission.route_scope_enabled(),
            route_kind_name(&selected.route_kind),
            selected.route_namespace.as_ref(),
            selected.route_name.as_ref(),
        );
        let permit = if let Some(route_key) = route_key.as_deref() {
            if ctx.admission_permit.is_some() {
                self.admission.try_acquire_route(route_key)
            } else {
                self.admission
                    .try_acquire(selected.listener_name.as_ref(), route_key)
            }
        } else if ctx.admission_permit.is_some() {
            return Ok(true);
        } else {
            self.admission
                .try_acquire_listener(selected.listener_name.as_ref())
        };
        match permit {
            Ok(permit) => {
                store_admission_permit(ctx, permit);
                Ok(true)
            }
            Err(_) => {
                cache_selected_backend_ref(ctx, selected, self.access_log.enabled);
                respond_overloaded(session, ctx).await?;
                Ok(false)
            }
        }
    }

    pub(crate) async fn try_rate_limit_listener(
        &self,
        session: &mut Session,
        ctx: &mut RequestContext,
    ) -> pingora::Result<bool> {
        let Some(listener_name) = self.listener_name_hint.as_deref() else {
            return Ok(true);
        };

        match self.rate_limit.try_acquire_listener(listener_name) {
            Ok(applied) => {
                assign_ctx_string(&mut ctx.listener_name, listener_name);
                ctx.rate_limit_applied |= applied;
                Ok(true)
            }
            Err(_) => {
                assign_ctx_string(&mut ctx.listener_name, listener_name);
                respond_rate_limited(session, ctx).await?;
                Ok(false)
            }
        }
    }

    pub(crate) async fn try_admit_http_route(
        &self,
        session: &mut Session,
        ctx: &mut RequestContext,
        route: &SelectedHttpRoute,
    ) -> pingora::Result<bool> {
        let route_key = route_budget_key_if_enabled(
            self.admission.route_scope_enabled(),
            "Http",
            route.route_namespace.as_str(),
            route.route_name.as_str(),
        );
        let permit = if let Some(route_key) = route_key.as_deref() {
            if ctx.admission_permit.is_some() {
                self.admission.try_acquire_route(route_key)
            } else {
                self.admission
                    .try_acquire(route.listener_name.as_str(), route_key)
            }
        } else if ctx.admission_permit.is_some() {
            return Ok(true);
        } else {
            self.admission
                .try_acquire_listener(route.listener_name.as_str())
        };
        match permit {
            Ok(permit) => {
                store_admission_permit(ctx, permit);
                Ok(true)
            }
            Err(_) => {
                assign_ctx_string(&mut ctx.route_kind, "Http");
                assign_ctx_string(&mut ctx.route_name, route.route_name.as_str());
                assign_ctx_string(&mut ctx.route_namespace, route.route_namespace.as_str());
                cache_route_annotations(ctx, &self.access_log, &route.route_annotations);
                assign_ctx_string(&mut ctx.listener_name, route.listener_name.as_str());
                assign_ctx_string(&mut ctx.listener_protocol, route.listener_protocol.as_str());
                if let Some(backend_name) = route.backend_name.as_deref() {
                    assign_ctx_string(&mut ctx.backend, backend_name);
                }
                respond_overloaded(session, ctx).await?;
                Ok(false)
            }
        }
    }

    pub(crate) async fn try_admit_fast_http_route(
        &self,
        session: &mut Session,
        ctx: &mut RequestContext,
        selected: &ntgw_ir::CompiledSelectedHttpBackend,
    ) -> pingora::Result<bool> {
        let route_key = route_budget_key_if_enabled(
            self.admission.route_scope_enabled(),
            "Http",
            selected.route_namespace.as_ref(),
            selected.route_name.as_ref(),
        );
        let permit = if let Some(route_key) = route_key.as_deref() {
            if ctx.admission_permit.is_some() {
                self.admission.try_acquire_route(route_key)
            } else {
                self.admission
                    .try_acquire(selected.listener_name.as_ref(), route_key)
            }
        } else if ctx.admission_permit.is_some() {
            return Ok(true);
        } else {
            self.admission
                .try_acquire_listener(selected.listener_name.as_ref())
        };
        match permit {
            Ok(permit) => {
                store_admission_permit(ctx, permit);
                Ok(true)
            }
            Err(_) => {
                cache_fast_selected_backend_state(
                    ctx,
                    selected.clone(),
                    self.selected_display_fields_needed(ctx),
                );
                respond_overloaded(session, ctx).await?;
                Ok(false)
            }
        }
    }

    pub(crate) async fn try_rate_limit_grpc_request(
        &self,
        session: &mut Session,
        ctx: &mut RequestContext,
        selected: &SelectedBackend,
    ) -> pingora::Result<bool> {
        let route_key = route_budget_key_if_enabled(
            self.rate_limit.route_scope_enabled(),
            route_kind_name(&selected.route_kind),
            selected.route_namespace.as_ref(),
            selected.route_name.as_ref(),
        );
        let limited = if let Some(route_key) = route_key.as_deref() {
            if self.listener_name_hint.is_none() {
                self.rate_limit
                    .try_acquire(selected.listener_name.as_ref(), route_key)
            } else {
                self.rate_limit.try_acquire_route(route_key)
            }
        } else if self.listener_name_hint.is_none() {
            self.rate_limit
                .try_acquire_listener(selected.listener_name.as_ref())
        } else {
            return Ok(true);
        };
        match limited {
            Ok(applied) => {
                ctx.rate_limit_applied |= applied;
                if self.rate_limit.backend_scope_enabled() {
                    let backend_key = selected.backend_name.as_ref();
                    match self.rate_limit.try_acquire_backend(backend_key) {
                        Ok(backend_applied) => {
                            ctx.rate_limit_applied |= backend_applied;
                        }
                        Err(_) => {
                            cache_selected_backend_ref(ctx, selected, self.access_log.enabled);
                            respond_rate_limited(session, ctx).await?;
                            return Ok(false);
                        }
                    }
                }
                Ok(true)
            }
            Err(_) => {
                cache_selected_backend_ref(ctx, selected, self.access_log.enabled);
                respond_rate_limited(session, ctx).await?;
                Ok(false)
            }
        }
    }

    pub(crate) async fn try_rate_limit_http_route(
        &self,
        session: &mut Session,
        ctx: &mut RequestContext,
        route: &SelectedHttpRoute,
    ) -> pingora::Result<bool> {
        let route_key = route_budget_key_if_enabled(
            self.rate_limit.route_scope_enabled(),
            "Http",
            route.route_namespace.as_str(),
            route.route_name.as_str(),
        );
        let limited = if let Some(route_key) = route_key.as_deref() {
            if self.listener_name_hint.is_none() {
                self.rate_limit
                    .try_acquire(route.listener_name.as_str(), route_key)
            } else {
                self.rate_limit.try_acquire_route(route_key)
            }
        } else if self.listener_name_hint.is_none() {
            self.rate_limit
                .try_acquire_listener(route.listener_name.as_str())
        } else {
            return Ok(true);
        };
        match limited {
            Ok(applied) => {
                ctx.rate_limit_applied |= applied;
                if self.rate_limit.backend_scope_enabled()
                    && let Some(backend_key) = route.backend_name.as_deref()
                {
                    match self.rate_limit.try_acquire_backend(backend_key) {
                        Ok(backend_applied) => {
                            ctx.rate_limit_applied |= backend_applied;
                        }
                        Err(_) => {
                            assign_ctx_string(&mut ctx.route_kind, "Http");
                            assign_ctx_string(&mut ctx.route_name, route.route_name.as_str());
                            assign_ctx_string(
                                &mut ctx.route_namespace,
                                route.route_namespace.as_str(),
                            );
                            cache_route_annotations(
                                ctx,
                                &self.access_log,
                                &route.route_annotations,
                            );
                            assign_ctx_string(&mut ctx.listener_name, route.listener_name.as_str());
                            assign_ctx_string(
                                &mut ctx.listener_protocol,
                                route.listener_protocol.as_str(),
                            );
                            assign_ctx_string(&mut ctx.backend, backend_key);
                            respond_rate_limited(session, ctx).await?;
                            return Ok(false);
                        }
                    }
                }
                Ok(true)
            }
            Err(_) => {
                assign_ctx_string(&mut ctx.route_kind, "Http");
                assign_ctx_string(&mut ctx.route_name, route.route_name.as_str());
                assign_ctx_string(&mut ctx.route_namespace, route.route_namespace.as_str());
                cache_route_annotations(ctx, &self.access_log, &route.route_annotations);
                assign_ctx_string(&mut ctx.listener_name, route.listener_name.as_str());
                assign_ctx_string(&mut ctx.listener_protocol, route.listener_protocol.as_str());
                if let Some(backend_name) = route.backend_name.as_deref() {
                    assign_ctx_string(&mut ctx.backend, backend_name);
                }
                respond_rate_limited(session, ctx).await?;
                Ok(false)
            }
        }
    }

    pub(crate) async fn try_rate_limit_fast_http_route(
        &self,
        session: &mut Session,
        ctx: &mut RequestContext,
        selected: &ntgw_ir::CompiledSelectedHttpBackend,
    ) -> pingora::Result<bool> {
        let route_key = route_budget_key_if_enabled(
            self.rate_limit.route_scope_enabled(),
            "Http",
            selected.route_namespace.as_ref(),
            selected.route_name.as_ref(),
        );
        let limited = if let Some(route_key) = route_key.as_deref() {
            if self.listener_name_hint.is_none() {
                self.rate_limit
                    .try_acquire(selected.listener_name.as_ref(), route_key)
            } else {
                self.rate_limit.try_acquire_route(route_key)
            }
        } else if self.listener_name_hint.is_none() {
            self.rate_limit
                .try_acquire_listener(selected.listener_name.as_ref())
        } else {
            return Ok(true);
        };
        match limited {
            Ok(applied) => {
                ctx.rate_limit_applied |= applied;
                if self.rate_limit.backend_scope_enabled() {
                    let backend_key = selected.backend_name.as_ref();
                    match self.rate_limit.try_acquire_backend(backend_key) {
                        Ok(backend_applied) => {
                            ctx.rate_limit_applied |= backend_applied;
                        }
                        Err(_) => {
                            cache_fast_selected_backend_state(
                                ctx,
                                selected.clone(),
                                self.selected_display_fields_needed(ctx),
                            );
                            respond_rate_limited(session, ctx).await?;
                            return Ok(false);
                        }
                    }
                }
                Ok(true)
            }
            Err(_) => {
                cache_fast_selected_backend_state(
                    ctx,
                    selected.clone(),
                    self.selected_display_fields_needed(ctx),
                );
                respond_rate_limited(session, ctx).await?;
                Ok(false)
            }
        }
    }

    pub(crate) async fn try_rate_limit_security_policy(
        &self,
        session: &mut Session,
        ctx: &mut RequestContext,
        route: &SelectedHttpRoute,
    ) -> pingora::Result<bool> {
        let Some(policy) = route.security_policy.as_ref() else {
            return Ok(true);
        };
        if policy.rate_limit.is_empty() {
            return Ok(true);
        }
        let keys = policy
            .rate_limit
            .iter()
            .enumerate()
            .map(|(index, rule)| {
                let scope_key = security_policy_rate_limit_scope_key(route, rule);
                let group = format!("{scope_key}:{index}");
                let key = security_policy_rate_limit_key(route, session, rule, index, &scope_key);
                (group, key)
            })
            .collect::<Vec<_>>();
        // Security-policy rate limits do not implement queueing; both reject and
        // queue actions reject the request once every configured bucket is checked.
        let rules = policy
            .rate_limit
            .iter()
            .zip(keys.iter())
            .map(
                |(rule, (group, key))| ntgw_observability::HttpPolicyRateLimitRule {
                    group,
                    key,
                    requests_per_second: rule.requests_per_second,
                    burst: rule.burst,
                },
            )
            .collect::<Vec<_>>();
        if !self.rate_limit.try_acquire_policy(&rules) {
            cache_selected_http_route_context(ctx, &self.access_log, route);
            respond_rate_limited(session, ctx).await?;
            return Ok(false);
        }
        ctx.rate_limit_applied = true;
        Ok(true)
    }
}

fn route_budget_key_if_enabled(
    enabled: bool,
    route_kind: &str,
    namespace: &str,
    name: &str,
) -> Option<String> {
    enabled.then(|| route_budget_key(route_kind, namespace, name))
}

async fn respond_overloaded(
    session: &mut Session,
    ctx: &mut RequestContext,
) -> pingora::Result<()> {
    ctx.status = 503;
    assign_ctx_string(&mut ctx.response_flags, "OL");
    session.respond_error(503).await
}

async fn respond_rate_limited(
    session: &mut Session,
    ctx: &mut RequestContext,
) -> pingora::Result<()> {
    ctx.status = 429;
    assign_ctx_string(&mut ctx.response_flags, "RL");
    session.respond_error(429).await
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ntgw_ir::{MatchedHttpPath, SelectedHttpRoute};

    use super::{policy_rate_limit_scope_key, route_budget_key_if_enabled};

    #[test]
    fn policy_rate_limit_scope_key_includes_namespace_and_scope_identity() {
        assert_eq!(
            policy_rate_limit_scope_key("route", "alpha", "gw/http", "orders", Some("backend")),
            "route:alpha:orders"
        );
        assert_eq!(
            policy_rate_limit_scope_key("route", "beta", "gw/http", "orders", Some("backend")),
            "route:beta:orders"
        );
        assert_eq!(
            policy_rate_limit_scope_key("listener", "route-ns", "alpha/gw/http", "", None),
            "listener:alpha/gw/http"
        );
        assert_eq!(
            policy_rate_limit_scope_key(
                "backend",
                "route-ns",
                "alpha/gw/http",
                "orders",
                Some("payments-prod/payments")
            ),
            "backend:payments-prod/payments"
        );
        assert_eq!(
            policy_rate_limit_scope_key("global", "alpha", "gw/http", "", None),
            "global"
        );
    }

    #[test]
    fn listener_scope_uses_explicit_fallback_when_listener_is_missing() {
        assert_eq!(
            policy_rate_limit_scope_key("listener", "tenant-b", "", "orders", None),
            "listener:unresolved"
        );
        assert_eq!(
            policy_rate_limit_scope_key("listener", "tenant-c", "", "checkout", None),
            "listener:unresolved"
        );
    }

    #[test]
    fn listener_and_backend_scope_keys_do_not_depend_on_route_namespace() {
        assert_eq!(
            policy_rate_limit_scope_key("listener", "tenant-b", "tenant-a/gw/http", "", None),
            policy_rate_limit_scope_key("listener", "tenant-c", "tenant-a/gw/http", "", None)
        );
        assert_eq!(
            policy_rate_limit_scope_key(
                "backend",
                "tenant-b",
                "tenant-a/gw/http",
                "orders",
                Some("tenant-c/payments")
            ),
            policy_rate_limit_scope_key(
                "backend",
                "tenant-d",
                "tenant-a/gw/http",
                "orders",
                Some("tenant-c/payments")
            )
        );
    }

    #[test]
    fn security_policy_rate_limit_scope_key_uses_listener_and_backend_identity() {
        let route = SelectedHttpRoute {
            route_name: "orders".to_string(),
            route_namespace: "tenant-b".to_string(),
            rule_index: None,
            route_annotations: BTreeMap::new(),
            listener_name: "tenant-a/gw/http".to_string(),
            listener_protocol: "LISTENER_PROTOCOL_HTTP".to_string(),
            filters: vec![],
            matched_http_path: MatchedHttpPath {
                path: "/orders".to_string(),
                path_type: "PathPrefix".to_string(),
            },
            backend: None,
            backend_name: Some("tenant-c/payments".to_string()),
            backend_error: None,
            timeouts: None,
            retry: None,
            session_persistence: None,
            backend_tls: None,
            route_policy: None,
            security_policy: None,
        };
        let listener_rule = ntgw_ir::RateLimitRule {
            scope: "Listener".to_string(),
            requests_per_second: 10,
            burst: 10,
            key_type: "remote_address".to_string(),
            on_limit: "reject".to_string(),
            key_header_name: String::new(),
        };
        let backend_rule = ntgw_ir::RateLimitRule {
            scope: "Backend".to_string(),
            ..listener_rule.clone()
        };
        assert_eq!(
            super::security_policy_rate_limit_scope_key(&route, &listener_rule),
            "listener:tenant-a/gw/http"
        );
        assert_eq!(
            super::security_policy_rate_limit_scope_key(&route, &backend_rule),
            "backend:tenant-c/payments"
        );
    }

    #[test]
    fn route_budget_key_is_only_formatted_for_enabled_scope() {
        assert_eq!(
            route_budget_key_if_enabled(false, "Http", "default", "orders"),
            None
        );
        assert_eq!(
            route_budget_key_if_enabled(true, "Http", "default", "orders").as_deref(),
            Some("Http/default/orders")
        );
    }
}
