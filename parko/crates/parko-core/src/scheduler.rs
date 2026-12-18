// crates/parko-core/src/scheduler.rs

use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::task;

use crate::audit::{AuditClient, FaultRecord, OverrideRecord};
use crate::backend::{
    BackendCapabilities, BackendDescriptor, BackendError, InferenceBackend, ModelHandle,
    PrecisionMode, TensorBatch,
};
use crate::commands::ControlCommand;
use crate::safety::{EnforcementAction, SafetyGovernor, SafetyPosture};
use crate::sensor::SensorFrame;
use crate::telemetry::{
    CumulativeJitterEvaluator, PostureSnapshot, RuntimeTelemetry, ThermalState,
};

/// The stable audit reason code for a governor override, or `None` for `Allow`
/// (the common no-op, which is not recorded).
fn override_reason(action: &EnforcementAction) -> Option<&'static str> {
    match action {
        EnforcementAction::Allow => None,
        EnforcementAction::ClampLinearVelocity(_) => Some("clamp_linear"),
        EnforcementAction::ClampAngularVelocity(_) => Some("clamp_angular"),
        EnforcementAction::ClampMotion { .. } => Some("clamp_motion"),
        EnforcementAction::Deny { .. } => Some("deny"),
    }
}

/// Default control-loop tick period, ms — the scheduler's tick rate (20 Hz).
/// The inference deadline below is DERIVED from this (a fixed multiple), and
/// the builder seeds `tick_period_s` from it too, so the tick rate lives in one
/// place and the deadline can never silently drift away from it (#794 F1). A
/// deployment that retimes the loop via `with_tick_period` should reconsider the
/// deadline via `with_inference_deadline_ms` accordingly.
pub const DEFAULT_TICK_PERIOD_MS: u64 = 50;

/// #794 F1 — the default inference deadline expressed as a MULTIPLE of the tick
/// period, so the "generous 20× the tick period" relationship recorded in the
/// FTTI-derivation note below is enforced by the code, not merely asserted in
/// prose. Changing the tick rate moves the deadline with it (and
/// `deadline_default_is_the_documented_tick_multiple` pins the product).
pub const DEFAULT_DEADLINE_TICK_MULTIPLE: u64 = 20;

/// WS-0.4 — default per-tick inference deadline, ms. The HARD bound on how
/// long `tick` waits for the backend before failing closed to a stopped
/// command; distinct from `DegradationThresholds::max_inference_latency_ms`
/// (150 ms), which only FLAGS a slow-but-completed inference as degraded.
/// A backend that never returns (wedged driver, deadlocked EP) previously
/// stalled `tick` — and therefore the node's whole drain loop — forever;
/// the deadline turns that hang into an MRC within a bounded time.
/// Deliberately generous (`DEFAULT_DEADLINE_TICK_MULTIPLE` × the tick period
/// @ 20 Hz = 1000 ms) so it only fires on
/// a genuine hang, never on ordinary latency jitter; deployments tighten it
/// via `with_inference_deadline_ms` / `PARKO_INFERENCE_DEADLINE_MS`.
///
/// NOTE (#773 F1): this bounds only the command parko EMITS — on breach the loop
/// publishes STOP and escalates posture (F2). The base controller consuming
/// `cmd_vel` MUST additionally dead-man a silent command stream to STOP within
/// this budget (else it would hold a pre-hang MOVING twist live across the hang).
/// See `AOU-ACTUATION-DEADMAN-001` in `docs/safety/ASSUMPTIONS_OF_USE.md`.
///
/// # FTTI budget derivation (#794 F1) — DRAFT, pending safety-owner ratify
///
/// This deadline is one term in the Fault-Tolerant Time Interval (FTTI) for the
/// "backend wedge → moving ego" hazard: the total wall-clock from the backend
/// ceasing to return until the vehicle reaches the MRC (full stop) must not
/// exceed the hazard's time-to-harm `T_harm`. The chain is
///
/// ```text
///   T_ftti = t_detect + t_propagate + t_actuate + t_decel   ≤   T_harm
/// ```
///
/// where, for the parko path:
/// - `t_detect` = THIS deadline — the bound on how long `tick` waits for a wedged
///   backend before it publishes STOP. (≤ 1000 ms today.)
/// - `t_propagate` = drain-loop + transport latency from the STOP command to the
///   base controller (bounded by the tick period + DDS/QoS).
/// - `t_actuate` = base-controller dead-man reaction (AOU-ACTUATION-DEADMAN-001) —
///   it must STOP on a silent `cmd_vel` within this same budget.
/// - `t_decel` = kinematic stopping time from the pre-hang speed under the class
///   MRC decel profile (`contract_for` / `mrc_fallback_for`).
///
/// To DERIVE (not merely bound) this default, the safety owner supplies the
/// per-class empirical inputs — `T_harm` for the design ODD, the measured
/// `t_propagate`/`t_actuate`, and the MRC decel — and solves for the admissible
/// `t_detect`; the deadline is then set to `min(that, current generous default)`.
/// Those inputs are NOT asserted here: this comment records the decomposition
/// FORM so the number has a home in the safety case, and the empirical values +
/// the ratified `t_detect` remain a signed-off safety-engineering deliverable.
/// Until then the value is unchanged — the "generous 20×-tick" bound above
/// stands as a conservative placeholder, never a validated FTTI allocation.
/// It is now DERIVED (`DEFAULT_TICK_PERIOD_MS × DEFAULT_DEADLINE_TICK_MULTIPLE`
/// = 50 × 20 = 1000 ms) rather than a bare literal, so the placeholder can only
/// be changed by moving the tick rate or the ratified multiple — not by an
/// unrelated edit that quietly decouples it from the loop it is protecting.
pub const DEFAULT_INFERENCE_DEADLINE_MS: u64 =
    DEFAULT_TICK_PERIOD_MS * DEFAULT_DEADLINE_TICK_MULTIPLE;

/// WS-0.4 F6 — sanity CEILING on the per-tick inference deadline, ms. The
/// deadline is the loop's only defence against an indefinite backend hang, so a
/// value large enough to be a de-facto disable (`u64::MAX`, a 10-year timeout)
/// silently defeats the "cannot be disabled" contract. `with_inference_deadline_ms`
/// clamps to `[1, DEADLINE_CEILING_MS]` (60 s — comfortably above any legitimate
/// backend warm-up, far below "never").
pub const DEADLINE_CEILING_MS: u64 = 60_000;

// #794 F1 — compile-time invariants coupling the derived deadline to the loop it
// protects. These are `const assert`s (they fail the BUILD, not a test run), so a
// future edit that decouples the deadline from the tick period — or drifts it off
// the documented 1000 ms placeholder, or above the sanity ceiling — cannot compile.
const _: () = assert!(
    DEFAULT_INFERENCE_DEADLINE_MS == DEFAULT_TICK_PERIOD_MS * DEFAULT_DEADLINE_TICK_MULTIPLE,
    "the default deadline must stay a fixed multiple of the tick period",
);
const _: () = assert!(
    DEFAULT_INFERENCE_DEADLINE_MS == 1_000,
    "the derived default must still equal the documented 20×-tick placeholder; \
     changing it is a ratified safety-case edit, not an accident",
);
const _: () = assert!(
    DEFAULT_INFERENCE_DEADLINE_MS <= DEADLINE_CEILING_MS,
    "the default deadline must sit under the sanity ceiling",
);

// --- WS-0.4 F2: deadline-breach → posture escalation, with hysteresis --------
//
// A backend hang is a serious platform-health event (wedged driver / deadlocked
// EP). Per-tick it already fails closed to a stopped command, but before this
// the fault never reached the POSTURE layer: the fleet stayed Nominal, no
// watchdog counted repeated breaches toward LockedOut, and the instant the
// straggler cleared the vehicle re-accelerated with zero confirmation. This is a
// leaky-bucket escalator (mirroring the comparator's divergence accumulator so
// the two fault-escalators read the same): each breach adds `INC`, each healthy
// tick drains `DECAY`. Any non-zero accumulator recommends `Degraded`; reaching
// `LOCKOUT_LEVEL` (three consecutive breaches) recommends `LockedOut`. The drain
// is the recovery hysteresis — a single breach holds `Degraded` for
// `INC / DECAY` = 3 healthy ticks (the same confirmation-streak discipline
// `ControlLoop` uses), so a backend flapping at ~deadline period stays escalated
// instead of oscillating move/stop/move at Nominal.

/// Accumulator increment per deadline breach (or while-hung tick).
const DEADLINE_BREACH_INC: u32 = 3;
/// Accumulator decrement per healthy (within-deadline) tick.
const DEADLINE_BREACH_DECAY: u32 = 1;
/// Accumulator saturation ceiling (bounds the drain time after a breach storm).
const DEADLINE_BREACH_CEILING: u32 = 12;
/// Accumulator level at/above which the loop recommends `LockedOut`
/// (= three consecutive breaches with no intervening recovery).
const DEADLINE_LOCKOUT_LEVEL: u32 = 9;

/// The join handle of an in-flight (possibly hung) inference task. The
/// blocking task cannot be cancelled — `spawn_blocking` work holds an OS
/// thread until it returns — so on deadline breach the handle is parked
/// here and polled for completion on later ticks instead of being dropped
/// (a dropped handle would leave the straggler untracked and let every
/// subsequent tick stack a fresh blocking task onto a wedged backend).
type InFlightInference = task::JoinHandle<(Result<TensorBatch<'static>, BackendError>, u64)>;

/// Thresholds for degraded-mode detection.
///
/// TODO: expose externally or load from config.
#[derive(Debug, Clone)]
pub struct DegradationThresholds {
    pub max_inference_latency_ms: u64,
    pub max_jitter_ms: f64,
    pub max_frame_age_ms: u64,
    pub max_linear_velocity_mps: f64,
}

impl Default for DegradationThresholds {
    fn default() -> Self {
        Self {
            max_inference_latency_ms: 150,
            max_jitter_ms: 25.0,
            max_frame_age_ms: 100,
            max_linear_velocity_mps: 1.5,
        }
    }
}

/// Inference loop with one-tick-delayed actuator publication.
///
/// NOTE: This contains a placeholder degraded-mode policy.
/// Real physical envelope enforcement belongs in the KirraGovernor.
pub struct InferenceLoop<B: InferenceBackend> {
    backend: Arc<B>,
    model: Arc<ModelHandle>,
    actuator_tx: mpsc::Sender<ControlCommand>,
    last_validated_command: Option<ControlCommand>,
    last_frame_id: Option<u64>,
    dropped_frame_counter: u64,
    jitter_tracker: CumulativeJitterEvaluator,
    thresholds: DegradationThresholds,
    cached_capabilities: BackendCapabilities,
    cached_descriptor: BackendDescriptor,
    governor: Option<Box<dyn SafetyGovernor>>,
    tick_period_s: f64,
    /// Optional SDK-free audit sink (L5). Default `None` → no records emitted
    /// (byte-identical behaviour). When set, the decision path reports governor
    /// overrides and non-finite faults through the `AuditClient` trait, keeping
    /// it independent of any concrete (e.g. SDK-backed) audit implementation.
    audit: Option<Arc<dyn AuditClient>>,
    /// WS-0.4 — per-tick inference deadline, ms (always on; default
    /// `DEFAULT_INFERENCE_DEADLINE_MS`). Exceeding it fails the tick closed
    /// to a stopped command instead of stalling the loop.
    inference_deadline_ms: u64,
    /// WS-0.4 — the watchdog state for a backend that blew its deadline:
    /// the still-running straggler task. While `Some` and unfinished, ticks
    /// fail fast to MRC without spawning more inference; once it finishes,
    /// its (stale) result is reaped and discarded and normal operation
    /// resumes.
    hung_inference: Option<InFlightInference>,
    /// WS-0.4 F2 — leaky-bucket accumulator of recent inference-deadline breaches.
    /// Drives `recommended_posture` (Degraded while non-zero, LockedOut at
    /// `DEADLINE_LOCKOUT_LEVEL`), so a hang escalates the FLEET posture with
    /// recovery hysteresis, not just this tick's command.
    deadline_breach_acc: u32,
}

fn capabilities_precision(caps: &BackendCapabilities) -> PrecisionMode {
    if caps.supports_int8 {
        PrecisionMode::INT8
    } else if caps.supports_fp16 {
        PrecisionMode::FP16
    } else {
        PrecisionMode::FP32
    }
}

fn descriptor_vendor(d: &BackendDescriptor) -> &'static str {
    match d {
        BackendDescriptor::Cpu => "ort-cpu",
        BackendDescriptor::Cuda => "cuda",
        BackendDescriptor::TensorRT => "tensorrt",
        BackendDescriptor::QualcommQnn => "qnn",
        BackendDescriptor::TiTidl => "ti-tidl",
        BackendDescriptor::IntelOpenVino => "openvino",
        BackendDescriptor::AmdVitis => "amd-vitis",
    }
}

impl<B: InferenceBackend + 'static> InferenceLoop<B> {
    pub fn new(
        backend: Arc<B>,
        model: ModelHandle,
        actuator_tx: mpsc::Sender<ControlCommand>,
    ) -> Self {
        let cached_capabilities = backend.capabilities();
        let cached_descriptor = backend.descriptor();
        Self {
            backend,
            model: Arc::new(model),
            actuator_tx,
            last_validated_command: None,
            last_frame_id: None,
            dropped_frame_counter: 0,
            jitter_tracker: CumulativeJitterEvaluator::new(),
            thresholds: DegradationThresholds::default(),
            cached_capabilities,
            cached_descriptor,
            governor: None,
            // Seeded from the same constant the deadline derives from (#794 F1),
            // so the tick rate has one source of truth.
            tick_period_s: DEFAULT_TICK_PERIOD_MS as f64 / 1000.0,
            audit: None,
            inference_deadline_ms: DEFAULT_INFERENCE_DEADLINE_MS,
            hung_inference: None,
            deadline_breach_acc: 0,
        }
    }

    /// WS-0.4 — set the per-tick inference deadline (ms). Clamped to
    /// `[1, DEADLINE_CEILING_MS]`: zero would MRC every tick (fail-closed but a
    /// misconfiguration), and a value large enough to be a de-facto disable
    /// (`u64::MAX`) would silently defeat the "cannot be disabled" contract — a
    /// backend hang must never stall the loop indefinitely (#773 F6).
    ///
    /// RUNTIME REQUIREMENT (#773 F4): `tick` arms a `tokio::time::timeout`, so it
    /// must run on a Tokio runtime with the TIME DRIVER enabled (`enable_time()` /
    /// `enable_all()`) — on a time-less `current_thread` runtime the first tick
    /// panics ("time driver not enabled"). Note also that `start_paused` changes
    /// timeout semantics: the paused clock auto-advances while the runtime is idle,
    /// but the inference runs on a real-time `spawn_blocking` thread, so whether
    /// the join or the auto-advanced timer wins is timing-dependent. Tests that
    /// need real wall-clock deadline behaviour should use real time
    /// (`start_paused = false`), as the WS-0.4 tick tests do.
    #[must_use]
    pub fn with_inference_deadline_ms(mut self, deadline_ms: u64) -> Self {
        self.inference_deadline_ms = deadline_ms.clamp(1, DEADLINE_CEILING_MS);
        self
    }

    /// WS-0.4 F2 — record a deadline breach (or a while-hung tick): charge the
    /// leaky-bucket accumulator that drives `recommended_posture`.
    fn record_deadline_breach(&mut self) {
        self.deadline_breach_acc =
            (self.deadline_breach_acc + DEADLINE_BREACH_INC).min(DEADLINE_BREACH_CEILING);
    }

    /// WS-0.4 F2 — record a healthy (within-deadline) tick: drain the
    /// accumulator by `DECAY`. The drain IS the recovery hysteresis — the
    /// posture recommendation stays escalated until the bucket empties.
    fn record_deadline_healthy(&mut self) {
        self.deadline_breach_acc = self
            .deadline_breach_acc
            .saturating_sub(DEADLINE_BREACH_DECAY);
    }

    /// WS-0.4 F2 — the posture the deadline watchdog recommends from its breach
    /// history: `LockedOut` once persistent (`>= DEADLINE_LOCKOUT_LEVEL`),
    /// `Degraded` while any recent breach is still draining, else `Nominal`.
    #[must_use]
    fn deadline_health_posture(&self) -> SafetyPosture {
        if self.deadline_breach_acc >= DEADLINE_LOCKOUT_LEVEL {
            SafetyPosture::LockedOut
        } else if self.deadline_breach_acc > 0 {
            SafetyPosture::Degraded
        } else {
            SafetyPosture::Nominal
        }
    }

    /// Attach an [`AuditClient`] so the decision path records governor overrides
    /// and non-finite faults to a caller-chosen audit sink. Default: none → no
    /// records emitted (byte-identical). The SDK-free trait keeps the decision
    /// path independent of the verifier crate (the concrete sink is injected).
    #[must_use]
    pub fn with_audit_client(mut self, audit: Arc<dyn AuditClient>) -> Self {
        self.audit = Some(audit);
        self
    }

    /// Attach a safety governor to this loop. The governor's evaluation
    /// takes precedence over the built-in degraded-mode clamp when a governor
    /// is present; the built-in clamp is only active when no governor is set.
    pub fn with_governor(mut self, governor: impl SafetyGovernor + 'static) -> Self {
        self.governor = Some(Box::new(governor));
        self
    }

    /// The posture this loop RECOMMENDS to the fleet, the MORE RESTRICTIVE of two
    /// independent fault-escalators (#773 F2): the attached governor's own
    /// recommendation (e.g. a redundancy comparator escalating on persistent
    /// divergence; `Nominal` when no governor is set), and the DEADLINE watchdog's
    /// breach history (`Degraded` while a recent hang is still draining,
    /// `LockedOut` once persistent — see `deadline_health_posture`).
    ///
    /// The tick driver reads this each cycle and escalates the effective posture
    /// with it, so BOTH a governor disagreement AND a backend hang drive the fleet
    /// posture, not just this tick's clamp. Before F2 the deadline breach fed only
    /// this tick's stopped command; the fleet stayed Nominal and re-accelerated the
    /// instant the straggler cleared.
    #[must_use]
    pub fn recommended_posture(&self) -> SafetyPosture {
        let governor = self
            .governor
            .as_ref()
            .map_or(SafetyPosture::Nominal, |g| g.recommended_posture());
        governor.escalate(self.deadline_health_posture())
    }

    /// Record a stop imposed outside inference (sensor gap, expired result or
    /// publication veto). The next tick must both flush zero and evaluate its
    /// proposal against a stopped command, never a superseded moving one.
    pub fn record_external_stop(&mut self) {
        let now = crate::sensor::current_time_ms();
        self.last_validated_command = Some(ControlCommand::stopped(now));
    }

    /// Set the tick period (used for time-delta calculations passed to
    /// the safety governor). Defaults to `DEFAULT_TICK_PERIOD_MS` (50 ms, 20 Hz).
    pub fn with_tick_period(mut self, tick_period_s: f64) -> Self {
        self.tick_period_s = tick_period_s;
        self
    }

    pub async fn tick(
        &mut self,
        current_frame: SensorFrame,
        posture: SafetyPosture,
    ) -> Result<PostureSnapshot, String> {
        let loop_start_ms = crate::sensor::current_time_ms();

        // Flush previously validated command (frame N-1).
        if let Some(ref cmd) = self.last_validated_command {
            self.actuator_tx
                .send(cmd.clone())
                .await
                .map_err(|e| format!("actuator channel closed: {}", e))?;
        }

        // Track dropped frames.
        if let Some(prev) = self.last_frame_id {
            if current_frame.frame_id > prev + 1 {
                let gap = current_frame.frame_id - prev - 1;
                self.dropped_frame_counter = self.dropped_frame_counter.saturating_add(gap);
            }
        }
        self.last_frame_id = Some(current_frame.frame_id);

        // Frame age + payload size.
        let frame_age_ms = loop_start_ms.saturating_sub(current_frame.timestamp_ms);
        let tensor_payload_bytes = current_frame
            .payload
            .named_tensors
            .values()
            .map(|s| std::mem::size_of_val(s.as_slice()))
            .sum();

        // WS-0.4 watchdog — a previous inference that blew its deadline may
        // still be running (a blocking task cannot be cancelled). While it
        // is, fail fast to MRC WITHOUT spawning more inference: each extra
        // spawn onto a wedged backend would leak another blocking-pool
        // thread, and its answer would be for a stale frame anyway. Once the
        // straggler finishes, reap and DISCARD its output (it answers a
        // frame that is no longer current) and resume normal inference.
        if let Some(straggler) = self.hung_inference.take() {
            if straggler.is_finished() {
                // A clean straggler result is discarded (stale frame); a
                // JoinError means the blocking task PANICKED or was aborted
                // — a backend-health signal worth auditing, not swallowing.
                if let Err(e) = straggler.await {
                    if let Some(a) = &self.audit {
                        a.record_fault(FaultRecord {
                            tick_ms: loop_start_ms,
                            code: "inference_worker_join_failure",
                            detail: format!(
                                "deadline straggler died instead of returning \
                                 (panic/abort in the blocking inference task): {e}"
                            ),
                            posture,
                        });
                    }
                }
            } else {
                self.hung_inference = Some(straggler);
                self.last_validated_command = Some(ControlCommand::stopped(loop_start_ms));
                // WS-0.4 F2: a while-hung tick is a continuing breach — keep the
                // posture escalated (and drive it toward LockedOut on persistence).
                self.record_deadline_breach();
                // The onset was audited on the deadline tick; while-hung
                // ticks stay quiet (a 20 Hz loop would flood the ledger) —
                // the degraded MRC snapshots are the ongoing record.
                return Ok(self.deadline_mrc_snapshot(
                    current_frame.frame_id,
                    loop_start_ms,
                    frame_age_ms,
                    tensor_payload_bytes,
                ));
            }
        }

        let backend_ref = Arc::clone(&self.backend);
        let model_handle = Arc::clone(&self.model);
        let payload = current_frame.payload;

        // Inference on blocking thread, bounded by the WS-0.4 per-tick
        // deadline. On breach the handle is parked in `hung_inference` (see
        // the watchdog above) and the tick fails closed to a stopped command
        // — the loop keeps ticking and publishing MRC instead of stalling.
        let mut in_flight: InFlightInference = task::spawn_blocking(move || {
            let start = std::time::Instant::now();
            let out = backend_ref.run(&model_handle, &payload);
            let elapsed = start.elapsed().as_millis() as u64;
            (out, elapsed)
        });
        let joined = match tokio::time::timeout(
            std::time::Duration::from_millis(self.inference_deadline_ms),
            &mut in_flight,
        )
        .await
        {
            Ok(join_result) => join_result,
            Err(_elapsed) => {
                if let Some(a) = &self.audit {
                    a.record_fault(FaultRecord {
                        tick_ms: loop_start_ms,
                        code: "inference_deadline_exceeded",
                        detail: format!(
                            "backend did not return within the {} ms per-tick \
                             inference deadline; failing closed to MRC and \
                             watchdogging the straggler",
                            self.inference_deadline_ms
                        ),
                        posture,
                    });
                }
                self.hung_inference = Some(in_flight);
                // WS-0.4 F2: escalate the fleet posture on the breach, with
                // recovery hysteresis (the accumulator drains over healthy ticks).
                self.record_deadline_breach();
                // The next flush must carry a STOP, not the pre-hang command
                // (fail-closed: after a hang the governor's `previous` is a
                // stop, so Degraded's no-re-initiation gate holds at zero).
                self.last_validated_command = Some(ControlCommand::stopped(loop_start_ms));
                return Ok(self.deadline_mrc_snapshot(
                    current_frame.frame_id,
                    loop_start_ms,
                    frame_age_ms,
                    tensor_payload_bytes,
                ));
            }
        };
        // WS-0.4 F2: the inference returned WITHIN the deadline (it did not hang) —
        // drain the breach accumulator one step. This is the recovery hysteresis:
        // after a hang, several consecutive healthy ticks are required before the
        // posture recommendation relaxes from Degraded back to Nominal. A
        // non-finite / backend-error result still counts as "not a hang" (it
        // returned): the deadline watchdog governs stalls, not output validity.
        self.record_deadline_healthy();

        // WS-0.4 F3: EVERY fault exit must leave `last_validated_command` a STOP,
        // not the pre-fault MOVING command. `tick` flushes `last_validated_command`
        // at the START of the next tick (one-tick-delayed publication), so a fault
        // path that returns without re-stamping causes the loop to re-flush the
        // last moving command on `actuator_tx` every subsequent tick — at 20 Hz
        // indefinitely while the fault persists. The deadline path already stamps
        // stop; the join-error, backend-error, and non-finite paths must too.
        let (output_tensors, inference_latency_ms) = match joined {
            Ok(v) => v,
            Err(e) => {
                self.last_validated_command = Some(ControlCommand::stopped(loop_start_ms));
                return Err(format!("inference worker join failure: {}", e));
            }
        };

        let processed_outputs = match output_tensors {
            Ok(v) => v,
            Err(e) => {
                self.last_validated_command = Some(ControlCommand::stopped(loop_start_ms));
                return Err(format!("backend inference error: {}", e));
            }
        };

        // Jitter update.
        self.jitter_tracker.update(inference_latency_ms);
        let rolling_jitter_ms = self.jitter_tracker.std_dev_ms();

        // Thermal probe.
        let thermal_state_opt = self.probe_platform_thermals();

        // Parse inference outputs. Non-finite values (NaN, Inf) are caught by
        // parse_inference_to_command; treat them as a recoverable degraded
        // condition and return a safe stopped snapshot rather than propagating
        // the error and crashing the loop.
        let proposed_cmd = match self.parse_inference_to_command(&processed_outputs, loop_start_ms)
        {
            Ok(cmd) => cmd,
            Err(parse_err) => {
                // Non-finite (NaN/Inf) inference output → fail-closed stopped
                // command. Audit it as a decision-path fault before returning.
                if let Some(a) = &self.audit {
                    a.record_fault(FaultRecord {
                        tick_ms: loop_start_ms,
                        code: "nonfinite_command",
                        detail: parse_err,
                        posture,
                    });
                }
                let telemetry = RuntimeTelemetry {
                    inference_latency_ms,
                    rolling_jitter_ms,
                    dropped_frames: self.dropped_frame_counter,
                    thermal_state: thermal_state_opt.unwrap_or(ThermalState::Normal),
                    frame_age_ms,
                    tensor_payload_bytes,
                    backend_precision: capabilities_precision(&self.cached_capabilities),
                    backend_vendor: std::borrow::Cow::Borrowed(descriptor_vendor(
                        &self.cached_descriptor,
                    )),
                };
                // WS-0.4 F3: re-stamp STOP so the next tick's flush does not
                // re-send the pre-fault MOVING command while the model keeps
                // emitting non-finite output.
                self.last_validated_command = Some(ControlCommand::stopped(loop_start_ms));
                return Ok(PostureSnapshot {
                    frame_id: current_frame.frame_id,
                    active_command: ControlCommand::stopped(loop_start_ms),
                    telemetry,
                    active_state_degraded: true,
                });
            }
        };

        // If a safety governor is configured, evaluate the proposed command.
        // The governor's decision takes precedence over the built-in
        // degraded-mode clamp below; the built-in clamp remains as a fallback
        // for callers without a governor.
        let proposed_cmd = if let Some(ref governor) = self.governor {
            let action = governor.evaluate(
                &proposed_cmd,
                self.last_validated_command.as_ref(),
                self.tick_period_s,
                posture,
            );
            // Compute the audit inputs ONLY when a client is attached AND the
            // governor actually overrode (`override_reason` is `None` for Allow),
            // so the hot path is byte-identical when auditing is disabled — nothing
            // here runs if `self.audit` is `None`. Captured BEFORE the match
            // consumes `action`; the proposal fields are Copy reads.
            let audit_override = self.audit.as_ref().and_then(|client| {
                override_reason(&action).map(|reason| {
                    (
                        client,
                        reason,
                        proposed_cmd.linear_velocity,
                        proposed_cmd.angular_velocity,
                    )
                })
            });
            let commanded = match action {
                EnforcementAction::Allow => proposed_cmd,
                EnforcementAction::ClampLinearVelocity(v) => ControlCommand {
                    linear_velocity: v,
                    angular_velocity: proposed_cmd.angular_velocity,
                    timestamp_ms: proposed_cmd.timestamp_ms,
                },
                EnforcementAction::ClampAngularVelocity(v) => ControlCommand {
                    linear_velocity: proposed_cmd.linear_velocity,
                    angular_velocity: v,
                    timestamp_ms: proposed_cmd.timestamp_ms,
                },
                // Multi-axis safe envelope. Each `Some` axis overrides the
                // proposed value; each `None` axis is left at the proposed
                // value (unconstrained on this tick). This is NOT a stop —
                // a `Deny` is still required for a full hard stop.
                EnforcementAction::ClampMotion { linear, angular } => ControlCommand {
                    linear_velocity: linear.unwrap_or(proposed_cmd.linear_velocity),
                    angular_velocity: angular.unwrap_or(proposed_cmd.angular_velocity),
                    timestamp_ms: proposed_cmd.timestamp_ms,
                },
                EnforcementAction::Deny { reason: _ } => {
                    ControlCommand::stopped(proposed_cmd.timestamp_ms)
                }
            };
            // Audit the override (the governor changed the doer's command). Sparse
            // and safety-relevant; `Allow` is the common no-op and was already
            // filtered out above (so `audit_override` is `None` for it).
            if let Some((client, reason, ml_lin, ml_ang)) = audit_override {
                client.record_override(OverrideRecord {
                    tick_ms: loop_start_ms,
                    reason,
                    proposed_linear_mps: ml_lin,
                    proposed_angular_rps: ml_ang,
                    commanded_linear_mps: commanded.linear_velocity,
                    commanded_angular_rps: commanded.angular_velocity,
                    posture,
                });
            }
            commanded
        } else {
            proposed_cmd
        };

        // Degraded-mode detection.
        let mut degraded = false;
        let t = &self.thresholds;

        if inference_latency_ms > t.max_inference_latency_ms {
            degraded = true;
        }
        if rolling_jitter_ms > t.max_jitter_ms {
            degraded = true;
        }
        if frame_age_ms > t.max_frame_age_ms {
            degraded = true;
        }
        if matches!(thermal_state_opt, Some(ThermalState::Critical)) {
            degraded = true;
        }

        // Clamp-only degraded mode — skipped when a governor is attached
        // because the governor's decision already constrains the command.
        let sanitized_command = if degraded && self.governor.is_none() {
            // #693: clamp the MAGNITUDE. `.min(max)` bounded only the forward
            // direction, so a large REVERSE command (e.g. -65 m/s) passed through
            // unclamped. Bound both directions to ±max_linear_velocity_mps. Use
            // `.max(-bound).min(bound)` rather than `f64::clamp` so the degraded
            // fallback keeps the original `.min`'s NaN-tolerant, panic-free
            // behaviour (clamp panics if the bound is NaN). Real physical-envelope
            // enforcement is the attached KirraGovernor, used when present; this is
            // only the governorless fallback.
            let bound = t.max_linear_velocity_mps;
            let clamped_linear = proposed_cmd.linear_velocity.max(-bound).min(bound);
            ControlCommand {
                linear_velocity: clamped_linear,
                angular_velocity: proposed_cmd.angular_velocity,
                timestamp_ms: loop_start_ms,
            }
        } else {
            proposed_cmd
        };

        self.last_validated_command = Some(sanitized_command.clone());

        let telemetry = RuntimeTelemetry {
            inference_latency_ms,
            rolling_jitter_ms,
            dropped_frames: self.dropped_frame_counter,
            thermal_state: thermal_state_opt.unwrap_or(ThermalState::Normal),
            frame_age_ms,
            tensor_payload_bytes,
            backend_precision: capabilities_precision(&self.cached_capabilities),
            backend_vendor: std::borrow::Cow::Borrowed(descriptor_vendor(&self.cached_descriptor)),
        };

        Ok(PostureSnapshot {
            frame_id: current_frame.frame_id,
            active_command: sanitized_command,
            telemetry,
            active_state_degraded: degraded,
        })
    }

    /// WS-0.4 — the fail-closed snapshot for a tick whose inference blew the
    /// deadline (or was skipped because a straggler is still hung): a stopped
    /// command, degraded. `inference_latency_ms` reports the DEADLINE — no
    /// true measurement exists (the work never finished), and the exhausted
    /// budget is the honest lower bound; it also keeps the value above
    /// `max_inference_latency_ms` so downstream latency triage agrees with
    /// the degraded flag. The jitter tracker is NOT updated (no measurement).
    fn deadline_mrc_snapshot(
        &self,
        frame_id: u64,
        loop_start_ms: u64,
        frame_age_ms: u64,
        tensor_payload_bytes: usize,
    ) -> PostureSnapshot {
        let telemetry = RuntimeTelemetry {
            inference_latency_ms: self.inference_deadline_ms,
            rolling_jitter_ms: self.jitter_tracker.std_dev_ms(),
            dropped_frames: self.dropped_frame_counter,
            thermal_state: self
                .probe_platform_thermals()
                .unwrap_or(ThermalState::Normal),
            frame_age_ms,
            tensor_payload_bytes,
            backend_precision: capabilities_precision(&self.cached_capabilities),
            backend_vendor: std::borrow::Cow::Borrowed(descriptor_vendor(&self.cached_descriptor)),
        };
        PostureSnapshot {
            frame_id,
            active_command: ControlCommand::stopped(loop_start_ms),
            telemetry,
            active_state_degraded: true,
        }
    }

    fn parse_inference_to_command(
        &self,
        outputs: &TensorBatch,
        ts: u64,
    ) -> Result<ControlCommand, String> {
        let linear = outputs
            .named_tensors
            .get("cmd_vel_linear")
            .and_then(|v| v.as_slice().first())
            .copied()
            .unwrap_or(0.0) as f64;

        let angular = outputs
            .named_tensors
            .get("cmd_vel_angular")
            .and_then(|v| v.as_slice().first())
            .copied()
            .unwrap_or(0.0) as f64;

        if !linear.is_finite() || !angular.is_finite() {
            return Err(format!(
                "non-finite command values: linear={}, angular={}",
                linear, angular
            ));
        }

        Ok(ControlCommand {
            linear_velocity: linear,
            angular_velocity: angular,
            timestamp_ms: ts,
        })
    }

    fn probe_platform_thermals(&self) -> Option<ThermalState> {
        let content = std::fs::read_to_string("/sys/class/thermal/thermal_zone0/temp").ok()?;
        let temp_raw = content.trim().parse::<i32>().ok()?;
        let temp_c = temp_raw / 1000;

        Some(if temp_c >= 80 {
            ThermalState::Critical
        } else if temp_c >= 65 {
            ThermalState::Warning
        } else {
            ThermalState::Normal
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{BackendError, InferenceBackend, PrecisionMode, TensorStorage};
    use crate::sensor::SensorStream;
    use proptest::prelude::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct TestBackend;

    impl InferenceBackend for TestBackend {
        fn load_model(&self, _: &str) -> Result<ModelHandle, BackendError> {
            let mut inputs = HashMap::new();
            inputs.insert("image_input".to_string(), vec![1, 3, 224, 224]);
            Ok(ModelHandle {
                model_id: "test".to_string(),
                input_shapes: inputs,
                output_shapes: HashMap::new(),
                expected_precision: PrecisionMode::FP32,
            })
        }

        fn run(
            &self,
            _: &ModelHandle,
            _: &TensorBatch,
        ) -> Result<TensorBatch<'static>, BackendError> {
            // Force degraded mode by exceeding latency threshold.
            std::thread::sleep(std::time::Duration::from_millis(200));

            let mut map = HashMap::new();
            map.insert(
                "cmd_vel_linear".to_string(),
                TensorStorage::Owned(vec![65.0]),
            );
            map.insert(
                "cmd_vel_angular".to_string(),
                TensorStorage::Owned(vec![0.0]),
            );
            Ok(TensorBatch {
                named_tensors: map,
                metadata: HashMap::new(),
            })
        }
    }

    /// Like `TestBackend` but emits a large NEGATIVE (reverse) command — the
    /// geometry #693 is about. Also exceeds the latency threshold to force
    /// degraded mode so the built-in clamp activates.
    struct ReverseTestBackend;

    impl InferenceBackend for ReverseTestBackend {
        fn load_model(&self, _: &str) -> Result<ModelHandle, BackendError> {
            let mut inputs = HashMap::new();
            inputs.insert("image_input".to_string(), vec![1, 3, 224, 224]);
            Ok(ModelHandle {
                model_id: "reverse-test".to_string(),
                input_shapes: inputs,
                output_shapes: HashMap::new(),
                expected_precision: PrecisionMode::FP32,
            })
        }

        fn run(
            &self,
            _: &ModelHandle,
            _: &TensorBatch,
        ) -> Result<TensorBatch<'static>, BackendError> {
            std::thread::sleep(std::time::Duration::from_millis(200)); // force degraded
            let mut map = HashMap::new();
            map.insert(
                "cmd_vel_linear".to_string(),
                TensorStorage::Owned(vec![-65.0]),
            );
            map.insert(
                "cmd_vel_angular".to_string(),
                TensorStorage::Owned(vec![0.0]),
            );
            Ok(TensorBatch {
                named_tensors: map,
                metadata: HashMap::new(),
            })
        }
    }

    struct SimpleStream {
        next_id: u64,
    }

    impl SensorStream for SimpleStream {
        fn next_frame(&mut self) -> Option<SensorFrame> {
            self.next_id += 1;
            Some(SensorFrame::new(
                self.next_id,
                TensorBatch {
                    named_tensors: HashMap::new(),
                    metadata: HashMap::new(),
                },
            ))
        }
    }

    use crate::safety::{EnforcementAction, SafetyGovernor, SafetyPosture};

    /// Test governor that always clamps linear velocity to 2.0 m/s.
    struct ClampToTwoGovernor;
    impl SafetyGovernor for ClampToTwoGovernor {
        fn evaluate(
            &self,
            proposed: &ControlCommand,
            _previous: Option<&ControlCommand>,
            _delta_time_s: f64,
            _posture: SafetyPosture,
        ) -> EnforcementAction {
            if proposed.linear_velocity > 2.0 {
                EnforcementAction::ClampLinearVelocity(2.0)
            } else {
                EnforcementAction::Allow
            }
        }
    }

    /// A governor that unconditionally stops the vehicle (linear = 0.0).
    /// Used to verify that an injected governor takes precedence over the
    /// built-in degraded-mode clamp — the clamp must not fire when a governor
    /// is present (ADL-002).
    struct ZeroGovernor;
    impl SafetyGovernor for ZeroGovernor {
        fn evaluate(
            &self,
            _proposed: &ControlCommand,
            _previous: Option<&ControlCommand>,
            _delta_time_s: f64,
            _posture: SafetyPosture,
        ) -> EnforcementAction {
            EnforcementAction::Deny {
                reason: "ZeroGovernor: all commands denied".to_string(),
            }
        }
    }

    /// PARK-001 acceptance: when a governor is injected, the built-in clamp
    /// must not fire. ZeroGovernor produces 0.0; the built-in ceiling (1.5)
    /// is above 0.0, so if both fired the result would be 1.5, not 0.0.
    #[tokio::test]
    async fn test_builtin_clamp_suppressed() {
        // TestBackend emits 65.0 m/s — above the 1.5 built-in clamp ceiling.
        let backend = Arc::new(TestBackend);
        let model = backend.load_model("").unwrap();
        let (tx, _rx) = mpsc::channel(4);

        let mut loop_engine = InferenceLoop::new(backend, model, tx).with_governor(ZeroGovernor);
        let mut stream = SimpleStream { next_id: 0 };

        // Tick 1: fills last_validated_command; nothing flushed to actuator yet.
        let _ = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();
        // Tick 2: ZeroGovernor denies the 65.0 m/s command → stopped (0.0).
        let snapshot = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();

        assert_eq!(
            snapshot.active_command.linear_velocity, 0.0,
            "ZeroGovernor must override the 65.0 m/s command; \
             built-in clamp must be suppressed when a governor is present"
        );
    }

    /// PARK-001 acceptance: without a governor, the built-in degraded-mode
    /// clamp caps linear velocity at max_linear_velocity_mps (1.5 m/s).
    /// TestBackend deliberately exceeds the inference-latency threshold (200ms
    /// sleep vs 150ms limit), forcing degraded mode so the clamp activates.
    #[tokio::test]
    async fn test_no_governor_uses_builtin_clamp() {
        let backend = Arc::new(TestBackend);
        let model = backend.load_model("").unwrap();
        let (tx, _rx) = mpsc::channel(4);

        // No governor attached.
        let mut loop_engine = InferenceLoop::new(backend, model, tx);
        let mut stream = SimpleStream { next_id: 0 };

        // Tick 1: fills last_validated_command.
        let _ = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();
        // Tick 2: 200ms inference latency trips degraded mode; clamp fires.
        let snapshot = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();

        assert!(
            snapshot.active_state_degraded,
            "TestBackend's 200ms latency must trigger degraded mode"
        );
        assert_eq!(
            snapshot.active_command.linear_velocity,
            DegradationThresholds::default().max_linear_velocity_mps,
            "Built-in clamp must cap the 65.0 m/s command at max_linear_velocity_mps"
        );
    }

    /// #693: the governorless built-in clamp must bound REVERSE commands too.
    /// `.min(max)` only capped the forward direction, so a -65 m/s command passed
    /// through unclamped. The magnitude clamp bounds it to -max_linear_velocity_mps.
    #[tokio::test]
    async fn test_builtin_clamp_bounds_reverse_velocity() {
        let backend = Arc::new(ReverseTestBackend);
        let model = backend.load_model("").unwrap();
        let (tx, _rx) = mpsc::channel(4);
        let mut loop_engine = InferenceLoop::new(backend, model, tx); // no governor
        let mut stream = SimpleStream { next_id: 0 };

        let _ = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();
        let snapshot = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();

        assert!(
            snapshot.active_state_degraded,
            "200ms latency must trigger degraded mode"
        );
        let bound = DegradationThresholds::default().max_linear_velocity_mps;
        assert_eq!(
            snapshot.active_command.linear_velocity, -bound,
            "the -65 m/s reverse command must be clamped to -max_linear_velocity_mps, not pass through"
        );
        assert!(
            snapshot.active_command.linear_velocity.abs() <= bound,
            "clamped reverse speed must be within the magnitude bound"
        );
    }

    #[tokio::test]
    async fn governor_clamps_command_before_degraded_logic() {
        let backend = Arc::new(TestBackend);
        let model = backend.load_model("").unwrap();
        let (tx, mut rx) = mpsc::channel(4);

        let mut loop_engine =
            InferenceLoop::new(backend, model, tx).with_governor(ClampToTwoGovernor);
        let mut stream = SimpleStream { next_id: 0 };

        let _ = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();
        let snapshot = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();

        assert_eq!(snapshot.active_command.linear_velocity, 2.0);

        let flushed = rx.recv().await.unwrap();
        assert_eq!(flushed.linear_velocity, 2.0);
    }

    /// L5 — an attached AuditClient records a governor override (and nothing else)
    /// when the governor changes the doer's command.
    #[tokio::test]
    async fn audit_client_records_governor_override() {
        use crate::audit::MockAuditClient;
        let backend = Arc::new(ConfigurableBackend { linear: 10.0 });
        let model = backend.load_model("").unwrap();
        let (tx, _rx) = mpsc::channel(4);
        let mock = Arc::new(MockAuditClient::new());

        let mut loop_engine = InferenceLoop::new(backend, model, tx)
            .with_governor(ClampToTwoGovernor)
            .with_audit_client(mock.clone());
        let mut stream = SimpleStream { next_id: 0 };

        let snap = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();
        assert_eq!(
            snap.active_command.linear_velocity, 2.0,
            "governor clamps 10 → 2"
        );

        let (decisions, overrides, faults, health) = mock.counts();
        assert_eq!(
            (decisions, faults, health),
            (0, 0, 0),
            "only an override should be recorded on a clamped tick"
        );
        assert_eq!(overrides, 1, "the governor override must be audited");
        let ov = &mock.overrides()[0];
        assert_eq!(ov.reason, "clamp_linear");
        assert_eq!(ov.proposed_linear_mps, 10.0);
        assert_eq!(ov.commanded_linear_mps, 2.0);
        assert_eq!(ov.posture, SafetyPosture::Nominal);
    }

    /// L5 — an attached AuditClient records a non-finite-inference fault and the
    /// loop still fail-closes to a stopped command.
    #[tokio::test]
    async fn audit_client_records_nonfinite_fault() {
        use crate::audit::MockAuditClient;
        let backend = Arc::new(ConfigurableBackend { linear: f32::NAN });
        let model = backend.load_model("").unwrap();
        let (tx, _rx) = mpsc::channel(4);
        let mock = Arc::new(MockAuditClient::new());

        let mut loop_engine =
            InferenceLoop::new(backend, model, tx).with_audit_client(mock.clone());
        let mut stream = SimpleStream { next_id: 0 };

        let snap = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();
        assert!(
            snap.active_state_degraded,
            "nonfinite output → degraded snapshot"
        );
        assert_eq!(snap.active_command.linear_velocity, 0.0, "fail-closed stop");

        let (decisions, overrides, faults, health) = mock.counts();
        assert_eq!((decisions, overrides, health), (0, 0, 0));
        assert_eq!(faults, 1, "the non-finite fault must be audited");
        assert_eq!(mock.faults()[0].code, "nonfinite_command");
    }

    #[tokio::test]
    async fn degraded_mode_clamps_overspeed_commands() {
        let backend = Arc::new(TestBackend);
        let model = backend.load_model("").unwrap();
        let (tx, mut rx) = mpsc::channel(4);

        let mut loop_engine = InferenceLoop::new(backend, model, tx);
        let mut stream = SimpleStream { next_id: 0 };

        // First tick: fills last_validated_command, sends nothing yet.
        let _ = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();

        // Second tick: sends previous command, computes a new clamped one.
        let snapshot = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();

        assert!(snapshot.active_state_degraded, "expected degraded mode");
        assert!(snapshot.active_command.linear_velocity <= 1.5);
        assert_eq!(snapshot.active_command.linear_velocity, 1.5);

        let flushed = rx.recv().await.unwrap();
        assert!(flushed.linear_velocity <= 1.5);
    }

    // ── WS-0.4: per-tick inference deadline + hung-backend watchdog ──────────

    /// Backend whose FIRST run hangs for `hang_ms` (real time) and returns a
    /// normal 0.5 m/s command on every later run. Models a wedged driver /
    /// EP stall that eventually clears. The hang is a BOUNDED sleep so the
    /// runtime's shutdown (which waits for blocking-pool threads) always
    /// completes — sized to dwarf the 50 ms test deadline (anti-flake slack)
    /// while keeping the suite fast.
    struct HangOnceBackend {
        hang_ms: u64,
        runs: std::sync::atomic::AtomicU32,
    }

    impl InferenceBackend for HangOnceBackend {
        fn load_model(&self, _: &str) -> Result<ModelHandle, BackendError> {
            Ok(ModelHandle {
                model_id: "hang-once".to_string(),
                input_shapes: HashMap::new(),
                output_shapes: HashMap::new(),
                expected_precision: PrecisionMode::FP32,
            })
        }
        fn run(
            &self,
            _: &ModelHandle,
            _: &TensorBatch,
        ) -> Result<TensorBatch<'static>, BackendError> {
            let n = self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                std::thread::sleep(std::time::Duration::from_millis(self.hang_ms));
            }
            let mut map = HashMap::new();
            map.insert(
                "cmd_vel_linear".to_string(),
                TensorStorage::Owned(vec![0.5_f32]),
            );
            map.insert(
                "cmd_vel_angular".to_string(),
                TensorStorage::Owned(vec![0.0_f32]),
            );
            Ok(TensorBatch {
                named_tensors: map,
                metadata: HashMap::new(),
            })
        }
    }

    /// THE WS-0.4 DoD TEST — "hung-backend test MRCs within budget":
    ///   tick 1: the backend hangs → the deadline MRCs the tick well before
    ///           the backend would have returned, audited as a fault;
    ///   tick 2: the straggler is still running → the watchdog fails fast to
    ///           MRC WITHOUT spawning another blocking task onto the wedged
    ///           backend (run count stays 1);
    ///   tick 3 (after the straggler clears): its stale result is discarded,
    ///           inference resumes, the loop is healthy again.
    #[tokio::test]
    async fn hung_backend_mrcs_within_budget_then_recovers() {
        use crate::audit::MockAuditClient;
        let backend = Arc::new(HangOnceBackend {
            hang_ms: 400,
            runs: std::sync::atomic::AtomicU32::new(0),
        });
        let model = backend.load_model("").unwrap();
        let (tx, _rx) = mpsc::channel(8);
        let mock = Arc::new(MockAuditClient::new());
        let mut loop_engine = InferenceLoop::new(Arc::clone(&backend), model, tx)
            .with_inference_deadline_ms(50)
            .with_audit_client(mock.clone());
        let mut stream = SimpleStream { next_id: 0 };

        // Tick 1 — deadline breach. Must return WITHIN BUDGET — strictly
        // before the 400 ms hang clears, so the timing itself proves the
        // DEADLINE cut the tick off, not the backend completing. (The 300 ms
        // assertion bound is slack for a loaded CI host, not the deadline.)
        let started = std::time::Instant::now();
        let snap = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(300),
            "the deadline must cut the hung backend off within budget; tick took {elapsed:?}"
        );
        assert_eq!(
            snap.active_command.linear_velocity, 0.0,
            "deadline breach → MRC stop"
        );
        assert!(
            snap.active_state_degraded,
            "deadline breach → degraded snapshot"
        );
        let faults = mock.faults();
        assert_eq!(faults.len(), 1, "the breach must be audited exactly once");
        assert_eq!(faults[0].code, "inference_deadline_exceeded");

        // Tick 2 — straggler still hung: MRC again, and NO new inference is
        // spawned (the watchdog half of WS-0.4: no blocking-thread pile-up).
        let snap2 = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();
        assert_eq!(snap2.active_command.linear_velocity, 0.0);
        assert!(snap2.active_state_degraded);
        assert_eq!(
            backend.runs.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "while hung, ticks must NOT stack more blocking tasks onto the wedged backend"
        );
        assert_eq!(
            mock.faults().len(),
            1,
            "while-hung ticks do not re-audit the onset"
        );

        // Let the straggler finish, then tick 3 — the stale result is reaped
        // and DISCARDED; fresh inference runs and the loop publishes it.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let snap3 = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();
        assert_eq!(
            backend.runs.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "after the straggler clears, inference must resume"
        );
        assert_eq!(
            snap3.active_command.linear_velocity, 0.5,
            "recovery tick publishes the fresh backend output, not the stale straggler result"
        );
        assert!(
            !snap3.active_state_degraded,
            "recovered loop is healthy again"
        );
    }

    /// WS-0.4 F2 — the deadline-breach posture escalator (leaky bucket) drives
    /// `recommended_posture` with recovery hysteresis and a persistent-breach
    /// LockedOut. Exercised directly (no real hangs) so the exact accumulator
    /// contract is pinned: one breach → Degraded, held for `INC/DECAY` = 3
    /// healthy ticks; three consecutive breaches → LockedOut.
    #[test]
    fn deadline_breach_accumulator_escalates_and_recovers_with_hysteresis() {
        let backend = Arc::new(ConfigurableBackend { linear: 1.0 });
        let model = backend.load_model("").unwrap();
        let (tx, _rx) = mpsc::channel(4);
        let mut engine = InferenceLoop::new(backend, model, tx);

        // Fresh loop: no breach history → Nominal.
        assert_eq!(engine.recommended_posture(), SafetyPosture::Nominal);

        // One breach → Degraded (acc = INC = 3).
        engine.record_deadline_breach();
        assert_eq!(
            engine.recommended_posture(),
            SafetyPosture::Degraded,
            "a single deadline breach must recommend Degraded"
        );

        // Recovery hysteresis: it stays Degraded for INC/DECAY = 3 healthy ticks,
        // clearing only when the bucket drains to 0.
        engine.record_deadline_healthy(); // 3 → 2
        assert_eq!(
            engine.recommended_posture(),
            SafetyPosture::Degraded,
            "still draining (2)"
        );
        engine.record_deadline_healthy(); // 2 → 1
        assert_eq!(
            engine.recommended_posture(),
            SafetyPosture::Degraded,
            "still draining (1)"
        );
        engine.record_deadline_healthy(); // 1 → 0
        assert_eq!(
            engine.recommended_posture(),
            SafetyPosture::Nominal,
            "recovered to Nominal only after the confirmation streak drained the bucket"
        );

        // Three consecutive breaches (no intervening recovery) → LockedOut.
        engine.record_deadline_breach(); // 3
        engine.record_deadline_breach(); // 6
        assert_eq!(
            engine.recommended_posture(),
            SafetyPosture::Degraded,
            "two breaches: still Degraded"
        );
        engine.record_deadline_breach(); // 9 == DEADLINE_LOCKOUT_LEVEL
        assert_eq!(
            engine.recommended_posture(),
            SafetyPosture::LockedOut,
            "three consecutive breaches must escalate to LockedOut"
        );
    }

    /// WS-0.4 F2 — the escalation is LIVE through the real tick path: a backend
    /// hang not only MRCs the tick's command but escalates `recommended_posture`
    /// to Degraded (the signal the tick driver feeds to the fleet posture),
    /// then relaxes back to Nominal after a recovery streak of healthy ticks.
    /// Before F2 a hang left the posture Nominal and re-accelerated instantly.
    #[tokio::test]
    async fn deadline_breach_escalates_recommended_posture_through_tick() {
        let backend = Arc::new(HangOnceBackend {
            hang_ms: 250,
            runs: std::sync::atomic::AtomicU32::new(0),
        });
        let model = backend.load_model("").unwrap();
        let (tx, _rx) = mpsc::channel(8);
        let mut engine =
            InferenceLoop::new(Arc::clone(&backend), model, tx).with_inference_deadline_ms(30);
        let mut stream = SimpleStream { next_id: 0 };

        assert_eq!(
            engine.recommended_posture(),
            SafetyPosture::Nominal,
            "healthy at start"
        );

        // Tick 1: the backend hangs → deadline breach → posture escalates.
        let _ = engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();
        assert_eq!(
            engine.recommended_posture(),
            SafetyPosture::Degraded,
            "a deadline breach must escalate the RECOMMENDED posture, not just the command"
        );

        // Let the straggler clear, then drive healthy ticks until the bucket
        // drains. The posture must NOT snap back on the first healthy tick
        // (hysteresis); it relaxes to Nominal only after the streak.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let mut recovered = false;
        for _ in 0..6 {
            let _ = engine
                .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
                .await
                .unwrap();
            if engine.recommended_posture() == SafetyPosture::Nominal {
                recovered = true;
                break;
            }
        }
        assert!(
            recovered,
            "the posture must relax to Nominal after a recovery streak of healthy ticks"
        );
    }

    /// #773 F6 — the deadline is clamped to a sanity ceiling so a `u64::MAX`
    /// (de-facto "disable") value can't silently defeat the always-on contract.
    #[test]
    fn deadline_is_clamped_to_sanity_ceiling() {
        let backend = Arc::new(ConfigurableBackend { linear: 1.0 });
        let model = backend.load_model("").unwrap();
        let (tx, _rx) = mpsc::channel(1);
        let engine = InferenceLoop::new(backend, model, tx).with_inference_deadline_ms(u64::MAX);
        assert_eq!(
            engine.inference_deadline_ms, DEADLINE_CEILING_MS,
            "an absurd deadline must clamp to the ceiling, never act as a disable"
        );
    }

    /// #794 F1 — a freshly-built loop ticks at `DEFAULT_TICK_PERIOD_MS` and carries
    /// the derived default deadline: the constant is the single source of truth for
    /// the rate, and the deadline follows it. (The const relationships themselves —
    /// deadline == multiple × tick period, == 1000 ms, ≤ ceiling — are enforced at
    /// COMPILE time by the `const assert`s beside the constant definitions.)
    #[test]
    fn deadline_default_is_the_documented_tick_multiple() {
        let backend = Arc::new(ConfigurableBackend { linear: 1.0 });
        let model = backend.load_model("").unwrap();
        let (tx, _rx) = mpsc::channel(1);
        let engine = InferenceLoop::new(backend, model, tx);
        assert_eq!(
            engine.inference_deadline_ms, DEFAULT_INFERENCE_DEADLINE_MS,
            "a fresh loop carries the derived default deadline"
        );
        assert!(
            (engine.tick_period_s - DEFAULT_TICK_PERIOD_MS as f64 / 1000.0).abs() < 1e-12,
            "a fresh loop ticks at DEFAULT_TICK_PERIOD_MS — one source of truth for the rate"
        );
    }

    /// The deadline must not fire on a slow-but-completing backend: the
    /// existing `TestBackend` (200 ms) under the DEFAULT deadline (1000 ms)
    /// completes normally — degraded by the latency THRESHOLD, but with the
    /// real command, not an MRC stop. Pins the threshold/deadline separation.
    #[tokio::test]
    async fn slow_but_completing_backend_is_degraded_not_deadlined() {
        let backend = Arc::new(TestBackend);
        let model = backend.load_model("").unwrap();
        let (tx, _rx) = mpsc::channel(4);
        let mut loop_engine = InferenceLoop::new(backend, model, tx); // default deadline
        let mut stream = SimpleStream { next_id: 0 };
        let snap = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();
        assert!(
            snap.active_state_degraded,
            "200 ms latency trips the degraded THRESHOLD"
        );
        assert_eq!(
            snap.active_command.linear_velocity, 1.5,
            "a completed inference is clamped (1.5), not deadline-MRC'd to 0.0 — \
             the 1000 ms deadline must not fire at 200 ms"
        );
    }

    // ── PARK-004 test helpers ────────────────────────────────────────────────

    /// Backend that returns a configurable linear velocity; no sleep.
    struct ConfigurableBackend {
        linear: f32,
    }

    impl InferenceBackend for ConfigurableBackend {
        fn load_model(&self, _: &str) -> Result<ModelHandle, BackendError> {
            let mut inputs = HashMap::new();
            inputs.insert("image_input".to_string(), vec![1, 3, 224, 224]);
            Ok(ModelHandle {
                model_id: "configurable".to_string(),
                input_shapes: inputs,
                output_shapes: HashMap::new(),
                expected_precision: PrecisionMode::FP32,
            })
        }

        fn run(
            &self,
            _: &ModelHandle,
            _: &TensorBatch,
        ) -> Result<TensorBatch<'static>, BackendError> {
            let mut map = HashMap::new();
            map.insert(
                "cmd_vel_linear".to_string(),
                TensorStorage::Owned(vec![self.linear]),
            );
            map.insert(
                "cmd_vel_angular".to_string(),
                TensorStorage::Owned(vec![0.0_f32]),
            );
            Ok(TensorBatch {
                named_tensors: map,
                metadata: HashMap::new(),
            })
        }
    }

    /// WS-0.4 F3 — a backend that emits a good MOVING command on run 1, then a
    /// fault on every later run: NaN (non-finite output) if `nan`, else a
    /// backend `ExecutionFailure`. Models a model/driver that goes bad after
    /// producing valid commands — the case where `last_validated_command`
    /// holds a moving command when the fault begins.
    struct GoodThenFaultBackend {
        runs: std::sync::atomic::AtomicU32,
        nan: bool,
    }

    impl InferenceBackend for GoodThenFaultBackend {
        fn load_model(&self, _: &str) -> Result<ModelHandle, BackendError> {
            Ok(ModelHandle {
                model_id: "good-then-fault".to_string(),
                input_shapes: HashMap::new(),
                output_shapes: HashMap::new(),
                expected_precision: PrecisionMode::FP32,
            })
        }
        fn run(
            &self,
            _: &ModelHandle,
            _: &TensorBatch,
        ) -> Result<TensorBatch<'static>, BackendError> {
            let n = self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                let mut map = HashMap::new();
                map.insert(
                    "cmd_vel_linear".to_string(),
                    TensorStorage::Owned(vec![2.0_f32]),
                );
                map.insert(
                    "cmd_vel_angular".to_string(),
                    TensorStorage::Owned(vec![0.0_f32]),
                );
                return Ok(TensorBatch {
                    named_tensors: map,
                    metadata: HashMap::new(),
                });
            }
            if self.nan {
                let mut map = HashMap::new();
                map.insert(
                    "cmd_vel_linear".to_string(),
                    TensorStorage::Owned(vec![f32::NAN]),
                );
                map.insert(
                    "cmd_vel_angular".to_string(),
                    TensorStorage::Owned(vec![0.0_f32]),
                );
                Ok(TensorBatch {
                    named_tensors: map,
                    metadata: HashMap::new(),
                })
            } else {
                Err(BackendError::ExecutionFailure(
                    "injected post-good failure".into(),
                ))
            }
        }
    }

    /// F3: once a fault begins, the loop must NOT keep re-flushing the pre-fault
    /// MOVING command on `actuator_tx`. Tick 1 validates 2.0 m/s; from tick 2 the
    /// backend emits NaN. The flush is one-tick-delayed, so tick-2 flushes tick-1's
    /// 2.0 (expected), but tick-3 must flush a STOP — not 2.0 again. Pre-fix, the
    /// non-finite path left `last_validated_command` at 2.0 and it re-flushed at
    /// 20 Hz forever.
    #[tokio::test]
    async fn nonfinite_fault_restamps_stop_no_moving_reflush() {
        let backend = Arc::new(GoodThenFaultBackend {
            runs: std::sync::atomic::AtomicU32::new(0),
            nan: true,
        });
        let model = backend.load_model("").unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let mut loop_engine = InferenceLoop::new(backend, model, tx); // no governor
        let mut stream = SimpleStream { next_id: 0 };

        let s1 = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();
        assert_eq!(
            s1.active_command.linear_velocity, 2.0,
            "tick 1 validates the good 2.0 m/s command"
        );

        let s2 = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();
        assert_eq!(
            s2.active_command.linear_velocity, 0.0,
            "NaN tick returns a stopped snapshot"
        );
        assert!(s2.active_state_degraded);

        let _s3 = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();

        let flush_after_good = rx.recv().await.unwrap();
        let flush_after_fault = rx.recv().await.unwrap();
        assert_eq!(
            flush_after_good.linear_velocity, 2.0,
            "tick-2 flush is tick-1's good command"
        );
        assert_eq!(
            flush_after_fault.linear_velocity, 0.0,
            "tick-3 flush MUST be a STOP — the pre-fault moving command must not re-flush (F3)"
        );
    }

    /// F3 (backend-error path): the same re-stamp discipline on the `Err` exit.
    /// A backend that errors after a good command must not leave the moving
    /// command staged for re-flush.
    #[tokio::test]
    async fn backend_error_fault_restamps_stop_no_moving_reflush() {
        let backend = Arc::new(GoodThenFaultBackend {
            runs: std::sync::atomic::AtomicU32::new(0),
            nan: false,
        });
        let model = backend.load_model("").unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let mut loop_engine = InferenceLoop::new(backend, model, tx);
        let mut stream = SimpleStream { next_id: 0 };

        let _s1 = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();
        // Tick 2: backend errors → tick returns Err (after flushing tick-1's good cmd).
        assert!(loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .is_err());
        // Tick 3: also errors, but its flush publishes tick-2's post-fault stamp first.
        let _ = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await;

        let flush_after_good = rx.recv().await.unwrap();
        let flush_after_fault = rx.recv().await.unwrap();
        assert_eq!(
            flush_after_good.linear_velocity, 2.0,
            "tick-2 flush is tick-1's good command"
        );
        assert_eq!(
            flush_after_fault.linear_velocity, 0.0,
            "tick-3 flush MUST be a STOP after a backend error, not the re-flushed moving command (F3)"
        );
    }

    /// Governor that records the proposed linear velocity and allows the command through.
    struct RecordingGovernor {
        recorded: Arc<Mutex<Option<f64>>>,
    }

    impl SafetyGovernor for RecordingGovernor {
        fn evaluate(
            &self,
            proposed: &ControlCommand,
            _previous: Option<&ControlCommand>,
            _delta_time_s: f64,
            _posture: SafetyPosture,
        ) -> EnforcementAction {
            *self.recorded.lock().unwrap() = Some(proposed.linear_velocity);
            EnforcementAction::Allow
        }
    }

    // ── PARK-004 proptest: NaN/Inf/subnormal model outputs ──────────────────

    proptest! {
        #[test]
        fn nan_or_inf_model_output_produces_stopped_command(
            val in prop_oneof![
                Just(f32::NAN),
                Just(f32::INFINITY),
                Just(f32::NEG_INFINITY),
            ]
        ) {
            let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
            let (linear_vel, degraded) = rt.block_on(async {
                let backend = Arc::new(ConfigurableBackend { linear: val });
                let model = backend.load_model("").unwrap();
                let (tx, _rx) = mpsc::channel(4);
                let mut loop_engine = InferenceLoop::new(backend, model, tx);
                let mut stream = SimpleStream { next_id: 0 };
                let snapshot = loop_engine
                    .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
                    .await
                    .unwrap();
                (snapshot.active_command.linear_velocity, snapshot.active_state_degraded)
            });
            prop_assert_eq!(
                linear_vel, 0.0,
                "NaN/Inf model output must produce stopped command (0.0), got {} for input {}",
                linear_vel, val
            );
            prop_assert!(
                degraded,
                "NaN/Inf model output must set active_state_degraded=true, input={}",
                val
            );
        }

        #[test]
        fn subnormal_model_output_does_not_panic(
            val in prop::num::f32::SUBNORMAL
        ) {
            let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
            rt.block_on(async {
                let backend = Arc::new(ConfigurableBackend { linear: val });
                let model = backend.load_model("").unwrap();
                let (tx, _rx) = mpsc::channel(4);
                let mut loop_engine = InferenceLoop::new(backend, model, tx);
                let mut stream = SimpleStream { next_id: 0 };
                // Must not panic.
                let _ = loop_engine
                    .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
                    .await
                    .unwrap();
            });
        }
    }

    // ── PARK-004 unit test: finite value reaches governor unchanged ──────────

    /// A valid finite model output must pass through to the governor unmodified.
    #[tokio::test]
    async fn valid_input_reaches_governor_unchanged() {
        let recorded = Arc::new(Mutex::new(None::<f64>));
        let governor = RecordingGovernor {
            recorded: Arc::clone(&recorded),
        };

        let backend = Arc::new(ConfigurableBackend { linear: 3.0_f32 });
        let model = backend.load_model("").unwrap();
        let (tx, _rx) = mpsc::channel(4);

        let mut loop_engine = InferenceLoop::new(backend, model, tx).with_governor(governor);
        let mut stream = SimpleStream { next_id: 0 };

        let _ = loop_engine
            .tick(stream.next_frame().unwrap(), SafetyPosture::Nominal)
            .await
            .unwrap();

        let received = recorded
            .lock()
            .unwrap()
            .expect("governor must have been called");
        assert_eq!(
            received, 3.0_f64,
            "governor must receive the exact proposed velocity from model output, got {}",
            received
        );
    }
}
