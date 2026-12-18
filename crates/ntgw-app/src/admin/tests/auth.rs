use super::*;

async fn status_for(app: &axum::Router, bearer: Option<&str>) -> StatusCode {
    let mut request = Request::builder().uri("/v1/summary");
    if let Some(token) = bearer {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    app.clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .expect("request should succeed")
        .status()
}

#[tokio::test]
async fn admin_auth_missing_token_file_fails_closed() {
    let path = temp_token_path("missing");
    let _ = fs::remove_file(&path);
    let app = build_router(test_state_with_file(&path));

    assert_eq!(
        status_for(&app, None).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        status_for(&app, Some("anything")).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn admin_auth_empty_token_file_fails_closed() {
    let path = temp_token_path("empty");
    fs::write(&path, "  \n").expect("write empty token");
    let app = build_router(test_state_with_file(&path));

    assert_eq!(
        status_for(&app, None).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        status_for(&app, Some("anything")).await,
        StatusCode::SERVICE_UNAVAILABLE
    );

    let _ = fs::remove_file(path);
}

#[tokio::test]
async fn admin_auth_invalid_utf8_token_file_fails_closed() {
    let path = temp_token_path("invalid-utf8");
    fs::write(&path, [0xff, 0xfe, 0xfd]).expect("write invalid token");
    let app = build_router(test_state_with_file(&path));

    assert_eq!(
        status_for(&app, None).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        status_for(&app, Some("anything")).await,
        StatusCode::SERVICE_UNAVAILABLE
    );

    let _ = fs::remove_file(path);
}

#[tokio::test]
async fn admin_auth_unreadable_token_file_fails_closed() {
    let path = temp_token_path("directory");
    fs::create_dir(&path).expect("create directory at token path");
    let app = build_router(test_state_with_file(&path));

    assert_eq!(
        status_for(&app, None).await,
        StatusCode::SERVICE_UNAVAILABLE
    );

    let _ = fs::remove_dir(path);
}

#[cfg(unix)]
#[tokio::test]
async fn admin_auth_permission_error_fails_closed() {
    use std::os::unix::fs::PermissionsExt;

    let path = temp_token_path("permission");
    fs::write(&path, "secret\n").expect("write token");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).expect("drop permissions");
    if fs::read(&path).is_ok() {
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        let _ = fs::remove_file(path);
        return;
    }

    let app = build_router(test_state_with_file(&path));
    assert_eq!(
        status_for(&app, None).await,
        StatusCode::SERVICE_UNAVAILABLE
    );

    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    let _ = fs::remove_file(path);
}

#[tokio::test]
async fn admin_auth_bearer_token_file_with_empty_bearer_token_fails_closed() {
    let path = temp_token_path("empty-inline");
    let _ = fs::remove_file(&path);
    let state = test_state_with_file(&path);
    state.config.write().admin_bearer_token = Some(String::new());
    let app = build_router(state);

    assert_eq!(
        status_for(&app, None).await,
        StatusCode::SERVICE_UNAVAILABLE
    );

    fs::write(&path, "file-secret\n").expect("write token");
    assert_eq!(status_for(&app, Some("file-secret")).await, StatusCode::OK);
    assert_eq!(
        status_for(&app, Some("wrong-secret")).await,
        StatusCode::UNAUTHORIZED
    );

    let _ = fs::remove_file(path);
}

#[tokio::test]
async fn admin_auth_keeps_last_known_good_token_across_file_errors() {
    let path = temp_token_path("last-good");
    fs::write(&path, "good-secret\n").expect("write token");
    let app = build_router(test_state_with_file(&path));

    assert_eq!(status_for(&app, Some("good-secret")).await, StatusCode::OK);

    fs::write(&path, "").expect("truncate token");
    assert_eq!(status_for(&app, Some("good-secret")).await, StatusCode::OK);
    assert_eq!(
        status_for(&app, Some("wrong-secret")).await,
        StatusCode::UNAUTHORIZED
    );

    fs::remove_file(&path).expect("remove token");
    assert_eq!(status_for(&app, Some("good-secret")).await, StatusCode::OK);

    fs::write(&path, "new-secret\n").expect("write rotated token");
    assert_eq!(
        status_for(&app, Some("good-secret")).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(status_for(&app, Some("new-secret")).await, StatusCode::OK);

    let _ = fs::remove_file(path);
}

#[tokio::test]
async fn admin_auth_recovers_after_token_file_appears() {
    let path = temp_token_path("recover");
    let _ = fs::remove_file(&path);
    let app = build_router(test_state_with_file(&path));

    assert_eq!(
        status_for(&app, None).await,
        StatusCode::SERVICE_UNAVAILABLE
    );

    fs::write(&path, "recovered-secret\n").expect("write token");
    assert_eq!(
        status_for(&app, Some("recovered-secret")).await,
        StatusCode::OK
    );

    let _ = fs::remove_file(path);
}

#[tokio::test]
async fn admin_auth_reuses_cached_token_file_reads() {
    use std::sync::atomic::Ordering;

    let path = temp_token_path("cache-count");
    fs::write(&path, "cache-count-secret\n").expect("write token");
    crate::admin::auth::TOKEN_FILE_PARSE_COUNT.store(0, Ordering::SeqCst);
    let app = build_router(test_state_with_file(&path));

    for _ in 0..5 {
        assert_eq!(
            status_for(&app, Some("cache-count-secret")).await,
            StatusCode::OK
        );
    }
    assert_eq!(
        crate::admin::auth::TOKEN_FILE_PARSE_COUNT.load(Ordering::SeqCst),
        1
    );

    let _ = fs::remove_file(path);
}

#[tokio::test]
async fn admin_auth_reloads_bearer_token_file() {
    let path = temp_token_path("admin-token");
    fs::write(&path, "old-secret\n").expect("write token");
    let app = super::build_router(test_state_with_file(&path));

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/summary")
                .header("Authorization", "Bearer old-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("request should succeed");
    assert_eq!(response.status(), StatusCode::OK);

    fs::write(&path, "new-secret\n").expect("rewrite token");

    let stale = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/summary")
                .header("Authorization", "Bearer old-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("request should succeed");
    assert_eq!(stale.status(), StatusCode::UNAUTHORIZED);

    let fresh = app
        .oneshot(
            Request::builder()
                .uri("/v1/summary")
                .header("Authorization", "Bearer new-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("request should succeed");
    assert_eq!(fresh.status(), StatusCode::OK);

    let _ = fs::remove_file(path);
}
