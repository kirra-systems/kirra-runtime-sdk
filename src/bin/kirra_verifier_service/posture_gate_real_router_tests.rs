// posture_gate_real_router_tests — extracted verbatim from kirra_verifier_service.rs (L3 bin decomposition, pure move).
// ---------------------------------------------------------------------------
// Issue #72 — posture gate is wired on the REAL assembled router.
//
// The external `tests/posture_gate_integration.rs` builds a *representative*
// router (stub handlers at the production paths) precisely because, as an
// out-of-crate integration test, it cannot see the binary's inline assembly.
// That left a residual gap: nothing asserted the gate is mounted on the
// router `main()` actually serves. These tests close it by driving requests
// through `build_app()` — the exact production assembly — and proving the
// posture gate (and its exemptions) are in force on it.
// ---------------------------------------------------------------------------

use super::build_app;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt; // for `oneshot`

use kirra_persistence::VerifierStore;
use kirra_verifier::posture_cache::{now_ms, CachedFleetPosture, ServiceState, SharedPostureCache};
use kirra_verifier::verifier::{AppState, FleetPosture, VerifierOperationMode};

/// Builds an Active `ServiceState` with the given seeded posture (or a
/// cold cache when `None`), mirroring the production field set.
fn build_state(initial: Option<CachedFleetPosture>) -> Arc<ServiceState> {
    let store = VerifierStore::new(":memory:").expect("in-memory store");
    let app = Arc::new(AppState::new(store, VerifierOperationMode::Active));
    let posture_cache: SharedPostureCache = Arc::new(std::sync::RwLock::new(
        crate::test_posture::with_test_ttl(initial),
    ));
    Arc::new(ServiceState {
        app,
        posture_cache,
        posture_cache_ttl_ms: crate::test_posture::TEST_POSTURE_TTL_MS,
        started_at_ms: now_ms(),
        audit_verifying_key: None,
        fabric_router: Arc::new(kirra_verifier::fabric::router::FabricRouter::new()),
        fabric_telemetry: Arc::new(kirra_verifier::fabric::telemetry::FabricTelemetry::new()),
        fabric_causal_log: Arc::new(
            kirra_verifier::fabric::causal_log::FabricCausalLog::new_in_memory(None),
        ),
        posture_engine_tx: std::sync::OnceLock::new(),
        perception_cap: kirra_core::perception_monitor::empty_perception_cap(),
        perception_monitor_enabled: false,
        last_actuator_verdict: kirra_verifier::posture_cache::empty_last_verdict_cell(),
    })
}

fn state_with(posture: FleetPosture) -> Arc<ServiceState> {
    build_state(Some(CachedFleetPosture::new(posture)))
}

/// Drives one request through the REAL assembled app and returns its status.
/// A fresh app per call because `oneshot` consumes the router.
async fn status_through_real_app(svc: Arc<ServiceState>, method: &str, path: &str) -> StatusCode {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .expect("build request");
    build_app(svc, None, false)
        .oneshot(req)
        .await
        .expect("router service should not panic")
        .status()
}

// --- OTA campaign control-plane (WS-4 / Track 3 · Fleet Plane) ---------

const CAMPAIGN_DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// A router mounting ONLY the real campaign handlers, WITHOUT the admin-scope
/// layer — the INV-13-compliant way to exercise the authenticated lifecycle
/// end-to-end (the auth composition itself is covered by `authz::tests` +
/// `tests/authz_rbac.rs`, and the gating is proven on the real router below).
fn campaign_router(svc: Arc<ServiceState>) -> axum::Router {
    use axum::routing::{get, post};
    axum::Router::new()
        .route(
            "/system/campaigns",
            post(super::create_campaign_handler).get(super::list_campaigns_handler),
        )
        .route(
            "/system/campaigns/summary",
            get(super::campaigns_summary_handler),
        )
        // The node adoption report (bare here for logic testing; its identity gate
        // is proven by `ws1_scope_gated_routes_fail_closed_on_real_router`).
        .route("/fleet/campaigns/report", post(super::report_node_artifact))
        .route(
            "/system/campaigns/{campaign_id}",
            get(super::get_campaign_handler),
        )
        .route(
            "/system/campaigns/{campaign_id}/arm",
            post(super::arm_campaign_handler),
        )
        .route(
            "/system/campaigns/{campaign_id}/advance",
            post(super::advance_campaign_handler),
        )
        .route(
            "/system/campaigns/{campaign_id}/halt",
            post(super::halt_campaign_handler),
        )
        .with_state(svc)
}

/// Fire one request at a fresh clone of the campaign router (oneshot consumes
/// it) and return the status + parsed JSON body.
async fn campaign_req(
    svc: Arc<ServiceState>,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> (StatusCode, serde_json::Value) {
    let rb = Request::builder().method(method).uri(path);
    let req = match body {
        Some(b) => rb
            .header("content-type", "application/json")
            .body(Body::from(b.to_string())),
        None => rb.body(Body::empty()),
    }
    .expect("build request");
    let resp = campaign_router(svc)
        .oneshot(req)
        .await
        .expect("router service should not panic");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let json = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
    };
    (status, json)
}

fn create_body(id: &str) -> String {
    serde_json::json!({
        "campaign_id": id,
        "artifact_digest": CAMPAIGN_DIGEST,
        "artifact_version": "v1.2.3",
        "cohorts": ["canary", "fleet"],
        "stages": [10, 50, 100],
    })
    .to_string()
}

/// The campaign routes are mounted on the REAL assembled router behind the
/// admin-scope gate and fail closed WITHOUT a credential (503 when
/// `KIRRA_ADMIN_TOKEN` is unset — INV-13 forbids setting it here — or 401 if CI
/// configures one). Never 2xx unauthenticated.
#[tokio::test]
async fn campaign_routes_fail_closed_without_credential() {
    let cases = [
        ("POST", "/system/campaigns"),
        ("GET", "/system/campaigns"),
        ("GET", "/system/campaigns/summary"),
        ("GET", "/system/campaigns/c1"),
        ("POST", "/system/campaigns/c1/arm"),
        ("POST", "/system/campaigns/c1/advance"),
        ("POST", "/system/campaigns/c1/halt"),
    ];
    for (method, path) in cases {
        let status = status_through_real_app(state_with(FleetPosture::Nominal), method, path).await;
        assert!(
            status == StatusCode::SERVICE_UNAVAILABLE || status == StatusCode::UNAUTHORIZED,
            "{method} {path} must fail closed (503/401) without a credential; got {status}"
        );
        assert!(
            !status.is_success(),
            "{method} {path} must never reach the handler unauthenticated; got {status}"
        );
    }
}

/// End-to-end lifecycle on the real handlers: create → arm → advance (Nominal)
/// → the fleet regresses → advance now HALTS fail-closed instead of rolling
/// further → the halted campaign is terminal (a further advance is 409). Proves
/// the posture-bound halt fires through the actual HTTP handler, not just the
/// pure engine.
#[tokio::test]
async fn campaign_lifecycle_and_fail_closed_posture_halt_end_to_end() {
    let svc = state_with(FleetPosture::Nominal);

    let (st, j) = campaign_req(
        svc.clone(),
        "POST",
        "/system/campaigns",
        Some(&create_body("camp-e2e")),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "create; body={j}");
    assert_eq!(j["state"], "draft");
    assert_eq!(j["rollout_percent"], 0);

    let (st, _) = campaign_req(svc.clone(), "POST", "/system/campaigns/camp-e2e/arm", None).await;
    assert_eq!(st, StatusCode::OK, "arm");

    // Advance under Nominal → first stage (10%).
    let (st, j) = campaign_req(
        svc.clone(),
        "POST",
        "/system/campaigns/camp-e2e/advance",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "advance; body={j}");
    assert_eq!(j["outcome"]["advanced"], true);
    assert_eq!(j["outcome"]["rollout_percent"], 10);
    assert_eq!(j["campaign"]["state"], "rolling");

    // The fleet regresses to LockedOut — flip the posture cache on the SAME svc
    // (store, and therefore the campaign, intact).
    *svc.posture_cache.write().expect("posture cache") =
        Some(CachedFleetPosture::new(FleetPosture::LockedOut));

    // The next advance HALTS fail-closed rather than rolling to 50%.
    let (st, j) = campaign_req(
        svc.clone(),
        "POST",
        "/system/campaigns/camp-e2e/advance",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "halt-advance; body={j}");
    assert_eq!(j["outcome"]["halted"], true);
    assert_eq!(j["outcome"]["halt_reason"], "posture_locked_out");
    assert_eq!(j["campaign"]["state"], "halted");
    // Rollout never advanced past the last safe stage.
    assert_eq!(j["campaign"]["rollout_percent"], 10);

    // Terminal: a further advance is a 409 conflict (the engine authors no resume).
    let (st, _) = campaign_req(
        svc.clone(),
        "POST",
        "/system/campaigns/camp-e2e/advance",
        None,
    )
    .await;
    assert_eq!(
        st,
        StatusCode::CONFLICT,
        "terminal campaign must reject advance"
    );
}

/// The fleet rollout summary reflects real campaign state through the HTTP
/// handler: counts by state, active-campaign stage progress, and a halted
/// campaign surfaced with its reason.
#[tokio::test]
async fn campaign_summary_reflects_fleet_state_end_to_end() {
    let svc = state_with(FleetPosture::Nominal);

    // camp-roll: create → arm → advance → Rolling @ 10% (stage 1 of 3).
    campaign_req(
        svc.clone(),
        "POST",
        "/system/campaigns",
        Some(&create_body("camp-roll")),
    )
    .await;
    campaign_req(svc.clone(), "POST", "/system/campaigns/camp-roll/arm", None).await;
    let (st, _) = campaign_req(
        svc.clone(),
        "POST",
        "/system/campaigns/camp-roll/advance",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // camp-draft: left in Draft. camp-halt: armed then operator-halted (halt is
    // only legal from an active state).
    campaign_req(
        svc.clone(),
        "POST",
        "/system/campaigns",
        Some(&create_body("camp-draft")),
    )
    .await;
    campaign_req(
        svc.clone(),
        "POST",
        "/system/campaigns",
        Some(&create_body("camp-halt")),
    )
    .await;
    campaign_req(svc.clone(), "POST", "/system/campaigns/camp-halt/arm", None).await;
    let (st, _) = campaign_req(
        svc.clone(),
        "POST",
        "/system/campaigns/camp-halt/halt",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "operator halt of an armed campaign");

    let (st, j) = campaign_req(svc.clone(), "GET", "/system/campaigns/summary", None).await;
    assert_eq!(st, StatusCode::OK, "summary; body={j}");
    assert_eq!(j["total"], 3);
    assert_eq!(j["draft"], 1);
    assert_eq!(j["rolling"], 1);
    assert_eq!(j["halted"], 1);

    // The active list holds exactly the rolling campaign, with its stage progress
    // (camp-draft is Draft, camp-halt is Halted — neither is active).
    assert_eq!(j["active"].as_array().map(|a| a.len()), Some(1));
    let roll = &j["active"][0];
    assert_eq!(roll["campaign_id"], "camp-roll");
    assert_eq!(roll["state"], "rolling");
    assert_eq!(roll["rollout_percent"], 10);
    assert_eq!(roll["stage"], 1);
    assert_eq!(roll["stage_count"], 3);

    // The halted campaign is surfaced WITH its reason.
    assert_eq!(j["halted_campaigns"].as_array().map(|a| a.len()), Some(1));
    assert_eq!(j["halted_campaigns"][0]["campaign_id"], "camp-halt");
    assert_eq!(j["halted_campaigns"][0]["halt_reason"], "operator_halt");
}

/// Node adoption reporting closes the observability loop: a node reports the
/// digest it is running, and the summary's active-campaign `applied_nodes`
/// reflects it. Also proves validation (bad digest → 400, no row written) and
/// upsert semantics (a node's re-report replaces, never double-counts).
#[tokio::test]
async fn node_adoption_report_reflects_in_summary_end_to_end() {
    let svc = state_with(FleetPosture::Nominal);

    // A Rolling campaign (create → arm → advance) whose digest nodes will adopt.
    campaign_req(
        svc.clone(),
        "POST",
        "/system/campaigns",
        Some(&create_body("camp-adopt")),
    )
    .await;
    campaign_req(
        svc.clone(),
        "POST",
        "/system/campaigns/camp-adopt/arm",
        None,
    )
    .await;
    campaign_req(
        svc.clone(),
        "POST",
        "/system/campaigns/camp-adopt/advance",
        None,
    )
    .await;

    // A bad digest is rejected (400) and records nothing.
    let (st, _) = campaign_req(
        svc.clone(),
        "POST",
        "/fleet/campaigns/report",
        Some(&serde_json::json!({ "node_id": "robot-x", "applied_digest": "nothex" }).to_string()),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "non-hex digest must 400");

    // Two nodes report the campaign's digest; robot-1 reports TWICE (upsert).
    let report = |node: &str| {
        serde_json::json!({
            "node_id": node,
            "applied_digest": CAMPAIGN_DIGEST,
            "campaign_id": "camp-adopt",
            "artifact_version": "v1.2.3",
        })
        .to_string()
    };
    for body in [report("robot-1"), report("robot-2"), report("robot-1")] {
        let (st, _) =
            campaign_req(svc.clone(), "POST", "/fleet/campaigns/report", Some(&body)).await;
        assert_eq!(st, StatusCode::OK, "valid report recorded");
    }

    let (st, j) = campaign_req(svc.clone(), "GET", "/system/campaigns/summary", None).await;
    assert_eq!(st, StatusCode::OK);
    let roll = &j["active"][0];
    assert_eq!(roll["campaign_id"], "camp-adopt");
    // TWO distinct nodes adopted the digest (robot-1's re-report did not double-count).
    assert_eq!(roll["applied_nodes"], 2);
}

/// The summary's static path segment wins the match over `{campaign_id}`: a GET
/// on `/system/campaigns/summary` returns the summary, never a campaign lookup
/// for an id "summary".
#[tokio::test]
async fn campaign_summary_route_is_not_shadowed_by_id_param() {
    let svc = state_with(FleetPosture::Nominal);
    let (st, j) = campaign_req(svc.clone(), "GET", "/system/campaigns/summary", None).await;
    assert_eq!(
        st,
        StatusCode::OK,
        "summary must resolve, not 404 as a missing id"
    );
    // A summary body has the count fields; a campaign body would not.
    assert!(
        j.get("total").is_some(),
        "got a summary, not a campaign; body={j}"
    );
}

/// Fail-closed on posture UNAVAILABILITY: with a cold posture cache
/// (`gate_posture` resolves empty/stale → LockedOut), the very first advance
/// halts — a rollout never proceeds when fleet posture cannot be confirmed.
#[tokio::test]
async fn campaign_advance_fails_closed_when_posture_unavailable() {
    let svc = build_state(None); // cold cache

    let (st, _) = campaign_req(
        svc.clone(),
        "POST",
        "/system/campaigns",
        Some(&create_body("camp-cold")),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let (st, _) = campaign_req(svc.clone(), "POST", "/system/campaigns/camp-cold/arm", None).await;
    assert_eq!(st, StatusCode::OK);

    let (st, j) = campaign_req(
        svc.clone(),
        "POST",
        "/system/campaigns/camp-cold/advance",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "advance; body={j}");
    assert_eq!(
        j["outcome"]["halted"], true,
        "cold posture must halt, not roll"
    );
    assert_eq!(j["campaign"]["state"], "halted");
}

/// Route-level validation + error mapping through the real handlers: bad digest
/// → 422, duplicate id → 409, unknown campaign → 404.
#[tokio::test]
async fn campaign_route_validation_and_error_mapping() {
    let svc = state_with(FleetPosture::Nominal);

    // Malformed artifact digest → 422.
    let bad = serde_json::json!({
        "campaign_id": "camp-bad", "artifact_digest": "not-hex",
        "artifact_version": "v1", "cohorts": ["a"], "stages": [100],
    })
    .to_string();
    let (st, _) = campaign_req(svc.clone(), "POST", "/system/campaigns", Some(&bad)).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // First create OK, duplicate id → 409.
    let (st, _) = campaign_req(
        svc.clone(),
        "POST",
        "/system/campaigns",
        Some(&create_body("dup")),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let (st, _) = campaign_req(
        svc.clone(),
        "POST",
        "/system/campaigns",
        Some(&create_body("dup")),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);

    // Advancing an unknown campaign → 404.
    let (st, _) = campaign_req(svc.clone(), "POST", "/system/campaigns/ghost/advance", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

/// Percentage the seeded campaign is parked at — a REACHABLE mid-rollout stage.
const SEED_ROLLOUT_PERCENT: u8 = 50;

/// Seed a genuinely reachable `Rolling` campaign (arm + one real `advance` to a
/// mid-rollout `SEED_ROLLOUT_PERCENT`% stage — NOT a manufactured 100% Rolling
/// state, which the engine never produces because the final 100% stage
/// transitions to `Completed`). No admin auth needed for an in-process store
/// write. Leaves the campaign at `Rolling` / `SEED_ROLLOUT_PERCENT`% so the
/// assignment read exercises the PARTIAL-rollout membership path.
fn seed_rolling_campaign(svc: &Arc<ServiceState>, id: &str, cohort: &str) {
    use kirra_ota_campaign::{Campaign, CampaignState};
    svc.app
        .store
        .with(|store| {
            let mut c = Campaign::new(
                id,
                CAMPAIGN_DIGEST,
                "v1",
                vec![cohort.to_string()],
                vec![SEED_ROLLOUT_PERCENT, 100],
                1_000,
            )
            .unwrap();
            c.arm(1_100).unwrap();
            // One real advance under Nominal → Rolling at SEED_ROLLOUT_PERCENT%.
            c.advance(kirra_verifier::verifier::FleetPosture::Nominal, 1_200)
                .unwrap();
            assert_eq!(c.state, CampaignState::Rolling);
            assert_eq!(c.rollout_percent, SEED_ROLLOUT_PERCENT);
            store.insert_campaign(&c)
        })
        .expect("seed campaign");
}

/// A `node-N` id that IS (or is NOT, when `want_rolled` is false) inside
/// `campaign_id`'s rolled bucket at `SEED_ROLLOUT_PERCENT`% — chosen
/// deterministically so the router test asserts real partial-rollout membership.
fn node_rolled_at_seed(campaign_id: &str, want_rolled: bool) -> String {
    use kirra_ota_campaign::is_node_rolled;
    (0..10_000)
        .map(|i| format!("node-{i}"))
        .find(|n| is_node_rolled(campaign_id, n, SEED_ROLLOUT_PERCENT) == want_rolled)
        .expect("a node with the desired rolled status exists")
}

/// GET the node assignment through the REAL assembled router and return the
/// status + parsed JSON body.
async fn assignment_req(
    svc: Arc<ServiceState>,
    node_id: &str,
    cohorts: &str,
) -> (StatusCode, serde_json::Value) {
    let uri = format!("/fleet/campaigns/assignment/{node_id}?cohorts={cohorts}");
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("build request");
    let resp = build_app(svc, None, false)
        .oneshot(req)
        .await
        .expect("router service should not panic");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let json = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
    };
    (status, json)
}

/// The node-facing assignment read is mounted on the real router, is reachable
/// WITHOUT auth (public read-only), and resolves a genuinely reachable
/// PARTIAL-rollout campaign to a signed-artifact assignment — a node inside the
/// rolled bucket gets the artifact, a node in the SAME cohort but OUTSIDE the
/// rolled bucket does not, and a node in a different cohort does not.
#[tokio::test]
async fn node_assignment_resolves_on_real_router_under_nominal() {
    let svc = state_with(FleetPosture::Nominal);
    seed_rolling_campaign(&svc, "camp-assign", "canary"); // Rolling @ 50%

    // A cohort node INSIDE the 50% rolled bucket gets the artifact.
    let rolled = node_rolled_at_seed("camp-assign", true);
    let (st, j) = assignment_req(Arc::clone(&svc), &rolled, "canary").await;
    assert_eq!(
        st,
        StatusCode::OK,
        "public assignment read must be reachable; body={j}"
    );
    assert_eq!(j["rolled"], true, "{rolled} is inside the 50% bucket");
    assert_eq!(j["artifact_digest"], CAMPAIGN_DIGEST);
    assert_eq!(j["campaign_id"], "camp-assign");

    // A cohort node OUTSIDE the 50% rolled bucket gets no assignment (this is
    // the partial-rollout path the old 100% seed could not exercise).
    let unrolled = node_rolled_at_seed("camp-assign", false);
    let (st, j) = assignment_req(Arc::clone(&svc), &unrolled, "canary").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j["rolled"], false, "{unrolled} is outside the 50% bucket");
    assert_eq!(j["artifact_digest"], serde_json::Value::Null);

    // A node in a DIFFERENT cohort gets no assignment even if it would be in
    // the rolled bucket.
    let (st, j) = assignment_req(Arc::clone(&svc), &rolled, "other").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j["rolled"], false, "cohort mismatch → no assignment");
}

/// The assignment read is posture-gated like the other `/fleet/*` reads: under
/// LockedOut it is denied (503) — no artifact is adopted while the fleet is
/// locked out.
#[tokio::test]
async fn node_assignment_is_denied_under_lockedout() {
    let svc = state_with(FleetPosture::LockedOut);
    seed_rolling_campaign(&svc, "camp-assign", "canary");
    let (st, _) = assignment_req(svc, "node-1", "canary").await;
    assert_eq!(
        st,
        StatusCode::SERVICE_UNAVAILABLE,
        "the assignment read must be posture-gated (denied under LockedOut)"
    );
}

/// Bug 2: the documented public read-only observability read `GET /fleet/posture`
/// is posture-EXEMPT on the production router — it stays reachable (200) UNDER
/// LockedOut, so an operator/monitor can still SEE the fleet is LockedOut instead
/// of getting an ambiguous 503 (mirroring `/metrics`, already exempt). A GET
/// cannot actuate; the gate blocks COMMANDS, not reads. The proof that the gate
/// still blocks a NON-exempt read under LockedOut lives in
/// `node_assignment_is_denied_under_lockedout` (the still-gated assignment feed).
#[tokio::test]
async fn lockedout_allows_public_readonly_observability_on_real_router() {
    let status =
        status_through_real_app(state_with(FleetPosture::LockedOut), "GET", "/fleet/posture").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET /fleet/posture must stay reachable under LockedOut (Bug 2 exemption); got {status}"
    );
}

/// The exempt observability read reaches the real `get_fleet_posture` handler
/// (200, empty fleet) under Nominal too — confirming the exemption routes the
/// request through to the handler rather than short-circuiting it.
#[tokio::test]
async fn nominal_passes_read_through_to_real_handler() {
    let status =
        status_through_real_app(state_with(FleetPosture::Nominal), "GET", "/fleet/posture").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the real router must let GET /fleet/posture reach the handler under Nominal; got {status}"
    );
}

/// The safety-critical actuator WRITE is denied under LockedOut on the real
/// router. The posture gate is the outermost layer, so it returns 503
/// before the admin-token / envelope layers ever run.
#[tokio::test]
async fn lockedout_blocks_actuator_write_on_real_router() {
    let status = status_through_real_app(
        state_with(FleetPosture::LockedOut),
        "POST",
        "/actuator/motion/command",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "the real router must deny POST /actuator/motion/command under LockedOut; got {status}"
    );
}

/// Option A / ADR-0011 on the REAL assembled router: under **Degraded** the
/// outer posture gate now DEFERS the actuator-motion command to the inner
/// `enforce_actuator_safety_envelope` (decel-to-stop) instead of 503-ing it
/// (`should_route_command` Degraded admits `ReadTelemetry` + `ActuatorMotion`).
///
/// On the real assembly the layer after the posture gate is
/// `require_admin_token`, which 503s when `KIRRA_ADMIN_TOKEN` is unset — and
/// INV-13 forbids `set_var` in this multithreaded test — so a token-less
/// Degraded POST is 503 at the ADMIN layer, masking the deferral by status.
/// The authoritative auth-free proof therefore lives in
/// `tests/posture_gate_integration.rs::test_degraded_defers_actuator_motion_but_blocks_other_writes`.
/// Here we prove it on the REAL assembly WHEN a token is configured: an
/// authenticated Degraded POST reaches the inner envelope (its verdict is a
/// 200/clamp or 400, never the posture/admin 503 nor 401), while the
/// authenticated LockedOut control still 503s at the posture gate, before the
/// envelope. With no token the test degrades to the robust LockedOut control.
#[tokio::test]
async fn degraded_actuator_write_reaches_inner_envelope_on_real_router() {
    use axum::http::header;

    async fn post_actuator(svc: Arc<ServiceState>, bearer: Option<&str>, body: &str) -> StatusCode {
        let mut rb = Request::builder()
            .method("POST")
            .uri("/actuator/motion/command")
            .header("content-type", "application/json");
        if let Some(tok) = bearer {
            rb = rb.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        build_app(svc, None, false)
            .oneshot(
                rb.body(Body::from(body.to_string()))
                    .expect("build request"),
            )
            .await
            .expect("router service should not panic")
            .status()
    }

    let token = std::env::var("KIRRA_ADMIN_TOKEN").unwrap_or_default();
    if token.is_empty() {
        // No token: the actuator route is admin-gated, so a Degraded POST is
        // 503 at the admin layer (indistinguishable by status from a posture
        // denial). Assert only the robust LockedOut control here; the Option A
        // deferral is proven auth-free in the integration test referenced above.
        let locked = post_actuator(state_with(FleetPosture::LockedOut), None, "{}").await;
        assert_eq!(
            locked,
            StatusCode::SERVICE_UNAVAILABLE,
            "LockedOut must 503 at the posture gate on the real router; got {locked}"
        );
        return;
    }

    // Authenticated. A valid decel command (4.0 -> 3.0 m/s, within MRC 5.0)
    // reaches the inner envelope under Degraded and is admitted there — the
    // status is the ENVELOPE verdict, never the posture/admin 503 or 401.
    let degraded = post_actuator(
        state_with(FleetPosture::Degraded),
        Some(&token),
        r#"{"linear_velocity_mps":3.0,"current_velocity_mps":4.0,"delta_time_s":0.1,"steering_angle_deg":0.0,"current_steering_angle_deg":0.0}"#,
    )
    .await;
    assert!(
        degraded != StatusCode::SERVICE_UNAVAILABLE && degraded != StatusCode::UNAUTHORIZED,
        "Degraded actuator command must reach the inner envelope on the real router \
         (Option A) — not a posture/admin 503 or 401; got {degraded}"
    );

    // LockedOut control: still denied at the posture gate, before the envelope.
    let locked = post_actuator(state_with(FleetPosture::LockedOut), Some(&token), "{}").await;
    assert_eq!(
        locked,
        StatusCode::SERVICE_UNAVAILABLE,
        "LockedOut must still 503 at the posture gate even authenticated; got {locked}"
    );
}

/// WS-1 (#G7) — the new/rewired scope-gated groups are WIRED behind the authz
/// gate on the REAL assembled router and fail closed WITHOUT a credential. Under
/// Nominal the outer posture gate lets each request through to the scope layer,
/// which denies (503 when `KIRRA_ADMIN_TOKEN` is unset — INV-13 forbids setting
/// it here — or 401 if the CI env happens to configure one). Either way the
/// invariant is the same: NEVER 2xx without a valid credential. The positive
/// RBAC paths (integrator/auditor/operator reach exactly their surface) are
/// proven by `authz::tests` (pure truth table) + `tests/authz_rbac.rs`
/// (store↔authz composition), which need neither env nor router.
#[tokio::test]
async fn ws1_scope_gated_routes_fail_closed_on_real_router() {
    // (method, path) for one route in each newly scope-gated group.
    let cases = [
        // admin group — the new principal-mint route (SCOPE_ADMIN).
        ("POST", "/system/principals"),
        // carved auditor group (SCOPE_AUDIT_READ) — must NOT be accidentally open.
        ("GET", "/system/audit/verify"),
        ("GET", "/system/audit/spi"),
        // integration group, switched admin-token → SCOPE_INTEGRATION_EVALUATE.
        ("POST", "/action_filter/evaluate"),
        // WS-4 node adoption report — identity-gated (a node write needs a credential).
        ("POST", "/fleet/campaigns/report"),
        // EP-17 verdict retrieval — auditor tier (exposes denied-command inputs).
        ("GET", "/verdicts/0123456789abcdef0123456789abcdef"),
    ];
    for (method, path) in cases {
        let status = status_through_real_app(state_with(FleetPosture::Nominal), method, path).await;
        assert!(
            status == StatusCode::SERVICE_UNAVAILABLE || status == StatusCode::UNAUTHORIZED,
            "{method} {path} must fail closed (503/401) without a credential; got {status}"
        );
        assert!(
            !status.is_success(),
            "{method} {path} must never reach the handler unauthenticated; got {status}"
        );
    }
}

/// WS-0.5 DoD — "Prometheus scrape returns fleet-safety series", proven
/// on the REAL assembled router UNDER LockedOut (the scrape must survive
/// exactly the posture it exists to observe). Asserts reachability, the
/// exposition content type, every fleet-safety family, the fail-closed
/// posture gauge value, and that a denial that just happened is visible
/// on the labeled counter — the series are live, not just present.
#[tokio::test]
async fn metrics_scrape_returns_fleet_safety_series_under_lockedout() {
    let svc = state_with(FleetPosture::LockedOut);

    // A still-gated functional read denied by the gate first, so the scrape can
    // show a non-zero locked_out denial. `/fleet/posture` is now posture-exempt
    // (Bug 2), so use the still-gated campaign-assignment read to produce the
    // denial (the gate denies at the outer layer before the handler, so no
    // campaign seeding is needed).
    let denied = status_through_real_app(
        Arc::clone(&svc),
        "GET",
        "/fleet/campaigns/assignment/node-1",
    )
    .await;
    assert_eq!(
        denied,
        StatusCode::SERVICE_UNAVAILABLE,
        "precondition: LockedOut denies the still-gated functional read"
    );

    let resp = build_app(Arc::clone(&svc), None, false)
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/metrics")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router service should not panic");
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "/metrics must remain reachable under LockedOut (posture-exempt)"
    );
    let content_type = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert!(
        content_type.starts_with("text/plain"),
        "Prometheus text exposition content type expected; got {content_type:?}"
    );

    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .expect("read body");
    let text = String::from_utf8(bytes.to_vec()).expect("utf8 exposition");

    for family in [
        "kirra_fleet_posture{",
        "kirra_posture_cache_stale{",
        "kirra_posture_generation{",
        "kirra_mode_active{",
        "kirra_posture_transitions_total{",
        "kirra_gate_denials_total{",
        "kirra_ha_promotions_total{",
        "kirra_audit_write_drops_total{",
        "kirra_capture_drops_total{",
        "kirra_post_incident_write_failures_total{",
        "kirra_incident_durability_failures_total{",
        "kirra_command_source_write_failures_total{",
        // WS-4 OTA rollout series — always emitted (counts by state), so the
        // fleet's update posture is observable even under LockedOut.
        "kirra_ota_campaigns_total{",
    ] {
        assert!(
            text.contains(family),
            "the scrape must contain the {family} series; got:\n{text}"
        );
    }

    // #793 F8: posture is a state-set — the LockedOut state series reads 1
    // (fresh cache → the live locked_out state, not a stale-synthetic flavor).
    assert!(
        text.lines().any(|l| l.starts_with("kirra_fleet_posture{")
            && l.contains("state=\"locked_out\"")
            && l.ends_with(" 1")),
        "the posture state-set must mark state=locked_out as 1; got:\n{text}"
    );
    // The denied read above is visible on the labeled denial counter.
    assert!(
        text.lines()
            .any(|l| l.starts_with("kirra_gate_denials_total{")
                && l.contains("reason=\"locked_out\"")
                && l.ends_with(" 1")),
        "the LockedOut denial must be counted on the labeled series; got:\n{text}"
    );
}

/// Exemption wiring on the real assembly: `/health` stays reachable under
/// LockedOut (liveness is allowlisted by `is_posture_exempt`).
#[tokio::test]
async fn health_exempt_under_lockedout_on_real_router() {
    let status =
        status_through_real_app(state_with(FleetPosture::LockedOut), "GET", "/health").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "/health must remain reachable under LockedOut on the real router (exempt); got {status}"
    );
}

/// Part 3 (#891 narration): the last-verdict sidecar is mounted in the
/// auditor tier on the REAL assembled router — an unauthenticated GET is
/// refused (the route exists but the scope gate holds), proving the
/// narration surface is read-only telemetry behind RBAC, not an open (or
/// admin-token) endpoint.
#[tokio::test]
async fn last_verdict_sidecar_is_auditor_gated_on_the_real_router() {
    let svc = state_with(FleetPosture::Nominal);
    let status = status_through_real_app(svc, "GET", "/system/verdicts/last").await;
    assert!(
        status == StatusCode::UNAUTHORIZED || status == StatusCode::SERVICE_UNAVAILABLE,
        "unauthenticated access to the narration sidecar must be refused (got {status})"
    );
}

#[tokio::test]
async fn audit_spi_reads_signed_events_and_rejects_unverified_windows() {
    use super::audit::audit_spi;
    use axum::routing::get;
    use ed25519_dalek::SigningKey;

    let mut svc = state_with(FleetPosture::Nominal);
    let key = SigningKey::from_bytes(&[7; 32]);
    Arc::get_mut(&mut svc).unwrap().audit_verifying_key = Some(key.verifying_key());
    svc.app
        .store
        .with(|store| {
            store.set_signing_key(key);
            let degraded = r#"{"new_posture":"Degraded"}"#;
            let locked = r#"{"new_posture":"LockedOut"}"#;
            for (time, kind, payload) in [
                (9, "FABRIC_COMMAND_DENIED", "{}"),
                (10, "MOTION_COMMAND_ADMITTED", "{}"),
                (11, "MOTION_COMMAND_ADMITTED", "{}"),
                (12, "FABRIC_COMMAND_DENIED", "{}"),
                (13, "SYSTEM_POSTURE_TRANSITION", degraded),
                (14, "SYSTEM_POSTURE_TRANSITION", locked),
                (15, "FABRIC_COMMAND_DENIED", "{}"),
            ] {
                store.save_posture_event_chained("test", kind, payload, None, time)?;
            }
            Ok::<(), rusqlite::Error>(())
        })
        .unwrap();

    async fn request(svc: Arc<ServiceState>, uri: &str) -> (StatusCode, serde_json::Value) {
        let response = axum::Router::new()
            .route("/spi", get(audit_spi))
            .with_state(svc)
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    let unsigned = state_with(FleetPosture::Nominal);
    let (status, _) = request(unsigned, "/spi").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    let (status, report) = request(svc.clone(), "/spi?since_ms=10&until_ms=15").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report["signed_v2_rows"], 5);
    let values = &report["indicators"];
    assert_eq!(values["SPI-G02"]["value"], 0.5);
    assert_eq!(values["SPI-L05"]["value"], 1.0);
    assert_eq!(values["SPI-G01"]["value"], 1.0);
    assert_eq!(values["SPI-G06"]["breached"], false);
    assert!(values["SPI-L01"]["value"].is_null());
    assert!(values["SPI-L06"]["value"].is_null());

    let (status, _) = request(svc.clone(), "/spi?since_ms=15&until_ms=15").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let other = SigningKey::from_bytes(&[8; 32]);
    Arc::get_mut(&mut svc).unwrap().audit_verifying_key = Some(other.verifying_key());
    let (status, report) = request(svc, "/spi").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(report["indicators"]["SPI-G06"]["breached"], true);
    assert!(report["indicators"]["SPI-G02"]["value"].is_null());
}

/// Isolate process-scoped ingress settings from the parallel Rust test suite.
fn run_router_test_in_child(test: &str) -> bool {
    let name = format!("posture_gate_real_router_tests::{test}");
    if std::env::var_os("KIRRA_R2_ROUTER_TEST_CHILD").is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env("KIRRA_R2_ROUTER_TEST_CHILD", "1")
            .env("KIRRA_ADMIN_TOKEN", "isolated-test-root")
            .env("KIRRA_TRUSTED_INGRESS_MODE", "1")
            .env("KIRRA_REQUIRE_SECURE_TRANSPORT", "1")
            .env("KIRRA_CLIENT_ID_HEADER", "x-kirra-client-id")
            .env("KIRRA_FORWARDED_PROTO_HEADER", "x-forwarded-proto")
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        return true;
    }
    false
}

#[tokio::test]
async fn r2_sensor_report_requires_auth_and_fault_locks_dependent_robot() {
    use kirra_verifier::recovery_hysteresis::AV_RECOVERY_STREAK_THRESHOLD;
    use kirra_verifier::verifier::{NodeTrustState, RegisteredNode};
    use tokio_stream::StreamExt;

    const REPORT: &str = include_str!("../../../ros2_ws/src/kirra_safety/test/data/r2_fault.json");
    if run_router_test_in_child("r2_sensor_report_requires_auth_and_fault_locks_dependent_robot") {
        return;
    }

    let svc = state_with(FleetPosture::Nominal);
    for id in ["r2-bench", "lidar_front"] {
        svc.app
            .persist_and_insert_node(RegisteredNode {
                node_id: id.into(),
                status: NodeTrustState::Trusted,
                registered_at_ms: 1,
                last_trust_update_ms: 1,
                ak_public_pem: None,
                expected_pcr16_digest_hex: None,
                site: None,
                firmware_version: None,
            })
            .unwrap();
    }
    svc.app
        .persist_and_insert_deps("r2-bench", vec!["lidar_front".into()])
        .unwrap();
    svc.app
        .store
        .call_shared(|store| {
            for (id, role) in [
                ("reporter", "admin"),
                ("observer", "integrator"),
                ("jetson-health", "sensor_reporter"),
            ] {
                let hash = super::token_sha256_hex(id);
                store.register_api_principal(id, &hash, role, 1).unwrap();
            }
            store
                .register_av_subsystem_meta("lidar_front", "lidar", "fixture", 0.7, 1)
                .unwrap();
        })
        .await
        .unwrap();
    let app = build_app(svc.clone(), None, false);
    let report = |token: &str, body: &str, proto: &str| {
        Request::post("/fleet/diagnostics/report")
            .header("authorization", format!("Bearer {token}"))
            .header("x-forwarded-proto", proto)
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap()
    };
    let observe = |token: &str| {
        Request::get("/system/posture/stream?snapshot=true")
            .header("authorization", format!("Bearer {token}"))
            .header("x-forwarded-proto", "https")
            .header("x-kirra-client-id", "r2")
            .body(Body::empty())
            .unwrap()
    };
    let recalc = || {
        let svc = svc.clone();
        tokio::task::spawn_blocking(move || {
            kirra_verifier::posture_engine::recalculate_and_broadcast(&svc.app, &svc.posture_cache);
        })
    };
    for (token, proto, expected) in [
        ("reporter", "http", StatusCode::FORBIDDEN),
        ("invalid", "https", StatusCode::UNAUTHORIZED),
        ("observer", "https", StatusCode::FORBIDDEN),
        ("jetson-health", "https", StatusCode::FORBIDDEN),
        ("reporter", "https", StatusCode::OK),
    ] {
        let response = app
            .clone()
            .oneshot(report(token, REPORT, proto))
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        if token == "jetson-health" {
            let posture = svc.app.calculate_posture("r2-bench");
            assert_eq!(posture.propagated_status, FleetPosture::Nominal);
            assert!(posture.blocked_by.is_empty());
        }
    }
    recalc().await.unwrap();
    assert_eq!(super::gate_posture(&svc).0, FleetPosture::LockedOut);
    let posture = svc.app.calculate_posture("r2-bench");
    assert!(posture.blocked_by.iter().any(|id| &**id == "lidar_front"));
    assert_eq!(
        app.clone()
            .oneshot(observe("invalid"))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    // Both first connection and reconnection must observe lockout with no intervening transition.
    for _ in 0..2 {
        let response = app.clone().oneshot(observe("observer")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut stream = response.into_body().into_data_stream();
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let data = std::str::from_utf8(&frame)
            .unwrap()
            .trim()
            .strip_prefix("data:")
            .unwrap();
        let event: serde_json::Value = serde_json::from_str(data).unwrap();
        assert_eq!(event["event_type"], "SYSTEM_POSTURE_SNAPSHOT");
        assert_eq!(event["fleet_posture"], "LockedOut");
        assert!(event["epoch"].is_u64() && event["generation"].is_u64());
    }
    let mut healthy: serde_json::Value = serde_json::from_str(REPORT).unwrap();
    healthy["hardware_fault_detected"] = false.into();
    let body = healthy.to_string();
    for count in 1..=AV_RECOVERY_STREAK_THRESHOLD {
        let response = app
            .clone()
            .oneshot(report("reporter", &body, "https"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let expected = if count < AV_RECOVERY_STREAK_THRESHOLD {
            FleetPosture::LockedOut
        } else {
            FleetPosture::Nominal
        };
        assert_eq!(
            svc.app.calculate_posture("r2-bench").propagated_status,
            expected
        );
    }
    recalc().await.unwrap();
    assert_eq!(super::gate_posture(&svc).0, FleetPosture::Nominal);
    svc.app
        .ha_fence
        .mode_active
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let fenced = app
        .oneshot(report("reporter", REPORT, "https"))
        .await
        .unwrap();
    assert_eq!(fenced.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        svc.app.calculate_posture("r2-bench").propagated_status,
        FleetPosture::Nominal
    );
}

#[tokio::test]
async fn unassigned_reporter_cannot_submit_sensor_health() {
    if run_router_test_in_child("unassigned_reporter_cannot_submit_sensor_health") {
        return;
    }
    let svc = state_with(FleetPosture::Nominal);
    let token = "lab-only-reporter-token";
    let hash = super::token_sha256_hex(token);
    svc.app
        .store
        .call_shared(move |store| {
            store
                .register_api_principal("lab-jetson", &hash, "sensor_reporter", 1)
                .expect("register lab reporter");
        })
        .await
        .expect("access in-memory store");

    let app = build_app(svc, None, false);
    for sensor in ["lidar_front", "wheel_encoders"] {
        let request = Request::post(format!("/fleet/sensors/{sensor}/reported-health"))
            .header("authorization", format!("Bearer {token}"))
            .header("x-forwarded-proto", "https")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"confidence_score":1.0,"hardware_fault_detected":false}"#,
            ))
            .unwrap();
        let status = app.clone().oneshot(request).await.unwrap().status();
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "unassigned reporter for {sensor}"
        );
    }
}

#[tokio::test]
async fn reported_health_http_distinguishes_assigned_sensor() {
    if run_router_test_in_child("reported_health_http_distinguishes_assigned_sensor") {
        return;
    }
    let svc = state_with(FleetPosture::Nominal);
    let token = "lab-only-reporter-token";
    let hash = super::token_sha256_hex(token);
    svc.app
        .store
        .call(move |store| {
            store
                .register_api_principal("lab-jetson", &hash, "sensor_reporter", 1)
                .unwrap();
            assert!(store
                .insert_sensor_report_assignment("lab-jetson", "lidar_front", "2026031800100047")
                .unwrap());
        })
        .await
        .unwrap();

    let app = build_app(svc.clone(), None, false);
    let report = |sensor: &str| {
        Request::post(format!("/fleet/sensors/{sensor}/reported-health"))
            .header("authorization", format!("Bearer {token}"))
            .header("x-forwarded-proto", "https")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"confidence_score":1.0,"hardware_fault_detected":false}"#,
            ))
            .unwrap()
    };

    let lidar = app
        .clone()
        .oneshot(report("lidar_front"))
        .await
        .unwrap()
        .status();
    let encoder = app
        .clone()
        .oneshot(report("wheel_encoders"))
        .await
        .unwrap()
        .status();
    eprintln!("Assigned lidar: {lidar} | Unassigned encoder: {encoder}");
    assert_eq!(encoder, StatusCode::FORBIDDEN);
    assert!(lidar.is_success(), "assigned lidar report returned {lidar}");

    assert_eq!(lidar, StatusCode::NO_CONTENT);
    let (stored_lidar, stored_encoder) = svc
        .app
        .store
        .call(|store| {
            (
                store.load_reported_sensor_health("lidar_front").unwrap(),
                store.load_reported_sensor_health("wheel_encoders").unwrap(),
            )
        })
        .await
        .unwrap();

    let row = stored_lidar.expect("accepted lidar report must have a stored observation");
    assert_eq!(row.reporter_id, "lab-jetson");
    assert_eq!(row.hardware_id, "2026031800100047");
    assert_eq!(row.confidence, 1.0);
    assert!(!row.fault);
    assert!(row.received_at_ms > 0);
    assert!(
        stored_encoder.is_none(),
        "denied encoder report created an observation"
    );
    eprintln!("Stored lidar: {row:?} | Stored encoder: none");

    svc.app
        .store
        .call(|store| {
            assert!(store
                .insert_sensor_report_assignment("lab-jetson", "wheel_encoders", "R2-BENCH-ENC-001")
                .unwrap());
        })
        .await
        .unwrap();

    let accepted = app
        .clone()
        .oneshot(report("wheel_encoders"))
        .await
        .unwrap()
        .status();
    assert_eq!(accepted, StatusCode::NO_CONTENT);

    let (lidar_after, encoder_after) = svc
        .app
        .store
        .call(|store| {
            (
                store.load_reported_sensor_health("lidar_front").unwrap(),
                store.load_reported_sensor_health("wheel_encoders").unwrap(),
            )
        })
        .await
        .unwrap();

    assert_eq!(
        lidar_after,
        Some(row),
        "encoder submission changed the lidar row"
    );
    let enc = encoder_after.expect("accepted encoder observation missing");
    assert_eq!(enc.reporter_id, "lab-jetson");
    assert_eq!(enc.hardware_id, "R2-BENCH-ENC-001");
    assert_eq!(enc.confidence, 1.0);
    assert!(!enc.fault);
    assert!(enc.received_at_ms > 0);
    eprintln!("Encoder after assignment: {accepted} | {enc:?} | lidar row unchanged");

    svc.app
        .store
        .call(|store| {
            assert!(store.revoke_api_principal("lab-jetson", now_ms()).unwrap());
        })
        .await
        .unwrap();

    for sensor in ["lidar_front", "wheel_encoders"] {
        let mut request = report(sensor);
        *request.body_mut() =
            Body::from(r#"{"confidence_score":0.0,"hardware_fault_detected":true}"#);
        let status = app.clone().oneshot(request).await.unwrap().status();
        eprintln!("Revoked reporter on {sensor}: {status}");
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    let (final_lidar, final_encoder) = svc
        .app
        .store
        .call(|store| {
            (
                store.load_reported_sensor_health("lidar_front").unwrap(),
                store.load_reported_sensor_health("wheel_encoders").unwrap(),
            )
        })
        .await
        .unwrap();
    assert_eq!(final_lidar, lidar_after);
    assert_eq!(final_encoder, Some(enc));
    eprintln!("Both observations preserved after revocation");
}

#[tokio::test]
async fn assigned_encoder_records_fault_and_recovery() {
    if run_router_test_in_child("assigned_encoder_records_fault_and_recovery") {
        return;
    }
    let svc = state_with(FleetPosture::Nominal);
    let token = "lab-encoder-health-token";
    let hash = super::token_sha256_hex(token);
    svc.app
        .store
        .call(move |store| {
            store
                .register_api_principal("lab-jetson", &hash, "sensor_reporter", 1)
                .unwrap();
            assert!(store
                .insert_sensor_report_assignment("lab-jetson", "wheel_encoders", "R2-BENCH-ENC-001")
                .unwrap());
        })
        .await
        .unwrap();

    let app = build_app(svc.clone(), None, false);
    for (phase, confidence, fault) in [
        ("healthy", 1.0, false),
        ("fault", 0.0, true),
        ("recovered", 1.0, false),
    ] {
        let body = serde_json::json!({
            "confidence_score": confidence,
            "hardware_fault_detected": fault,
        });
        let request = Request::post("/fleet/sensors/wheel_encoders/reported-health")
            .header("authorization", format!("Bearer {token}"))
            .header("x-forwarded-proto", "https")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();

        let status = app.clone().oneshot(request).await.unwrap().status();
        assert_eq!(status, StatusCode::NO_CONTENT, "{phase}");
        let row = svc
            .app
            .store
            .call(|store| store.load_reported_sensor_health("wheel_encoders").unwrap())
            .await
            .unwrap()
            .expect("encoder observation missing");

        assert_eq!(row.reporter_id, "lab-jetson");
        assert_eq!(row.hardware_id, "R2-BENCH-ENC-001");
        assert_eq!((row.confidence, row.fault), (confidence, fault), "{phase}");
        eprintln!(
            "{phase}: HTTP {status}, stored confidence={}, fault={}",
            row.confidence, row.fault
        );
    }
}

#[path = "r2_assignment_tests.rs"]
mod r2_assignment_tests;
