use super::{AuthenticatedPrincipal, ServiceState};
use axum::{extract::{Path, State}, http::StatusCode, Extension, Json};
use kirra_verifier::authz::ApiRole;
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Report {
    confidence_score: f64,
    hardware_fault_detected: bool,
}

pub(crate) async fn submit(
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
    let written = svc.app.store.call(move |store| {
        let now = kirra_verifier::posture_cache::now_ms() as i64;
        store.record_assigned_sensor_health(
            &actor.label, &sensor, report.confidence_score, report.hardware_fault_detected, now,
        )
    }).await.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;

    if written { Ok(StatusCode::NO_CONTENT) } else { Err(StatusCode::FORBIDDEN) }
}
