use super::*;
use std::sync::atomic::Ordering;

#[tokio::test]
async fn only_admin_assigns_the_complete_pair() {
    if run_router_test_in_child("r2_assignment_tests::only_admin_assigns_the_complete_pair") {
        return;
    }
    let svc = state_with(FleetPosture::Nominal);
    let epoch = svc.app.store.with(|store| {
        for (label, role) in [
            ("bench-admin", "admin"),
            ("bench-reporter", "sensor_reporter"),
        ] {
            let hash = super::super::token_sha256_hex(label);
            store.register_api_principal(label, &hash, role, 1).unwrap();
        }
        let current = store.current_epoch().unwrap();
        store.try_claim_epoch(current, "bench", 1).unwrap().unwrap()
    });
    svc.app.ha_fence.held_epoch.store(epoch, Ordering::SeqCst);
    svc.app
        .ha_fence
        .cached_db_epoch
        .store(epoch, Ordering::SeqCst);
    let app = build_app(svc.clone(), None, false);
    let request = |token: &str, data: &str| {
        Request::post("/fleet/sensors/assignments")
            .header("authorization", format!("Bearer {token}"))
            .header("x-forwarded-proto", "https")
            .header("content-type", "application/json")
            .body(Body::from(data.to_owned()))
            .unwrap()
    };
    let pair = r#"{"reporter_id":"bench-reporter","lidar_front":"2026031800100047","wheel_encoders":"R2-BENCH-ENC-001"}"#;
    for (token, body, status) in [
        ("invalid", pair, StatusCode::UNAUTHORIZED),
        ("bench-reporter", pair, StatusCode::FORBIDDEN),
        ("bench-admin", "{}", StatusCode::UNPROCESSABLE_ENTITY),
        ("bench-admin", pair, StatusCode::CREATED),
        ("bench-admin", pair, StatusCode::NO_CONTENT),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(request(token, body))
                .await
                .unwrap()
                .status(),
            status
        );
    }
    let changed = pair.replace("R2-BENCH-ENC-001", "another-encoder");
    assert_eq!(
        app.oneshot(request("bench-admin", &changed))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn sensor_snapshot_is_read_only_and_scope_gated_during_lockout() {
    if run_router_test_in_child(
        "r2_assignment_tests::sensor_snapshot_is_read_only_and_scope_gated_during_lockout",
    ) {
        return;
    }
    let svc = state_with(FleetPosture::LockedOut);
    svc.app.store.with(|store| {
        for role in ["auditor", "sensor_reporter"] {
            let hash = super::super::token_sha256_hex(role);
            store.register_api_principal(role, &hash, role, 1).unwrap();
        }
    });
    let app = build_app(svc, None, false);
    for (method, token, status) in [
        ("GET", "invalid", StatusCode::UNAUTHORIZED),
        ("GET", "sensor_reporter", StatusCode::FORBIDDEN),
        ("GET", "auditor", StatusCode::OK),
        ("POST", "auditor", StatusCode::METHOD_NOT_ALLOWED),
    ] {
        let req = Request::builder()
            .method(method)
            .uri("/console/sensor-health")
            .header("authorization", format!("Bearer {token}"))
            .header("x-forwarded-proto", "https")
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), status);
        if status == StatusCode::OK {
            assert_eq!(response.headers()["cache-control"], "private, no-store");
            let bytes = axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap();
            let snapshot: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert!(snapshot["observed_at_ms"].as_u64().unwrap() > 0);
            let rows = snapshot["sensors"].as_array().unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["sensor_id"], "lidar_front");
            assert_eq!(rows[1]["sensor_id"], "wheel_encoders");
            assert!(rows.iter().all(|row| row["received_at_ms"].is_null()));
        }
    }
}
