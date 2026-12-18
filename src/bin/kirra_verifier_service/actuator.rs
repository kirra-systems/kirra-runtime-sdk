// src/bin/kirra_verifier_service/actuator.rs
// actuator route handlers — split from kirra_verifier_service.rs (pure move).
//
// `use super::*` pulls the binary root's DTOs, helpers and `use` imports
// (visible to this descendant module); handlers are `pub(crate)` so the
// root re-export (`use actuator::*`) lets build_app/tests name them unqualified.

use super::*;
use kirra_persistence::FenceError;
use kirra_verifier::gateway::contract_profiles::{contract_for, global_vehicle_class};
use kirra_verifier::gateway::policy_layer::ValidatedActuatorReleaseBinding;
use kirra_verifier::governor_release::RosReleaseSigner;

const ROS_BOUND_RELEASE_LIFETIME_MS: u64 = 200;

pub(crate) async fn handle_actuator_motion_command(
    State(svc): State<Arc<ServiceState>>,
    // Threaded by `enforce_actuator_safety_envelope` (the route always runs it
    // first). It carries the TRUE verdict — `cmd` below is already the enforced
    // (post-clamp) command, but only this tells us WHETHER a clamp happened, so
    // the response can report it instead of always claiming "Allow".
    Extension(outcome): Extension<EnforcementOutcome>,
    // ADR-0033 — the ROS-path release-token signer, layered onto the actuator
    // router at startup ONLY when `KIRRA_GOVERNOR_SIGNING_KEY_SOURCE` is
    // configured (fail-closed provisioning). Absent → the 200 response carries
    // no token (byte-identical legacy body) and a verifying consumer downstream
    // refuses everything into its safe stop — fail-closed at the boundary that
    // matters, without breaking non-consumer deployments.
    signer: Option<Extension<Arc<RosReleaseSigner>>>,
    binding: Option<Extension<ValidatedActuatorReleaseBinding>>,
    Json(cmd): Json<ProposedVehicleCommand>,
) -> impl IntoResponse {
    let now = now_ms();

    tracing::info!(
        action              = %outcome.action.as_str(),
        linear_velocity_mps = %cmd.linear_velocity_mps,
        steering_angle_deg  = %cmd.steering_angle_deg,
        delta_time_s        = %cmd.delta_time_s,
        "Actuator motion command admitted through safety envelope"
    );

    // Record the verdict in the tamper-evident log, including whether a clamp
    // occurred and the original vs enforced values (previously a clamp was
    // logged indistinguishably from a plain admit).
    let audit = serde_json::json!({
        "action":                       outcome.action.as_str(),
        "original_linear_velocity_mps": outcome.original_linear_velocity_mps,
        "original_steering_angle_deg":  outcome.original_steering_angle_deg,
        "enforced_linear_velocity_mps": outcome.enforced_linear_velocity_mps,
        "enforced_steering_angle_deg":  outcome.enforced_steering_angle_deg,
        "current_velocity_mps":         cmd.current_velocity_mps,
        "current_steering_angle_deg":   cmd.current_steering_angle_deg,
        "delta_time_s":                 cmd.delta_time_s,
        "admitted_at_ms":               now,
    });
    // P1: audit write off the worker pool (materialize the payload first).
    //
    // Layer-3 HA final authority check: the outer posture/policy gate asserted
    // epoch ownership before body parsing, but the actuator response is the
    // command-release boundary. The blocking closure below re-asserts epoch
    // ownership immediately before writing the "admitted" audit event. If the
    // epoch changed during envelope/body work, it returns a fence error, writes
    // no admitted event, and the handler rejects without releasing a command.
    // SAFETY: SG-009 / HA-L3 / REQ-HA-ACTUATOR-EPOCH-FENCE.
    let audit_str = audit.to_string();
    let held = svc
        .app
        .ha_fence
        .held_epoch
        .load(std::sync::atomic::Ordering::SeqCst);
    let final_epoch_assertion = svc.app.store.call_shared(move |shared| {
        shared.assert_actuator_epoch_held(held)?;
        // C4 (#1035): the actuator-release audit write is FAIL-CLOSED. Releasing
        // a motion command with no durable tamper-evident record is an
        // ASIL/compliance evidence hole precisely at the actuation event, so a
        // store fault here REJECTS the command (503, no token minted) instead of
        // logging-and-admitting — matching the posture engine, which suppresses
        // the posture transition on audit-commit failure (posture_engine.rs:377).
        // The `bool` carries audit success out of the fence closure; a false is a
        // clean rejection distinct from the fence errors below (NO self-demote —
        // an audit-store hiccup is not an HA-authority change).
        let audit = shared.ledger_posture_event_chained(
            "actuator_motion", "MOTION_COMMAND_ADMITTED",
            &audit_str, None, now,
        );
        if let Err(e) = &audit {
            tracing::error!(error=%e,
                "AUDIT-CHAIN WRITE FAILED for MOTION_COMMAND_ADMITTED — rejecting command (fail-closed; no release token minted)");
        }
        Ok::<bool, FenceError>(audit.is_ok())
    }).await;

    match final_epoch_assertion {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => {
            // Audit write failed under a held epoch — fail closed, do not release.
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        Ok(Err(FenceError::EpochSuperseded { held, durable })) => {
            svc.app
                .ha_fence
                .mode_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
            tracing::error!(
                held = held,
                durable = durable,
                ha_req = "REQ-HA-ACTUATOR-EPOCH-FENCE",
                "FENCED — final actuator epoch assertion failed; self-demoting and rejecting command"
            );
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        Ok(Err(FenceError::EpochUnreadable)) | Err(_) => {
            svc.app
                .ha_fence
                .mode_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
            tracing::error!(
                held = held,
                ha_req = "REQ-HA-DISK-WEDGE-DEMOTE",
                "DISK-WEDGE — final actuator epoch unreadable; self-demoting and rejecting command"
            );
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    }

    // Response speaks the ROS interceptor's schema (action / enforced_*) AND
    // the legacy keys (now accurate). See `EnforcementOutcome::response_body`.
    let mut body = outcome.response_body();

    // ADR-0033 — mint the ROS-path release token, 200 arm ONLY, after the
    // epoch fence (a fenced request returns 503 above and never reaches this;
    // the deny paths are middleware 4xx and structurally cannot reach a signer).
    // The token binds the ENFORCED twist: the payload's little-endian image is
    // the wire truth the consumer verifies and decodes — the JSON floats in
    // this body are observability, never the trust path.
    if let (Some(Extension(signer)), Some(Extension(binding))) = (signer, binding) {
        let wheelbase_m = contract_for(global_vehicle_class()).wheelbase_m;
        let angular_rad_s = (outcome.enforced_steering_angle_deg.to_radians()).tan()
            * outcome.enforced_linear_velocity_mps.abs()
            / wheelbase_m;

        let expires_at_ms = now.saturating_add(ROS_BOUND_RELEASE_LIFETIME_MS);

        // #1230 Part A: when the interceptor relayed the consumer's boot epoch,
        // mint V3 with it signed in (a restarted consumer then refuses this
        // token structurally); otherwise V2, byte-identical to before.
        let (version, payload, payload_hex, token, consumer_epoch) = match binding.consumer_epoch {
            Some(epoch) => {
                let (p3, token) = signer.mint_bound_v3(
                    outcome.enforced_linear_velocity_mps,
                    angular_rad_s,
                    now,
                    expires_at_ms,
                    binding.scan_sequence,
                    binding.camera_sequence,
                    binding.tracker_generation,
                    binding.profile_digest,
                    binding.evidence_digest,
                    binding.proposal_digest,
                    epoch,
                );
                (
                    3,
                    p3.bound,
                    hex::encode(p3.encode()),
                    token,
                    Some(p3.consumer_epoch),
                )
            }
            None => {
                let (p2, token) = signer.mint_bound(
                    outcome.enforced_linear_velocity_mps,
                    angular_rad_s,
                    now,
                    expires_at_ms,
                    binding.scan_sequence,
                    binding.camera_sequence,
                    binding.tracker_generation,
                    binding.profile_digest,
                    binding.evidence_digest,
                    binding.proposal_digest,
                );
                (2, p2, hex::encode(p2.encode()), token, None)
            }
        };

        body["release"] = serde_json::json!({
            "version": version,
            "payload_hex": payload_hex,
            "token_hex": hex::encode(token.to_bytes()),
            "sequence": payload.sequence,
            "nonce": payload.nonce,
            "issued_at_ms": payload.issued_at_ms,
            "expires_at_ms": payload.expires_at_ms,
            "scan_sequence": payload.scan_sequence,
            "camera_sequence": payload.camera_sequence,
            "tracker_generation": payload.tracker_generation,
            "profile_digest": hex::encode(payload.profile_digest),
            "evidence_digest": hex::encode(payload.evidence_digest),
            "proposal_digest": hex::encode(payload.proposal_digest),
            "key_id": signer.key_id(),
            "wheelbase_m": wheelbase_m,
        });
        if let Some(epoch) = consumer_epoch {
            // Decimal string: a u64 epoch exceeds JSON's safe-integer range for
            // JS/float parsers. The signed payload_hex is the trust path anyway.
            body["release"]["consumer_epoch"] = serde_json::json!(epoch.to_string());
        }
    }

    (StatusCode::OK, Json(body)).into_response()
}

/// ADR-0033 — provision the ROS-path release-token signer at startup. Minting
/// is opt-in by configuration: `KIRRA_GOVERNOR_SIGNING_KEY_SOURCE` set →
/// provision via the fail-closed ADR-0031 Clause E machinery (a
/// CONFIGURED-but-broken source aborts startup — never silently run
/// token-less when the operator asked for tokens); unset → no signer, the
/// 200 body is byte-identical to before, and a verifying consumer downstream
/// refuses into its safe stop. The dev-fixed key stays refused unless
/// `KIRRA_GOVERNOR_SIGNING_KEY_ALLOW_DEV` is set (provisioning module).
pub(crate) fn provision_ros_release_signer() -> Option<Arc<RosReleaseSigner>> {
    match std::env::var("KIRRA_GOVERNOR_SIGNING_KEY_SOURCE") {
        Ok(v) if !v.trim().is_empty() => {
            match kirra_release_token::provisioning::provision_from_env() {
                Ok(signing_key) => {
                    let signer = Arc::new(RosReleaseSigner::new(
                        signing_key,
                        now_ms(), // sequence seed — see RosReleaseSigner docs
                    ));
                    tracing::info!(
                        key_id = %signer.key_id(),
                        "ADR-0033: ROS release-token minting ENABLED on the actuator path"
                    );
                    Some(signer)
                }
                Err(e) => {
                    tracing::error!(
                        error = ?e,
                        "FATAL: KIRRA_GOVERNOR_SIGNING_KEY_SOURCE is set but provisioning failed — refusing to start (fail-closed; a configured signer must never silently degrade to token-less)"
                    );
                    std::process::exit(1);
                }
            }
        }
        _ => None,
    }
}

/// ADR-0033 — thread the signer to the actuator handler's 200 arm ONLY, via
/// an optional router `Extension`. The deny paths (envelope 400, scope
/// 401/403, posture/fence 503) are produced by middleware layers that never
/// see this extension — the "deny path never mints a token" invariant is
/// structural here and pinned by `ros_release_mint_tests.rs`.
pub(crate) fn layer_release_signer<S: Clone + Send + Sync + 'static>(
    routes: Router<S>,
    signer: Option<Arc<RosReleaseSigner>>,
) -> Router<S> {
    match signer {
        Some(s) => routes.layer(Extension(s)),
        None => routes,
    }
}
