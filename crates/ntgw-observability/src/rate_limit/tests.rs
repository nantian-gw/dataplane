use std::{
    thread::sleep,
    time::{Duration, Instant},
};

use super::{
    HttpPolicyRateLimitRule, HttpRateLimitController, HttpRateLimitOptions,
    POLICY_RATE_LIMIT_MAX_BUCKETS,
};

#[test]
fn route_rate_limit_reports_route_scope_enabled_only_when_configured() {
    let disabled = HttpRateLimitController::new(HttpRateLimitOptions::default());
    assert!(!disabled.route_scope_enabled());

    let enabled = HttpRateLimitController::new(HttpRateLimitOptions {
        route_requests_per_second: 1,
        route_burst: 1,
        ..HttpRateLimitOptions::default()
    });
    assert!(enabled.route_scope_enabled());
}

#[test]
fn route_rejection_refunds_global_token_and_records_scope() {
    let controller = HttpRateLimitController::new(HttpRateLimitOptions {
        global_requests_per_second: 1,
        global_burst: 2,
        route_requests_per_second: 1,
        route_burst: 1,
        ..HttpRateLimitOptions::default()
    });

    controller
        .try_acquire("web", "Http/default/shared")
        .expect("first request should pass");
    controller.observe_allow();
    let first = controller.snapshot();
    assert_eq!(first.global.available_tokens, 1);
    assert_eq!(
        first
            .route
            .available_tokens_by_name
            .get("Http/default/shared")
            .copied(),
        Some(0)
    );

    let rejection = controller
        .try_acquire("web", "Http/default/shared")
        .expect_err("second request should hit the route limit");
    assert_eq!(rejection.scope_label(), "route");

    let snapshot = controller.snapshot();
    assert_eq!(snapshot.allowed_total, 1);
    assert_eq!(snapshot.rejected_total, 1);
    assert_eq!(snapshot.rejected_route_total, 1);
    assert_eq!(snapshot.global.available_tokens, 1);
    assert_eq!(
        snapshot
            .rejected_route_by_name
            .get("Http/default/shared")
            .copied(),
        Some(1)
    );
}

#[test]
fn listener_bucket_refills_after_elapsed_time() {
    let controller = HttpRateLimitController::new(HttpRateLimitOptions {
        listener_requests_per_second: 1,
        listener_burst: 1,
        ..HttpRateLimitOptions::default()
    });

    controller
        .try_acquire_listener("web")
        .expect("first request should pass");
    controller.observe_allow();
    assert!(controller.try_acquire_listener("web").is_err());

    sleep(Duration::from_millis(1_100));

    controller
        .try_acquire_listener("web")
        .expect("bucket should refill after one second");
    controller.observe_allow();

    let snapshot = controller.snapshot();
    assert_eq!(snapshot.allowed_total, 2);
    assert_eq!(snapshot.rejected_total, 1);
    assert_eq!(snapshot.rejected_listener_total, 1);
    assert_eq!(
        snapshot.rejected_listener_by_name.get("web").copied(),
        Some(1)
    );
    assert_eq!(
        snapshot.listener.requests_per_second, 1,
        "snapshot should preserve configured refill rate"
    );
}

#[test]
fn listener_rejection_refunds_global_token_and_records_scope() {
    let controller = HttpRateLimitController::new(HttpRateLimitOptions {
        global_requests_per_second: 1,
        global_burst: 2,
        listener_requests_per_second: 1,
        listener_burst: 1,
        ..HttpRateLimitOptions::default()
    });

    controller
        .try_acquire_listener("web")
        .expect("first request should pass");
    controller.observe_allow();

    let first = controller.snapshot();
    assert_eq!(first.global.available_tokens, 1);
    assert_eq!(
        first.listener.available_tokens_by_name.get("web").copied(),
        Some(0)
    );

    let rejection = controller
        .try_acquire_listener("web")
        .expect_err("second request should hit the listener limit");
    assert_eq!(rejection.scope_label(), "listener");

    let snapshot = controller.snapshot();
    assert_eq!(snapshot.allowed_total, 1);
    assert_eq!(snapshot.rejected_total, 1);
    assert_eq!(snapshot.rejected_listener_total, 1);
    assert_eq!(snapshot.global.available_tokens, 1);
    assert_eq!(
        snapshot.rejected_listener_by_name.get("web").copied(),
        Some(1)
    );
}

#[test]
fn policy_rate_limit_checks_all_buckets_before_consuming_any() {
    let controller = HttpRateLimitController::new(HttpRateLimitOptions::default());
    let now = Instant::now();
    let first_rule = HttpPolicyRateLimitRule {
        key: "route:alpha:orders:0:2:2:header:client-a",
        requests_per_second: 1,
        burst: 2,
    };
    let second_rule = HttpPolicyRateLimitRule {
        key: "route:alpha:orders:1:1:1:header:client-a",
        requests_per_second: 1,
        burst: 1,
    };
    let both = [first_rule, second_rule];
    assert!(controller.try_acquire_policy_at(&both, now));
    assert!(!controller.try_acquire_policy_at(&both, now));

    let first_only = [first_rule];
    assert!(
        controller.try_acquire_policy_at(&first_only, now),
        "failed second rule must not consume a token from the first bucket"
    );
    assert!(!controller.try_acquire_policy_at(&first_only, now));
}

#[test]
fn policy_rate_limit_refills_buckets_over_time() {
    let controller = HttpRateLimitController::new(HttpRateLimitOptions::default());
    let now = Instant::now();
    let rules = [HttpPolicyRateLimitRule {
        key: "route:alpha:orders:0:1:1:client:127.0.0.1",
        requests_per_second: 1,
        burst: 1,
    }];
    assert!(controller.try_acquire_policy_at(&rules, now));
    assert!(!controller.try_acquire_policy_at(&rules, now));
    assert!(controller.try_acquire_policy_at(&rules, now + Duration::from_secs(1)));
}

#[test]
fn policy_rate_limit_buckets_are_bounded_and_expire() {
    let controller = HttpRateLimitController::new(HttpRateLimitOptions::default());
    let now = Instant::now();
    for index in 0..=POLICY_RATE_LIMIT_MAX_BUCKETS {
        let key = format!("route:alpha:orders:{index}:1:1:header:client");
        let rules = [HttpPolicyRateLimitRule {
            key: &key,
            requests_per_second: 1,
            burst: 1,
        }];
        assert!(controller.try_acquire_policy_at(&rules, now));
    }
    assert_eq!(
        controller.policy.state.lock().buckets.len(),
        POLICY_RATE_LIMIT_MAX_BUCKETS
    );

    let later = now + Duration::from_secs(301);
    let fresh = [HttpPolicyRateLimitRule {
        key: "route:alpha:orders:fresh:1:1:header:client",
        requests_per_second: 1,
        burst: 1,
    }];
    assert!(controller.try_acquire_policy_at(&fresh, later));
    assert_eq!(controller.policy.state.lock().buckets.len(), 1);
}
