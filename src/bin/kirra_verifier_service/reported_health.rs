use super::{
    auth::authorize_scope, require_secure_transport, AuthenticatedPrincipal, ServiceState,
};
use axum::{
    extract::{Path, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
    routing::post,
    Extension, Json, Router,
};
use kirra_verifier::authz::ApiRole;
use serde::Deserialize;
use std::sync::Arc;

pub(super) fn routes(svc: Arc<ServiceState>) -> Router<Arc<ServiceState>> {
    let auth = middleware::from_fn_with_state(svc.clone(), require_sensor_report_scope);
    let transport = middleware::from_fn_with_state(svc, require_secure_transport);
    Router::new()
        .route("/fleet/sensors/{sensor_id}/reported-health", post(submit))
        .route_layer(auth)
        .route_layer(transport)
}

pub(super) fn console_routes(svc: Arc<ServiceState>) -> Router<Arc<ServiceState>> {
    Router::new()
        .route("/console/sensor-health", axum::routing::get(snapshot))
        .route_layer(middleware::from_fn_with_state(
            svc.clone(),
            require_sensor_read,
        ))
        .route_layer(middleware::from_fn_with_state(
            svc,
            require_secure_transport,
        ))
}

async fn require_sensor_read(
    State(svc): State<Arc<ServiceState>>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    authorize_scope(
        &svc,
        kirra_verifier::authz::SCOPE_SENSOR_READ,
        request,
        next,
    )
    .await
}

async fn snapshot(
    State(svc): State<Arc<ServiceState>>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    if svc.app.store.shared().backend_label() != "local-sqlite" {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let rows = svc
        .app
        .store
        .call_read(|store| store.r2_sensor_health())
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok((
        [(axum::http::header::CACHE_CONTROL, "private, no-store")],
        Json(serde_json::json!({
            "observed_at_ms": super::now_ms(),
            "sensors": rows,
        })),
    ))
}

async fn require_sensor_report_scope(
    State(svc): State<Arc<ServiceState>>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    authorize_scope(
        &svc,
        kirra_verifier::authz::SCOPE_SENSOR_REPORT,
        request,
        next,
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    confidence_score: f64,
    hardware_fault_detected: bool,
}

async fn submit(
    State(svc): State<Arc<ServiceState>>,
    Extension(actor): Extension<AuthenticatedPrincipal>,
    Path(sensor): Path<String>,
    Json(report): Json<Report>,
) -> Result<StatusCode, StatusCode> {
    if actor.role != ApiRole::SensorReporter {
        return Err(StatusCode::FORBIDDEN);
    }
    if !(0.0..=1.0).contains(&report.confidence_score) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let written = svc
        .app
        .store
        .call(move |store| {
            let now = kirra_verifier::posture_cache::now_ms() as i64;
            store.record_assigned_sensor_health(
                &actor.label,
                &sensor,
                report.confidence_score,
                report.hardware_fault_detected,
                now,
            )
        })
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;

    if written {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

/// Mounted on the admin router. Only local SQLite owns both the R2 assignment
/// rows and the authoritative principal registry on this deployment profile.
pub(super) async fn assign(
    State(svc): State<Arc<ServiceState>>,
    Extension(actor): Extension<AuthenticatedPrincipal>,
    Json(pair): Json<kirra_persistence::sensor_assignments::R2SensorAssignments>,
) -> StatusCode {
    use kirra_persistence::sensor_assignments::AssignmentOutcome;
    use kirra_persistence::DurableWriteError;
    use std::sync::atomic::Ordering;

    if svc.app.store.shared().backend_label() != "local-sqlite" {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    let fence = &svc.app.ha_fence;
    let epoch = fence.held_epoch.load(Ordering::SeqCst);
    let result = svc
        .app
        .store
        .call(move |store| {
            store.assign_r2_sensors(&pair, &actor.label, epoch, super::now_ms() as i64)
        })
        .await;
    match result {
        Ok(Ok(AssignmentOutcome::Created)) => StatusCode::CREATED,
        Ok(Ok(AssignmentOutcome::AlreadyAssigned)) => StatusCode::NO_CONTENT,
        Ok(Ok(AssignmentOutcome::Conflict)) => StatusCode::CONFLICT,
        Ok(Ok(AssignmentOutcome::Invalid)) => StatusCode::UNPROCESSABLE_ENTITY,
        Ok(Err(DurableWriteError::Fenced(_))) => {
            fence.mode_active.store(false, Ordering::SeqCst);
            StatusCode::SERVICE_UNAVAILABLE
        }
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}
