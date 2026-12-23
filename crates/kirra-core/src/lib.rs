//! **kirra-core** — the lean safety/contract foundation of the Kirra stack.
//!
//! This crate carries the dependency-light types and (in later de-monolith stages) the
//! governor / kinematics-contract talisman, extracted from `kirra-runtime-sdk` so that
//! the certified-governor surface does not pull the verifier service's heavy tree
//! (tokio / axum / rusqlite / reqwest) or any ML backend. Consumers that only need the
//! foundation (the ROS2 adapter, the planner, the lane map, parko) depend on this crate
//! directly; `kirra-runtime-sdk` re-exports everything here so existing paths are
//! unchanged.
//!
//! Stage 1: the fleet posture / node trust types, previously defined in the heavy
//! `kirra_verifier::verifier` module and imported across the whole stack.

// Mirror the parent crate's doc-lint posture (`kirra_verifier` lib root) so the
// verbatim-relocated modules (the kinematics-contract talisman, the SG2 containment
// checker) keep their byte-identical doc comments — the safety-derivation tables use
// aligned arithmetic continuations that these two pedantic doc lints would otherwise
// reject. No logic, no behavior — purely the same lint allowance traveling with the code.
#![allow(clippy::doc_lazy_continuation, clippy::doc_overindented_list_items)]

use serde::{Deserialize, Serialize};

#[cfg(feature = "service-health")]
pub mod service_health;

/// The FROZEN kinematics-contract talisman — the deterministic vehicle flight-envelope
/// safety contract (`EnforceAction` / `DenyCode` / `VehicleKinematicsContract` /
/// `validate_vehicle_command`). Relocated here verbatim (de-monolith Stage 3); re-exported
/// by `kirra_verifier::gateway::kinematics_contract` so every existing path holds.
/// `rustfmt::skip`: the file is pinned by git blob hash (`851f3f44…` — the safety-case
/// talisman gate + the Kani proof pin); a reformat would silently break both pins.
#[rustfmt::skip]
pub mod kinematics_contract;

/// #793 F6 — non-frozen extensions to `DenyCode` (`ALL` / `index`) used by the
/// `/metrics` actuator-denial family. Kept OUT of the byte-frozen
/// `kinematics_contract` talisman (blob `851f3f44…`) so the pin holds; see the
/// module doc. PRIVATE `mod` (not `pub`): it only carries an inherent
/// `impl DenyCode` — the methods are public via the (public) type, callable
/// cross-crate as `DenyCode::ALL` / `.index()` without exposing a module path,
/// so it is not an orphan `pub mod`.
mod deny_code_ext;

/// L3.3 — the governor CONSUMER of the frozen Clause-2 cross-partition contract
/// (`consume_and_bound` / `GovernorVerdict`): read a coherent snapshot →
/// `validate` the transport contract → decode the `VehicleCommandPayload` →
/// bound with `validate_vehicle_command`. Fail-closed at every stage; the CHECKER
/// counterpart to the ROS adapter's guest-side producer (L3.2).
pub mod contract_consumer;

/// The SG2 drivable-space containment checker — the per-trajectory corridor-containment
/// sibling of `validate_vehicle_command` (`VehicleFootprint` / `Corridor` / `Pose` /
/// `validate_trajectory_containment` / `MAX_TRAJECTORY_HORIZON`). Relocated here verbatim
/// (de-monolith Stage 4); re-exported by `kirra_verifier::gateway::containment` so every
/// existing path (the ROS2 adapter, the planner) holds.
pub mod containment;

/// #1215 — typed geometric regions (collision / corridor-observation /
/// self-filter / turn-swept) derived from the canonical platform contract.
/// Gives each region its meaning, its FRAME and an explicitly named margin, so
/// a consumer can never independently re-derive a physical vehicle dimension.
pub mod regions;

/// The fail-closed frame-integrity gate (Stage S-FI1a, behind AOU-LOCALIZATION-001) —
/// the graduated localization-trust verdict (`FrameIntegrity` / `FrameTrust` /
/// `resolve_frame_trust` / `containment_margin_m`) that selects the SG2 containment
/// margin and (later sub-stages) drives the posture engine. Pure, scalar, WCET-clean;
/// PROPOSED design of record in `docs/safety/STAGE_S-FI1_FRAME_INTEGRITY_GATE.md`.
/// This sub-stage is the module only — it does not yet touch containment / posture / parko.
pub mod frame_integrity;

/// The platform-kinematics abstraction (Stage S-PK1) — one platform-parameterized
/// governor surface (`PlatformKinematics` / `PlatformVerdict` / `AckermannPlatform`)
/// so containment / RSS / decel-to-stop extend to non-Ackermann platforms. The
/// Ackermann impl is a verbatim adapter over the frozen `validate_vehicle_command`;
/// PROPOSED design of record in `docs/safety/STAGE_S-PK1_PLATFORM_KINEMATICS.md`.
pub mod platform_kinematics;

/// The shared non-finite governor-input guard (`all_finite`, the #410 convergence point).
/// A dependency-free predicate every governor entry calls. Relocated here verbatim
/// (de-monolith Stage 5); re-exported by `kirra_verifier::governor_guard` so the
/// SDK's internal callers (the scalar kernel, the C FFI) and parko's diverse governor hold.
pub mod governor_guard;

/// The fail-closed fleet-posture state machine (`PostureTracker` /
/// `POSTURE_STALENESS_TIMEOUT_MS`) — a pure, deterministic, clock-injected machine whose
/// only input is `FleetPosture`. Relocated here verbatim (de-monolith Stage 5); re-exported
/// by `kirra_verifier::posture_tracker` so the ROS2 adapter and the parko-ros2 node hold.
pub mod posture_tracker;

/// The lean drivable-corridor seam (`Point` / `CorridorSource` / `MockCorridorSource`).
/// Relocated verbatim from the kirra-ros2-adapter (de-monolith Stage 6a) so the shared
/// lane map (kirra-map) and the planner can build on it without the heavy adapter; the
/// adapter re-exports it (and the feature-gated Lanelet2 cxx source impls the trait).
pub mod corridor;

/// The lean trajectory/perception data types (`Pose` / `TrajectoryPoint` /
/// `TrajectoryVerdict` / `PerceivedObject`) — pure plain-old-data the planner and the
/// shared lane map consume. Relocated verbatim from the kirra-ros2-adapter `state` module
/// (de-monolith Stage 6a); the adapter's heavy `AdaptorState` re-exports them.
pub mod trajectory;

/// The Track-C perception monitor (KIRRA-OCCY-PMON-001) — the deterministic
/// perception-degradation speed-cap derate (`KinematicPlausibilityContract` /
/// `apply_perception_cap` / `resolve_perception_cap` / `SharedPerceptionCap`). Pure +
/// dependency-light (`std::sync` + the kinematics-contract talisman + `PerceptionDerateEvent`),
/// so it rides on the lean foundation. Relocated verbatim from the SDK's
/// `gateway::perception_monitor` (de-monolith Stage 7); re-exported by
/// `kirra_verifier::gateway::perception_monitor` so every existing path (the verifier
/// service, the ROS2 adapter) holds.
pub mod perception_monitor;

/// The kinematic forward simulator (`VehicleState` / `apply_enforcement` /
/// `apply_enforce_action` / `run_simulation`) — the deterministic bicycle-model integrator
/// the scenario harness uses to assert physical outcomes. Pure physics over the
/// kinematics-contract talisman; no service/runtime deps. Relocated verbatim from the SDK
/// (de-monolith Stage 7); re-exported by `kirra_verifier::kinematics_sim`.
pub mod kinematics_sim;

/// The learning-loop capture channel — the record BUILDERS (`record_from_verdict` /
/// `record_from_trajectory_verdict`) plus the bounded-mpsc JSONL writer
/// (`spawn_capture_writer`). Touches governor types (now lean, here) so it could not live
/// in the governor-free `kirra-capture-schema`. Behind the off-by-default `capture` feature
/// because the writer pulls `tokio` / `serde_json` / `tracing` — crates that only need the
/// foundation (the planner, the lane map, parko, the governor-service) keep core serde-only.
/// Relocated verbatim from the SDK (de-monolith Stage 7); re-exported by
/// `kirra_verifier::capture`.
#[cfg(feature = "capture")]
pub mod capture;

/// A registered node's trust state, as decided by attestation and the recovery
/// hysteresis. `Untrusted` carries a human-readable reason tag.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum NodeTrustState {
    Trusted,
    Untrusted(String),
    Unknown,
}

/// A node in the fleet registry — its identity, trust state, and the attestation
/// material captured at registration. Plain persisted data (the `nodes` table);
/// carries no behaviour. Relocated to the lean foundation (ADR-0035 — the
/// `kirra-persistence` enabling work) alongside [`NodeTrustState`] so the
/// persistence layer can name it without the verifier service tree. The root
/// `kirra-verifier` crate re-exports it (as `kirra_verifier::verifier::RegisteredNode`)
/// so its existing `crate::verifier::RegisteredNode` paths are unchanged.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisteredNode {
    pub node_id: String,
    pub status: NodeTrustState,
    pub registered_at_ms: u64,
    /// Timestamp of the most recent trust-state change (0 if never attested).
    pub last_trust_update_ms: u64,
    /// AK public key in PEM format. Populated on registration when provided;
    /// reserved for future TPM quote verification.
    pub ak_public_pem: Option<String>,
    /// Expected SHA-256 hex digest of PCR16 at attestation time.
    pub expected_pcr16_digest_hex: Option<String>,
    /// #397 console — optional site/location label for fleet rollups. NULLABLE;
    /// captured at registration. Never gates trust/posture.
    pub site: Option<String>,
    /// #398 console — optional firmware version label for version rollups.
    /// NULLABLE; captured at registration. Never gates trust/posture.
    pub firmware_version: Option<String>,
}

/// One audit-chain record in its off-box SHIPPED form — the raw chain fields
/// needed to INDEPENDENTLY re-verify the hash chain without the source database.
/// A wire type (serde-serialized off-box), relocated to the lean foundation
/// (ADR-0035 — the kirra-persistence enabling work) so BOTH the persistence layer
/// that produces it and the off-box shipper that re-verifies it can name it without
/// either depending on the other. (Deliberately distinct from the DESC-paginated
/// human/API export view, which omits `sequence`/`hash_version`.)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShippedAuditRecord {
    pub sequence: u64,
    pub event_type: String,
    pub event_json: String,
    pub previous_hash_hex: String,
    pub record_hash_hex: String,
    pub created_at_ms: i64,
    pub hash_version: i64,
    pub signature_b64: Option<String>,
    pub key_id: Option<String>,
}

/// The fleet's safety posture — the spine the whole governor hangs on. `Nominal` →
/// full operation; `Degraded` → controlled decel-to-stop-and-hold envelope; `LockedOut`
/// → MRC, human reset required.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum FleetPosture {
    Nominal,
    Degraded,
    LockedOut,
}

impl FleetPosture {
    /// Severity rank — higher is more restrictive: `Nominal` < `Degraded` < `LockedOut`.
    #[must_use]
    pub fn severity(&self) -> u8 {
        match self {
            FleetPosture::Nominal => 0,
            FleetPosture::Degraded => 1,
            FleetPosture::LockedOut => 2,
        }
    }

    /// The MORE restrictive of two postures — an **escalation-only** combine. A local safety
    /// signal (a sustained perception-divergence fault, a frame-integrity fault) can make the
    /// effective posture stricter, never relax it. Mirrors `parko_core`'s `SafetyPosture::escalate`.
    #[must_use]
    pub fn escalate(self, other: FleetPosture) -> FleetPosture {
        if other.severity() > self.severity() {
            other
        } else {
            self
        }
    }
}

#[cfg(test)]
mod fleet_posture_tests {
    use super::FleetPosture::{Degraded, LockedOut, Nominal};

    #[test]
    fn escalate_takes_the_more_restrictive_in_either_order() {
        assert_eq!(Nominal.escalate(Degraded), Degraded);
        assert_eq!(Degraded.escalate(Nominal), Degraded);
        assert_eq!(Degraded.escalate(LockedOut), LockedOut);
        assert_eq!(LockedOut.escalate(Degraded), LockedOut);
        assert_eq!(Nominal.escalate(Nominal), Nominal);
        // Escalation only — a lower posture never relaxes a higher one.
        assert_eq!(LockedOut.escalate(Nominal), LockedOut);
        assert!(
            Nominal.severity() < Degraded.severity() && Degraded.severity() < LockedOut.severity()
        );
    }
}

/// Event payload written to the audit chain when the Track-C perception
/// monitor (KIRRA-OCCY-PMON-001) applies a derate. `reason` is the byte-stable
/// `DerateCode` token (SCREAMING_SNAKE_CASE) and is used as the chain
/// `event_type`; `cap_mps` is the resulting permitted-speed cap (`0.0` =
/// controlled stop). All fields are included in the SHA-256 hash.
///
/// Stage 2: relocated here (a lean, dependency-light event payload) so the gateway's
/// `perception_monitor` does not import the heavy `audit_chain` (rusqlite) to name it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerceptionDerateEvent {
    pub reason: String,
    pub cap_mps: f64,
    pub timestamp_ms: u64,
}
