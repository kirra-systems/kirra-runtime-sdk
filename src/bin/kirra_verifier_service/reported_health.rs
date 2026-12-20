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
