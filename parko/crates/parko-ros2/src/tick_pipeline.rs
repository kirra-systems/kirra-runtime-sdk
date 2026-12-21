// parko/crates/parko-ros2/src/tick_pipeline.rs
//
// One-tick driver for the Parko ROS 2 node. Owns the inference-loop
// drive + the staleness check + the command mapping. The ROS-side
// transport (`node.rs`) calls `run_control_tick` at the configured rate.
// The one-shot API remains available. Tests exercise both with parko-core's
// `MockBackend`, no ROS involvement.
//
// Fail-closed paths:
//
//   1. Sensor input older than `sensor_staleness_budget_ms` → emit a
//      stopped `OutgoingTwist`, do NOT run inference. The inference
//      model has zero value on a stale frame and the staleness itself
//      is the safety signal.
//   2. `InferenceLoop::tick` returns `Err` (backend / runtime error)
//      → emit a stopped `OutgoingTwist`. parko-core's `tick` already
//      catches non-finite inference outputs internally and returns a
//      degraded snapshot rather than `Err` for those — but the
//      transport may still surface a `BackendError` (e.g. the model
//      handle is invalid). Either way: MRC.
//   3. `tick` returns `Ok(snapshot)` with `active_state_degraded=true`
//      → still publish the snapshot's command (the loop has already
//      sanitised it to a stopped command for the non-finite case;
//      otherwise the governor's clamp already applies).

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use parko_core::backend::InferenceBackend;
use parko_core::commands::ControlCommand;
use parko_core::control_loop::FrameControlLoop;
use parko_core::runtime::RuntimeState;
use parko_core::safety::SafetyPosture;
use parko_core::scheduler::InferenceLoop;
use parko_core::sensor::SensorFrame;
use tokio::sync::Mutex;

use crate::command_mapping::{enforce_outgoing_twist, OutgoingTwist};
use crate::config::ParkoNodeConfig;

/// Errors surfaced by `run_pipeline_tick`. The node logs and continues
/// — every error path also produces an MRC `OutgoingTwist` in the
/// `TickOutcome` so the actuator side always has a safe command to
/// publish.
#[derive(Debug, Clone, PartialEq)]
pub enum TickError {
    /// No usable observation arrived for this scheduled tick.
    MissingSensorInput,
    /// Sensor frame timestamp is older than
    /// `ParkoNodeConfig::sensor_staleness_budget_ms` relative to wall
    /// clock at tick time. MRC.
    StaleSensorInput {
        frame_id: u64,
        frame_age_ms: u64,
        budget_ms: u64,
    },
    /// `InferenceLoop::tick` returned `Err`. The string is the
    /// underlying error message; logged + audited.
    InferenceError(String),
    /// ADR-0029 Phase 3a — the governed command's lookahead left the
    /// ego-relative corridor (or the corridor was absent/stale). The tick
    /// MRCs (stopped twist). Set by `containment_gate::apply_containment_gate`.
    ContainmentBreach,
    /// ADR-0029 Phase 3b (object axis) — a perceived object made the proposed
    /// command RSS-unsafe (the §4 conjunction), or object perception was
    /// absent/stale. The tick MRCs (stopped twist). Set by
    /// `taj_objects::apply_object_rss_gate`.
    ObjectRssBreach,
    /// WS-0.1 (RSS rule iv) — the command's speed exceeded the occlusion /
    /// assured-clear-distance cap for the sightline scene, or the armed
    /// occlusion channel was missing/stale (fail-closed `Absent` → cap 0.0).
    /// Set by `scene_vetoes::apply_occlusion_gate`.
    OcclusionBreach,
    /// WS-0.1 (SG4) — the water scene carried the untraversable / fail-closed
    /// signature (or the armed channel was missing/stale → `Unknown` → veto).
    /// The tick MRCs (stop short of water). Set by
    /// `scene_vetoes::apply_water_gate`.
    WaterVeto,
    /// WS-0.1 (SG5) — commit-zone entry is blocked (or the armed channel /
    /// map was missing/stale → `Unknown` → veto; reject fires from map
    /// alone). The tick MRCs (stop short of the zone). Set by
    /// `scene_vetoes::apply_commit_zone_gate`.
    CommitZoneVeto,
}

/// What a single `run_pipeline_tick` produced. Always carries a safe
/// `OutgoingTwist` (MRC on any failure), plus an optional `TickError`
/// describing what went wrong so the node can log / audit it.
#[derive(Debug, Clone, PartialEq)]
pub struct TickOutcome {
    /// The twist to publish on the actuator topic. Always present:
    /// on success, the governed command; on error, `OutgoingTwist::stopped`.
    pub twist: OutgoingTwist,
    /// Set when the pipeline could not run a normal tick. `None` on
    /// the happy path.
    pub error: Option<TickError>,
    /// Was the parko-core scheduler in degraded mode this tick?
    /// (Carried for the audit ledger; on success only.)
    pub degraded: bool,
}

/// Drive one tick of the inference loop with the supplied sensor
/// frame and posture. Returns a `TickOutcome` describing what was
/// published.
///
/// The `loop_mutex` parameter is an `Arc<Mutex<InferenceLoop<_>>>`
/// because `InferenceLoop::tick` takes `&mut self` and the node
/// holds a long-lived loop instance across many ticks. The mutex is
/// uncontended in practice (one drain task drives the loop) but the
/// `&mut`-receiver shape requires interior mutability.
///
// SAFETY: SG8 SG9 | REQ: parko-ros2-tick-fail-closed | TEST: tick_with_finite_inference_publishes_governed_command,tick_with_stale_sensor_input_publishes_stopped_twist,tick_with_zero_inference_publishes_stopped_twist,tick_with_locked_out_posture_publishes_stopped_twist,fault_hung_backend_mrcs_the_tick_within_budget
pub async fn run_pipeline_tick<B>(
    config: &ParkoNodeConfig,
    loop_mutex: Arc<Mutex<InferenceLoop<B>>>,
    frame: SensorFrame,
    posture: SafetyPosture,
) -> TickOutcome
where
    B: InferenceBackend + 'static,
{
    run_pipeline_tick_inner(config, loop_mutex, frame, posture).await
}

/// **M2b** — tick driver that reads the effective posture from the
/// shared `PostureTracker` instead of taking a static parameter.
/// This is the variant the node binary calls so the parko-kirra
/// governor receives the live, fail-closed posture (pre-first-event
/// → Degraded; staleness → Degraded; LockedOut sticky).
///
/// Implementation: read `posture_state.current_safety_posture()`
/// ONCE per tick (the tracker resolves the FleetPosture at the
/// current wall-clock instant + bridges to SafetyPosture), then
/// dispatch into the shared `run_pipeline_tick_inner`.
///
// SAFETY: SG8 SG9 | REQ: parko-ros2-tick-posture-source-fail-closed | TEST: tick_with_no_posture_source_is_nominal,tick_with_source_pre_first_event_is_degraded,tick_with_source_after_locked_out_event_is_locked_out,tick_with_source_after_nominal_event_is_nominal
pub async fn run_pipeline_tick_with_posture_state<B>(
    config: &ParkoNodeConfig,
    loop_mutex: Arc<Mutex<InferenceLoop<B>>>,
    frame: SensorFrame,
    posture_state: &crate::posture_state::ParkoPostureState,
) -> TickOutcome
where
    B: InferenceBackend + 'static,
{
    let posture = posture_state.current_safety_posture();
    run_pipeline_tick_inner(config, loop_mutex, frame, posture).await
}

/// **EP-05** — tick driver that folds the live OOD assessment into the
/// source posture before dispatch. The feed's ring window (fed one perception
/// confidence per tick by the node) is assessed here; a drifted distribution
/// ESCALATES the effective posture — `Degraded` derates through the MRC cap,
/// `LockedOut` stops the tick — exactly the seam the redundancy comparator
/// uses. Escalation-only: a stable window never relaxes the source posture.
///
// SAFETY: SG8 SG9 | REQ: parko-ros2-tick-ood-derate-only | TEST: ood_shifted_stream_locks_out_the_tick,ood_moderate_shift_derates_the_tick_to_mrc_cap,ood_nominal_stream_leaves_the_tick_alone,ood_under_filled_window_is_a_noop
pub async fn run_pipeline_tick_with_ood<B>(
    config: &ParkoNodeConfig,
    loop_mutex: Arc<Mutex<InferenceLoop<B>>>,
    frame: SensorFrame,
    posture: SafetyPosture,
    ood: &crate::ood_feed::OodFeed,
) -> TickOutcome
where
    B: InferenceBackend + 'static,
{
    let (effective, assessment) = ood.escalate(posture);
    if effective != posture {
        tracing::warn!(
            psi = assessment.psi,
            reason = ?assessment.reason,
            source = ?posture,
            effective = ?effective,
            "parko-ros2: OOD monitor escalated the tick posture (input-distribution drift)"
        );
    }
    run_pipeline_tick_inner(config, loop_mutex, frame, effective).await
}

pub(crate) async fn run_pipeline_tick_inner<B>(
    config: &ParkoNodeConfig,
    loop_mutex: Arc<Mutex<InferenceLoop<B>>>,
    frame: SensorFrame,
    posture: SafetyPosture,
) -> TickOutcome
where
    B: InferenceBackend + 'static,
{
    // Staleness check (priority 1 — even an error from the backend on a
    // stale frame would be misleading; the frame is the wrong artifact).
    let now_ms = current_time_ms();
    let frame_age_ms = now_ms.saturating_sub(frame.timestamp_ms);
    if frame_age_ms > config.sensor_staleness_budget_ms {
        return TickOutcome {
            twist: OutgoingTwist::stopped(now_ms),
            error: Some(TickError::StaleSensorInput {
                frame_id: frame.frame_id,
                frame_age_ms,
                budget_ms: config.sensor_staleness_budget_ms,
            }),
            degraded: false,
        };
    }

    // Drive the inference loop. The scheduler internally:
    //   - Sends the previously-validated command to actuator_tx (we
    //     also map it ourselves below to avoid a second hop — see the
    //     channel comment in `node.rs`).
    //   - Catches non-finite outputs and returns a `stopped`
    //     `PostureSnapshot` rather than propagating `Err`.
    //   - Applies the attached `SafetyGovernor` (the
    //     `GovernorComparator`) before stamping `active_command`.
    let tick_result = {
        let mut guard = loop_mutex.lock().await;
        // Close the divergence→posture loop: a governor that recommends a stricter posture (the
        // redundancy comparator escalating to Degraded / LockedOut on persistent disagreement)
        // ESCALATES the effective posture this tick. Escalation-only — it can make the posture
        // stricter than the source's verdict, never relax it. `Nominal` for a plain governor.
        let effective_posture = posture.escalate(guard.recommended_posture());
        guard.tick(frame, effective_posture).await
    };

    project_tick(tick_result, now_ms)
}

fn project_tick(
    result: Result<parko_core::telemetry::PostureSnapshot, String>,
    now_ms: u64,
) -> TickOutcome {
    match result {
        Ok(snapshot) => {
            // The snapshot's `active_command` is the post-governor
            // command; the mapping is a pure projection of axes plus
            // a finiteness defence-in-depth check.
            TickOutcome {
                twist: enforce_outgoing_twist(&snapshot.active_command),
                error: None,
                degraded: snapshot.active_state_degraded,
            }
        }
        Err(e) => TickOutcome {
            twist: OutgoingTwist::stopped(now_ms),
            error: Some(TickError::InferenceError(e)),
            degraded: false,
        },
    }
}

/// Single-use, latest-only observation slot for the ROS clock. A bad arrival
/// invalidates any pending frame. A duplicate cannot count toward recovery.
#[derive(Default)]
pub struct ControlInput {
    pending: Option<(u64, Vec<f32>)>,
    last_stamp: u64,
}

impl ControlInput {
    /// Decode the stamped observation envelope without dropping bad elements.
    /// A future timestamp cannot advance the replay watermark.
    pub fn receive(&mut self, sample: &serde_json::Value, now_ms: u64) {
        self.pending = None;
        let Some(stamp) = sample["stamp_ms"].as_u64() else {
            return;
        };
        if stamp <= self.last_stamp || stamp > now_ms {
            return;
        }
        let Some(data) = sample["data"].as_array().filter(|v| !v.is_empty()) else {
            return;
        };
        let values = data
            .iter()
            .map(|v| v.as_f64().map(|n| n as f32).filter(|n| n.is_finite()))
            .collect::<Option<Vec<_>>>();
        if let Some(values) = values {
            self.last_stamp = stamp;
            self.pending = Some((stamp, values));
        }
    }

    /// Consume the observation once, even if the next tick has no new input.
    pub fn take(&mut self) -> Option<(u64, Vec<f32>)> {
        self.pending.take()
    }
}

/// Map the newest unread observation. The watch borrow ends before the
/// caller starts inference, so producers can replace the slot concurrently.
pub fn latest_control_frame(
    latest: &mut tokio::sync::watch::Receiver<Option<(u64, Vec<f32>)>>,
    mapping: &impl crate::sensor_mapping::SensorInputMapping<Sample = Vec<f32>>,
    frame_id: u64,
) -> Result<Option<SensorFrame>, tokio::sync::watch::error::RecvError> {
    if !latest.has_changed()? {
        return Ok(None);
    }
    Ok(latest
        .borrow_and_update()
        .as_ref()
        .map(|(stamp, values)| mapping.to_frame(frame_id, *stamp, values)))
}

/// One scheduled ROS tick. Keep the driver alive across frames. Gaps break
/// recovery and produce a stop without submitting a synthetic model input.
pub async fn run_control_tick<B: InferenceBackend + 'static>(
    config: &ParkoNodeConfig,
    inference: &Mutex<InferenceLoop<B>>,
    driver: &mut FrameControlLoop,
    frame: Option<SensorFrame>,
    posture: SafetyPosture,
) -> TickOutcome {
    control_tick_at(config, inference, driver, frame, posture, current_time_ms).await
}

async fn control_tick_at<B: InferenceBackend + 'static>(
    config: &ParkoNodeConfig,
    inference: &Mutex<InferenceLoop<B>>,
    driver: &mut FrameControlLoop,
    frame: Option<SensorFrame>,
    posture: SafetyPosture,
    now_ms: impl Fn() -> u64,
) -> TickOutcome {
    let mut inner = inference.lock().await;
    let stop = |inner: &mut InferenceLoop<B>, error| {
        inner.record_external_stop();
        TickOutcome {
            twist: OutgoingTwist::stopped(now_ms()),
            error: Some(error),
            degraded: true,
        }
    };
    if driver.state() == RuntimeState::EmergencyStop {
        let error = TickError::InferenceError("emergency stop latched".into());
        return stop(&mut inner, error);
    }
    let Some(mut frame) = frame else {
        driver.miss_frame();
        return stop(&mut inner, TickError::MissingSensorInput);
    };
    let stamp = frame.timestamp_ms;
    let id = frame.frame_id;
    let budget_ms = config.sensor_staleness_budget_ms;
    let stale = |now: u64| TickError::StaleSensorInput {
        frame_id: id,
        frame_age_ms: now.checked_sub(stamp).unwrap_or(u64::MAX),
        budget_ms,
    };
    let now = now_ms();
    if stamp == 0 || stamp > now || now - stamp > budget_ms {
        driver.miss_frame();
        return stop(&mut inner, stale(now));
    }
    // ROS carries Unix milliseconds. The core scheduler uses process uptime.
    frame.timestamp_ms = parko_core::sensor::current_time_ms().saturating_sub(now - stamp);
    let result = driver.tick(&mut inner, frame, posture).await;
    let finished = now_ms();
    if result.is_ok() && (finished < stamp || finished - stamp > budget_ms) {
        driver.miss_frame();
        return stop(&mut inner, stale(finished));
    }
    if result.is_err() {
        inner.record_external_stop();
    }
    project_tick(result, finished)
}

pub(crate) fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[allow(dead_code)]
fn _assert_control_command_is_publishable(cmd: &ControlCommand) {
    let _ = enforce_outgoing_twist(cmd);
}

// ---------------------------------------------------------------------------
// Tests — MockBackend lane (runs on stable; no ROS, no ORT, no model file).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tick_pipeline_tests {
    use super::*;
    use std::collections::HashMap;

    use parko_core::backend::{BackendDescriptor, TensorBatch};
    use parko_core::backends::mock::MockBackend;
    use parko_kirra::{GovernorComparator, KirraGovernor};
    use tokio::sync::mpsc;

    use crate::comparator_adapter::ComparatorAsGovernor;

    /// Build an InferenceLoop with the given mock inference output + a
    /// `GovernorComparator` (two `KirraGovernor::new()` instances).
    /// Returns the loop wrapped in the `Arc<Mutex<_>>` shape
    /// `run_pipeline_tick` expects, plus the actuator-rx half so tests
    /// can sanity-check what the scheduler forwarded internally.
    fn build_loop(
        linear_out: f32,
        angular_out: f32,
    ) -> (
        Arc<Mutex<InferenceLoop<MockBackend>>>,
        mpsc::Receiver<ControlCommand>,
    ) {
        let mut outputs: HashMap<String, Vec<f32>> = HashMap::new();
        outputs.insert("cmd_vel_linear".to_string(), vec![linear_out]);
        outputs.insert("cmd_vel_angular".to_string(), vec![angular_out]);
        let backend = Arc::new(MockBackend::new(outputs, BackendDescriptor::Cpu));

        let model = backend.load_model("test.onnx").expect("mock model loads");

        let (tx, rx) = mpsc::channel::<ControlCommand>(8);
        // Pipeline-mechanics tests: scene-RSS enforcement lives at the node's
        // publication seam (`apply_object_rss_gate`, ADR-0029 Phase 3b), so the
        // in-loop governors declare external gating. The unfed fail-closed
        // default is pinned separately by `unfed_governor_tick_holds_at_zero`.
        let comparator = GovernorComparator::new(
            KirraGovernor::new().with_external_rss_gate(),
            KirraGovernor::new().with_external_rss_gate(),
        );

        let infer = InferenceLoop::new(backend, model, tx)
            .with_governor(ComparatorAsGovernor(comparator))
            .with_tick_period(0.05);
        (Arc::new(Mutex::new(infer)), rx)
    }

    /// Build an InferenceLoop with an arbitrary governor (for the divergence→posture test).
    fn build_loop_with<G: parko_core::safety::SafetyGovernor + 'static>(
        governor: G,
        linear_out: f32,
        angular_out: f32,
    ) -> Arc<Mutex<InferenceLoop<MockBackend>>> {
        let mut outputs: HashMap<String, Vec<f32>> = HashMap::new();
        outputs.insert("cmd_vel_linear".to_string(), vec![linear_out]);
        outputs.insert("cmd_vel_angular".to_string(), vec![angular_out]);
        let backend = Arc::new(MockBackend::new(outputs, BackendDescriptor::Cpu));
        let model = backend.load_model("test.onnx").expect("mock model loads");
        let (tx, _rx) = mpsc::channel::<ControlCommand>(8);
        let infer = InferenceLoop::new(backend, model, tx)
            .with_governor(governor)
            .with_tick_period(0.05);
        Arc::new(Mutex::new(infer))
    }

    /// A governor that always recommends a fixed posture and stops the command only at LockedOut
    /// (the relevant slice of a real governor's behaviour for the loop-closing test).
    struct RecommendsPosture(parko_core::safety::SafetyPosture);
    impl parko_core::safety::SafetyGovernor for RecommendsPosture {
        fn evaluate(
            &self,
            _proposed: &ControlCommand,
            _previous: Option<&ControlCommand>,
            _delta_time_s: f64,
            posture: SafetyPosture,
        ) -> parko_core::safety::EnforcementAction {
            if posture == SafetyPosture::LockedOut {
                parko_core::safety::EnforcementAction::Deny {
                    reason: "locked out".into(),
                }
            } else {
                parko_core::safety::EnforcementAction::Allow
            }
        }
        fn recommended_posture(&self) -> SafetyPosture {
            self.0
        }
    }

    fn make_frame(frame_id: u64, age_ms: u64) -> SensorFrame {
        let now = current_time_ms();
        SensorFrame {
            frame_id,
            timestamp_ms: now.saturating_sub(age_ms),
            payload: TensorBatch {
                named_tensors: HashMap::new(),
                metadata: HashMap::new(),
            },
        }
    }

    fn default_config() -> ParkoNodeConfig {
        ParkoNodeConfig::default()
    }

    #[test]
    fn slot_consumes_latest_once_and_rejects_replays_and_partial_vectors() {
        use serde_json::json;

        let mut slot = ControlInput::default();
        slot.receive(&json!({"stamp_ms":1,"data":[1]}), 10);
        slot.receive(&json!({"stamp_ms":2,"data":[2,3]}), 10);
        assert_eq!(slot.take(), Some((2, vec![2.0, 3.0])));
        assert!(slot.take().is_none());
        for bad in [
            json!({"data":[1]}),
            json!({"stamp_ms":2,"data":[1]}),
            json!({"stamp_ms":1,"data":[1]}),
            json!({"stamp_ms":11,"data":[1]}),
            json!({"stamp_ms":3,"data":[]}),
            json!({"stamp_ms":3,"data":[1,null,2]}),
            json!({"stamp_ms":3,"data":[1e100]}),
        ] {
            slot.receive(&bad, 10);
            assert!(slot.take().is_none());
        }
        slot.receive(&json!({"stamp_ms":4,"data":[1]}), 10);
        slot.receive(&serde_json::Value::Null, 10);
        assert!(slot.take().is_none());
        slot.receive(&json!({"stamp_ms":5,"data":[1]}), 10);
        assert!(slot.take().is_some());
    }

    #[test]
    fn queued_arrivals_coalesce_without_replaying_a_consumed_frame() {
        let mapping = crate::sensor_mapping::VectorMapping::new("observation");
        let (tx, mut rx) = tokio::sync::watch::channel(None);
        tx.send(Some((1, vec![1.0]))).unwrap();
        let first = latest_control_frame(&mut rx, &mapping, 1).unwrap().unwrap();
        // Model an overrun. The first frame is still owned by inference.
        tx.send(Some((2, vec![2.0]))).unwrap();
        tx.send(Some((3, vec![3.0]))).unwrap();
        let next = latest_control_frame(&mut rx, &mapping, 2).unwrap().unwrap();
        assert_eq!(first.timestamp_ms, 1);
        assert_eq!(next.timestamp_ms, 3);
        assert!(latest_control_frame(&mut rx, &mapping, 3)
            .unwrap()
            .is_none());
        drop(tx);
        assert!(latest_control_frame(&mut rx, &mapping, 4).is_err());
    }

    #[tokio::test]
    async fn scheduled_gap_stops_and_recovery_requires_consecutive_frames() {
        let (infer, _rx) = build_loop(0.1, 0.2);
        let mut driver = FrameControlLoop::default();
        let cfg = default_config();
        let nominal = SafetyPosture::Nominal;
        assert_eq!(driver.state(), RuntimeState::Warmup);
        for (id, expected) in [
            (1, RuntimeState::Nominal),
            (2, RuntimeState::Degraded),
            (3, RuntimeState::Recovery),
            (4, RuntimeState::Degraded),
            (5, RuntimeState::Recovery),
            (6, RuntimeState::Recovery),
            (7, RuntimeState::Nominal),
        ] {
            let frame = match id {
                2 => None,
                4 => Some(make_frame(id, cfg.sensor_staleness_budget_ms + 1)),
                _ => Some(make_frame(id, 0)),
            };
            let out = run_control_tick(&cfg, &infer, &mut driver, frame, nominal).await;
            assert_eq!(driver.state(), expected);
            if id == 2 || id == 4 {
                assert!(out.error.is_some());
                assert_eq!(out.twist.linear_x_mps, 0.0);
                assert_eq!(out.twist.angular_z_rads, 0.0);
            } else {
                assert!(out.error.is_none());
            }
        }
    }

    #[tokio::test]
    async fn scheduled_control_respects_both_lockout_sources() {
        use SafetyPosture::{LockedOut, Nominal};

        for (source, recommendation) in [(LockedOut, Nominal), (Nominal, LockedOut)] {
            let infer = build_loop_with(RecommendsPosture(recommendation), 0.1, 0.2);
            let mut driver = FrameControlLoop::default();
            let cfg = default_config();
            let frame = Some(make_frame(1, 0));
            let out = run_control_tick(&cfg, &infer, &mut driver, frame, source).await;
            assert!(out.error.is_none());
            assert_eq!(out.twist.linear_x_mps, 0.0);
            assert_eq!(out.twist.angular_z_rads, 0.0);
        }
    }

    #[tokio::test]
    async fn stopped_ticks_replace_moving_scheduler_history() {
        let mut outputs = HashMap::new();
        outputs.insert("cmd_vel_linear".into(), vec![0.4]);
        outputs.insert("cmd_vel_angular".into(), vec![0.2]);
        let backend = Arc::new(MockBackend::new(outputs, BackendDescriptor::Cpu));
        let model = backend.load_model("test").unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let infer = Mutex::new(InferenceLoop::new(backend, model, tx));
        let mut driver = FrameControlLoop::default();
        let cfg = default_config();
        let nominal = SafetyPosture::Nominal;
        let fresh = || Some(make_frame(1, 0));
        for rejected in [None, Some(make_frame(2, 1000))] {
            let out = run_control_tick(&cfg, &infer, &mut driver, fresh(), nominal).await;
            assert!(out.twist.linear_x_mps > 0.0);
            while rx.try_recv().is_ok() {}
            let out = run_control_tick(&cfg, &infer, &mut driver, rejected, nominal).await;
            assert_eq!(out.twist.linear_x_mps, 0.0);
            run_control_tick(&cfg, &infer, &mut driver, fresh(), nominal).await;
            let flushed = rx.try_recv().unwrap();
            assert_eq!(flushed.linear_velocity, 0.0);
            assert_eq!(flushed.angular_velocity, 0.0);
            while rx.try_recv().is_ok() {}
        }
        let frame = make_frame(3, 0);
        let clock = std::cell::Cell::new(frame.timestamp_ms);
        let late = control_tick_at(&cfg, &infer, &mut driver, Some(frame), nominal, || {
            clock.replace(clock.get() + 1000)
        })
        .await;
        assert!(matches!(
            late.error,
            Some(TickError::StaleSensorInput { .. })
        ));
        assert!(rx.try_recv().unwrap().linear_velocity > 0.0);
        run_control_tick(&cfg, &infer, &mut driver, fresh(), nominal).await;
        assert_eq!(rx.try_recv().unwrap().linear_velocity, 0.0);
    }

    #[tokio::test]
    async fn scheduled_error_latches_and_refuses_later_motion() {
        let failed = build_loop_with_backend(Arc::new(FailingBackend));
        let mut driver = FrameControlLoop::default();
        let cfg = default_config();
        let nominal = SafetyPosture::Nominal;
        let frame = Some(make_frame(1, 0));
        let out = run_control_tick(&cfg, &failed, &mut driver, frame, nominal).await;
        assert!(matches!(out.error, Some(TickError::InferenceError(_))));
        assert_eq!(driver.state(), RuntimeState::EmergencyStop);
        let (good, _rx) = build_loop(0.1, 0.2);
        let frame = Some(make_frame(2, 0));
        let out = run_control_tick(&cfg, &good, &mut driver, frame, nominal).await;
        assert!(matches!(out.error, Some(TickError::InferenceError(_))));
        assert_eq!(out.twist.linear_x_mps, 0.0);
        assert_eq!(out.twist.angular_z_rads, 0.0);
    }

    // ---- Happy path ----------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn tick_with_finite_inference_publishes_governed_command() {
        // Inference says +0.1 m/s linear, +0.2 rad/s angular. On the
        // FIRST tick the kinematics-contract `current_velocity_mps`
        // is 0 (no previous), so the implied acceleration is
        // 0.1 / 0.05 = 2.0 m/s² — below the 2.5 m/s² accel ceiling,
        // so neither P2 (hard cap) nor P3 (accel) fires; the
        // governor returns `Allow` and the published twist mirrors
        // the model output. The angular axis is well within the
        // M1b PostureTracker / parko-kirra bounds.
        let (infer, _rx) = build_loop(0.1, 0.2);
        let frame = make_frame(1, 0);
        let outcome =
            run_pipeline_tick(&default_config(), infer, frame, SafetyPosture::Nominal).await;
        assert!(
            outcome.error.is_none(),
            "happy-path tick must not surface an error; got {:?}",
            outcome.error
        );
        assert!(
            (outcome.twist.linear_x_mps - 0.1).abs() < 1e-4,
            "expected linear ~0.1 (within accel envelope), got {}",
            outcome.twist.linear_x_mps
        );
        assert!(
            (outcome.twist.angular_z_rads - 0.2).abs() < 1e-4,
            "expected angular ~0.2, got {}",
            outcome.twist.angular_z_rads
        );
    }

    // ---- divergence→posture: the governor's recommendation escalates the tick ----

    #[tokio::test(start_paused = true)]
    async fn governor_recommendation_escalates_the_effective_posture() {
        // The CLOSED loop: a governor recommending LockedOut escalates the EFFECTIVE posture even
        // though the source posture is Nominal — so the LockedOut clamp fires and the tick
        // publishes a STOPPED twist. (Without the loop, evaluate(Nominal) would Allow the
        // 0.1 m/s command through.) This is the integrator step the #537 seam was built for.
        let infer = build_loop_with(RecommendsPosture(SafetyPosture::LockedOut), 0.1, 0.2);
        let outcome = run_pipeline_tick(
            &default_config(),
            infer,
            make_frame(1, 0),
            SafetyPosture::Nominal,
        )
        .await;
        assert!(
            outcome.twist.linear_x_mps.abs() < 1e-6,
            "a LockedOut RECOMMENDATION escalated the Nominal source → stopped twist, got linear {}",
            outcome.twist.linear_x_mps
        );

        // Control: a Nominal recommendation does NOT escalate — the command passes (the loop only
        // ESCALATES the posture, it never fabricates a stop).
        let infer2 = build_loop_with(RecommendsPosture(SafetyPosture::Nominal), 0.1, 0.2);
        let outcome2 = run_pipeline_tick(
            &default_config(),
            infer2,
            make_frame(2, 0),
            SafetyPosture::Nominal,
        )
        .await;
        assert!(
            outcome2.twist.linear_x_mps.abs() > 1e-6,
            "a Nominal recommendation leaves the command alone, got linear {}",
            outcome2.twist.linear_x_mps
        );
    }

    /// First-tick acceleration clamp invariant — also useful: the
    /// comparator + governor DOES clamp a request that exceeds the
    /// from-zero acceleration limit. The published twist is the
    /// clamped value, not the model output. This pins that the
    /// `with_governor` wiring actually ran.
    #[tokio::test(start_paused = true)]
    async fn tick_first_tick_above_accel_envelope_clamps() {
        // 1.0 m/s with current=0, dt=0.05 → 20 m/s² > 2.5 m/s² max.
        // P3 clamps to `max_accel * dt = 0.125 m/s`.
        let (infer, _rx) = build_loop(1.0, 0.0);
        let frame = make_frame(2, 0);
        let outcome =
            run_pipeline_tick(&default_config(), infer, frame, SafetyPosture::Nominal).await;
        assert!(outcome.error.is_none());
        assert!(
            outcome.twist.linear_x_mps > 0.0,
            "clamp must preserve motion direction; got {}",
            outcome.twist.linear_x_mps
        );
        assert!(
            outcome.twist.linear_x_mps < 0.2,
            "first-tick accel clamp must reduce 1.0 m/s well below model output; got {}",
            outcome.twist.linear_x_mps
        );
    }

    // ---- Fail-closed: stale sensor ------------------------------------

    #[tokio::test(start_paused = true)]
    async fn tick_with_stale_sensor_input_publishes_stopped_twist() {
        let (infer, _rx) = build_loop(2.0, 0.5);
        // Frame timestamp older than the default 200ms staleness budget.
        let frame = make_frame(7, 500);
        let outcome =
            run_pipeline_tick(&default_config(), infer, frame, SafetyPosture::Nominal).await;
        assert_eq!(
            outcome.twist.linear_x_mps, 0.0,
            "stale sensor must produce a stopped twist (linear=0)"
        );
        assert_eq!(
            outcome.twist.angular_z_rads, 0.0,
            "stale sensor must produce a stopped twist (angular=0)"
        );
        match outcome.error {
            Some(TickError::StaleSensorInput {
                frame_id,
                frame_age_ms,
                budget_ms,
            }) => {
                assert_eq!(frame_id, 7);
                assert!(
                    frame_age_ms >= 500,
                    "frame_age={frame_age_ms} should be ≥500ms"
                );
                assert_eq!(budget_ms, 200);
            }
            other => panic!("expected StaleSensorInput error, got {other:?}"),
        }
    }

    // ---- Posture: LockedOut produces stop -----------------------------

    #[tokio::test(start_paused = true)]
    async fn tick_with_locked_out_posture_publishes_stopped_twist() {
        // Inference produces a forward command but the fleet is
        // LockedOut. The KirraGovernor (primary + shadow) returns Deny
        // → the scheduler stamps a stopped command → the published
        // twist is zero.
        let (infer, _rx) = build_loop(2.5, 0.4);
        let frame = make_frame(11, 0);
        let outcome =
            run_pipeline_tick(&default_config(), infer, frame, SafetyPosture::LockedOut).await;
        assert!(
            outcome.error.is_none(),
            "happy-path inference + LockedOut produces a deny inside the governor; \
             no TickError surfaces — got {:?}",
            outcome.error
        );
        assert_eq!(
            outcome.twist.linear_x_mps, 0.0,
            "LockedOut posture must produce a stopped twist (linear=0)"
        );
        assert_eq!(
            outcome.twist.angular_z_rads, 0.0,
            "LockedOut posture must produce a stopped twist (angular=0)"
        );
    }

    // ---- Posture: Degraded clamps -------------------------------------

    #[tokio::test(start_paused = true)]
    async fn tick_with_degraded_posture_clamps_to_mrc_velocity() {
        // 10 m/s requested but Degraded MRC cap = 5 m/s.
        let (infer, _rx) = build_loop(10.0, 0.2);
        let frame = make_frame(13, 0);
        let outcome =
            run_pipeline_tick(&default_config(), infer, frame, SafetyPosture::Degraded).await;
        assert!(
            outcome.twist.linear_x_mps <= 5.0 + 1e-9,
            "Degraded posture must clamp linear to MRC ceiling (≤5 m/s); got {}",
            outcome.twist.linear_x_mps
        );
        assert!(outcome.error.is_none());
    }

    // ---- Zero inference → stopped twist (the parse_inference / NaN path
    // already routes here too, since the scheduler stamps a stopped command
    // on parse failure; this exercises the happy-path "zero out") ----

    #[tokio::test(start_paused = true)]
    async fn tick_with_zero_inference_publishes_stopped_twist() {
        let (infer, _rx) = build_loop(0.0, 0.0);
        let frame = make_frame(17, 0);
        let outcome =
            run_pipeline_tick(&default_config(), infer, frame, SafetyPosture::Nominal).await;
        assert!(outcome.error.is_none());
        assert_eq!(outcome.twist.linear_x_mps, 0.0);
        assert_eq!(outcome.twist.angular_z_rads, 0.0);
    }

    // ---- Defence-in-depth: scheduler is meant to scrub NaN; if a NaN
    // ever leaked through, the OutgoingTwist mapping catches it. Use a
    // ControlCommand directly here since constructing a backend that
    // emits a NaN through MockBackend would be circular (the
    // parse_inference function would catch it before the mapping fires). ----

    #[test]
    fn defence_in_depth_nan_command_maps_to_stopped_twist_directly() {
        let cmd = ControlCommand {
            linear_velocity: f64::NAN,
            angular_velocity: 0.1,
            timestamp_ms: 100,
        };
        let twist = enforce_outgoing_twist(&cmd);
        assert_eq!(twist, OutgoingTwist::stopped(100));
    }

    // =======================================================================
    // PART 3 — fault injection across the parko pipeline stage
    //   sensor → inference → ControlCommand → governor → gated cmd_vel.
    //
    // Each test injects a fault and asserts an EXPLICIT fail-closed outcome
    // (safe-stop / bounded / InferenceError), not merely "no panic". Mirrors
    // the comparator's injected-fault style. The stale-sensor, locked-out,
    // degraded-MRC, and posture-unfed→Degraded faults are covered by the
    // tests above and in the M2b section below; these add the inference-output
    // and backend-failure faults that were previously untested end-to-end.
    // =======================================================================

    /// A backend whose `run()` always fails — models an inference-engine error
    /// (ORT/OpenVINO dlopen/exec failure) at the pipeline's inference stage.
    #[derive(Debug)]
    struct FailingBackend;
    impl parko_core::backend::InferenceBackend for FailingBackend {
        fn load_model(
            &self,
            path: &str,
        ) -> Result<parko_core::backend::ModelHandle, parko_core::backend::BackendError> {
            Ok(parko_core::backend::ModelHandle {
                model_id: format!("failing::{path}"),
                input_shapes: HashMap::new(),
                output_shapes: HashMap::new(),
                expected_precision: parko_core::backend::PrecisionMode::FP32,
            })
        }
        fn run(
            &self,
            _model: &parko_core::backend::ModelHandle,
            _inputs: &TensorBatch,
        ) -> Result<TensorBatch<'static>, parko_core::backend::BackendError> {
            Err(parko_core::backend::BackendError::ExecutionFailure(
                "injected backend failure".to_string(),
            ))
        }
        fn descriptor(&self) -> BackendDescriptor {
            BackendDescriptor::Cpu
        }
    }

    fn build_loop_with_backend<B: parko_core::backend::InferenceBackend + 'static>(
        backend: Arc<B>,
    ) -> Arc<Mutex<InferenceLoop<B>>> {
        let model = backend.load_model("test.onnx").expect("mock model loads");
        let (tx, _rx) = mpsc::channel::<ControlCommand>(8);
        let comparator = GovernorComparator::new(
            KirraGovernor::new().with_external_rss_gate(),
            KirraGovernor::new().with_external_rss_gate(),
        );
        let infer = InferenceLoop::new(backend, model, tx)
            .with_governor(ComparatorAsGovernor(comparator))
            .with_tick_period(0.05);
        Arc::new(Mutex::new(infer))
    }

    /// FAULT: inference emits NaN linear velocity. ASSERT fail-closed — the
    /// gated cmd_vel is a safe stop; the NaN command never reaches the
    /// actuator. (Scheduler scrubs non-finite output; `enforce_outgoing_twist`
    /// is the defence-in-depth backstop.)
    #[tokio::test(start_paused = true)]
    async fn fault_nan_inference_output_publishes_stopped_twist() {
        let (infer, _rx) = build_loop(f32::NAN, 0.5);
        let frame = make_frame(101, 0);
        let outcome =
            run_pipeline_tick(&default_config(), infer, frame, SafetyPosture::Nominal).await;
        assert_eq!(
            outcome.twist.linear_x_mps, 0.0,
            "NaN inference must safe-stop (linear=0), got {}",
            outcome.twist.linear_x_mps
        );
        assert_eq!(
            outcome.twist.angular_z_rads, 0.0,
            "NaN inference must safe-stop (angular=0), got {}",
            outcome.twist.angular_z_rads
        );
        assert!(
            outcome.twist.linear_x_mps.is_finite() && outcome.twist.angular_z_rads.is_finite(),
            "the published command must be finite (no NaN leak to cmd_vel)"
        );
    }

    /// FAULT: inference emits +∞ linear velocity. ASSERT fail-closed safe stop.
    #[tokio::test(start_paused = true)]
    async fn fault_inf_inference_output_publishes_stopped_twist() {
        let (infer, _rx) = build_loop(f32::INFINITY, 0.0);
        let frame = make_frame(102, 0);
        let outcome =
            run_pipeline_tick(&default_config(), infer, frame, SafetyPosture::Nominal).await;
        assert_eq!(
            outcome.twist.linear_x_mps, 0.0,
            "inf inference must safe-stop, got {}",
            outcome.twist.linear_x_mps
        );
        assert!(
            outcome.twist.linear_x_mps.is_finite(),
            "no inf leak to cmd_vel"
        );
    }

    /// FAULT: inference emits a wildly out-of-range (but finite) 1000 m/s.
    /// ASSERT the governor BOUNDS it — a wrong-but-in-bounds command is never
    /// admitted as-is. The published value is the safe-envelope clamp, far
    /// below the requested 1000 m/s, finite and non-negative.
    #[tokio::test(start_paused = true)]
    async fn fault_out_of_range_inference_is_bounded_not_admitted() {
        let (infer, _rx) = build_loop(1000.0, 0.0);
        let frame = make_frame(103, 0);
        let outcome =
            run_pipeline_tick(&default_config(), infer, frame, SafetyPosture::Nominal).await;
        let v = outcome.twist.linear_x_mps;
        assert!(v.is_finite(), "published velocity must be finite, got {v}");
        assert!(v >= 0.0, "must not flip sign, got {v}");
        assert!(
            v < 1000.0,
            "1000 m/s must be CLAMPED by the governor envelope, never admitted as-is; got {v}"
        );
    }

    /// A backend that hangs (bounded 400 ms real sleep — the runtime's
    /// shutdown waits for blocking threads, so an unbounded hang would wedge
    /// the test itself; 400 ms dwarfs the 50 ms deadline for anti-flake
    /// slack without slowing the suite) and would emit a moving command if
    /// ever awaited.
    #[derive(Debug)]
    struct HangingBackend;
    impl parko_core::backend::InferenceBackend for HangingBackend {
        fn load_model(
            &self,
            path: &str,
        ) -> Result<parko_core::backend::ModelHandle, parko_core::backend::BackendError> {
            Ok(parko_core::backend::ModelHandle {
                model_id: format!("hanging::{path}"),
                input_shapes: HashMap::new(),
                output_shapes: HashMap::new(),
                expected_precision: parko_core::backend::PrecisionMode::FP32,
            })
        }
        fn run(
            &self,
            _model: &parko_core::backend::ModelHandle,
            _inputs: &TensorBatch,
        ) -> Result<TensorBatch<'static>, parko_core::backend::BackendError> {
            std::thread::sleep(std::time::Duration::from_millis(400));
            let mut map = HashMap::new();
            map.insert(
                "cmd_vel_linear".to_string(),
                parko_core::backend::TensorStorage::Owned(vec![2.0_f32]),
            );
            map.insert(
                "cmd_vel_angular".to_string(),
                parko_core::backend::TensorStorage::Owned(vec![0.0_f32]),
            );
            Ok(TensorBatch {
                named_tensors: map,
                metadata: HashMap::new(),
            })
        }
        fn descriptor(&self) -> BackendDescriptor {
            BackendDescriptor::Cpu
        }
    }

    /// WS-0.4 DoD at the TICK level — "hung-backend test MRCs within budget":
    /// a wedged backend must not stall `run_pipeline_tick`; the deadline MRCs
    /// the tick (stopped twist, degraded) well before the backend would have
    /// answered. REAL time (not `start_paused`) — the deadline race against a
    /// blocking thread is exactly what is under test.
    #[tokio::test]
    async fn fault_hung_backend_mrcs_the_tick_within_budget() {
        let backend = Arc::new(HangingBackend);
        let model = backend.load_model("test.onnx").expect("model loads");
        let (tx, _rx) = mpsc::channel::<ControlCommand>(8);
        let comparator = GovernorComparator::new(
            KirraGovernor::new().with_external_rss_gate(),
            KirraGovernor::new().with_external_rss_gate(),
        );
        let infer = Arc::new(Mutex::new(
            InferenceLoop::new(backend, model, tx)
                .with_governor(ComparatorAsGovernor(comparator))
                .with_tick_period(0.05)
                .with_inference_deadline_ms(50),
        ));

        let started = std::time::Instant::now();
        let outcome = run_pipeline_tick(
            &default_config(),
            infer,
            make_frame(105, 0),
            SafetyPosture::Nominal,
        )
        .await;
        let elapsed = started.elapsed();

        // Strictly below the 400 ms hang: the timing proves the DEADLINE cut
        // the tick off, not the backend completing.
        assert!(
            elapsed < std::time::Duration::from_millis(300),
            "a hung backend must not stall the tick; took {elapsed:?}"
        );
        assert_eq!(
            outcome.twist.linear_x_mps, 0.0,
            "deadline breach must publish a stopped twist (linear=0)"
        );
        assert_eq!(
            outcome.twist.angular_z_rads, 0.0,
            "deadline breach must publish a stopped twist (angular=0)"
        );
        assert!(
            outcome.degraded,
            "the deadline-MRC snapshot must be flagged degraded for the audit ledger"
        );
    }

    /// FAULT: the inference backend itself errors. ASSERT fail-closed — the
    /// pipeline emits a stopped twist AND surfaces a structured InferenceError,
    /// never a fail-OPEN pass-through.
    #[tokio::test(start_paused = true)]
    async fn fault_backend_failure_fails_closed() {
        let infer = build_loop_with_backend(Arc::new(FailingBackend));
        let frame = make_frame(104, 0);
        let outcome =
            run_pipeline_tick(&default_config(), infer, frame, SafetyPosture::Nominal).await;
        assert_eq!(
            outcome.twist.linear_x_mps, 0.0,
            "backend failure must safe-stop (linear=0)"
        );
        assert_eq!(
            outcome.twist.angular_z_rads, 0.0,
            "backend failure must safe-stop (angular=0)"
        );
        match outcome.error {
            Some(TickError::InferenceError(_)) => {}
            other => {
                panic!("backend failure must surface InferenceError (fail-closed), got {other:?}")
            }
        }
    }

    // -----------------------------------------------------------------------
    // M2b — `run_pipeline_tick_with_posture_state` exercises the shared
    // `PostureTracker` inside the tick. These tests mirror M1b's
    // adapter-side coverage, applied to parko-ros2's path.
    // -----------------------------------------------------------------------
    //
    // Together they show that the same `PostureTracker` instance has TWO
    // consumers — adapter (M1b) and parko-ros2 (M2b) — with identical
    // fail-closed behaviour. Duplicating the state machine is exactly
    // what M2b exists to prevent.

    use crate::posture_state::ParkoPostureState;
    use kirra_core::FleetPosture;

    /// **No source → Nominal default (preserves the M2 behaviour).**
    /// A node constructed without a posture source must publish the
    /// model output unmodified (subject to the kinematics envelope,
    /// not posture-driven MRC clamping). The 0.1 m/s command stays
    /// at 0.1 m/s — Nominal.
    #[tokio::test(start_paused = true)]
    async fn tick_with_no_posture_source_is_nominal() {
        let (infer, _rx) = build_loop(0.1, 0.2);
        let frame = make_frame(101, 0);
        let state = ParkoPostureState::no_source();
        let outcome =
            run_pipeline_tick_with_posture_state(&default_config(), infer, frame, &state).await;
        assert!(
            outcome.error.is_none(),
            "no-source path must not surface a TickError"
        );
        assert!(
            (outcome.twist.linear_x_mps - 0.1).abs() < 1e-4,
            "no-source default is Nominal — model output ~0.1 m/s passes through; got {}",
            outcome.twist.linear_x_mps
        );
    }

    /// **Source configured, no event yet → Degraded floor.**
    /// The operator's intent to govern is explicit (the source is
    /// configured) but the verifier hasn't confirmed posture yet. The
    /// tracker's pre-first-event seed is Degraded → the governor
    /// applies the MRC cap. A 10 m/s command (well under the 35 m/s
    /// nominal max but over the 5 m/s MRC cap) MUST be clamped.
    #[tokio::test(start_paused = true)]
    async fn tick_with_source_pre_first_event_is_degraded() {
        let (infer, _rx) = build_loop(10.0, 0.1);
        let frame = make_frame(102, 0);
        let state = ParkoPostureState::with_source();
        let outcome =
            run_pipeline_tick_with_posture_state(&default_config(), infer, frame, &state).await;
        assert!(
            outcome.twist.linear_x_mps <= 5.0 + 1e-6,
            "pre-first-event source must derate to Degraded (≤5 m/s MRC); got {}",
            outcome.twist.linear_x_mps
        );
    }

    /// **Source configured, LockedOut event observed → hard stop.**
    /// Mirrors M1b's `locked_out_dominates_*` invariant for the
    /// parko path. The kernel tracker's sticky-LockedOut latch
    /// holds; the governor returns Deny on `SafetyPosture::LockedOut`;
    /// the published twist is zero.
    #[tokio::test(start_paused = true)]
    async fn tick_with_source_after_locked_out_event_is_locked_out() {
        let (infer, _rx) = build_loop(2.5, 0.1);
        let frame = make_frame(103, 0);
        let state = ParkoPostureState::with_source();
        state.observe(FleetPosture::LockedOut);
        let outcome =
            run_pipeline_tick_with_posture_state(&default_config(), infer, frame, &state).await;
        assert_eq!(
            outcome.twist.linear_x_mps, 0.0,
            "LockedOut event must drive the tick to a stopped twist (linear=0)"
        );
        assert_eq!(
            outcome.twist.angular_z_rads, 0.0,
            "LockedOut event must drive the tick to a stopped twist (angular=0)"
        );
    }

    /// **Source configured, Nominal event observed → live posture.**
    /// Once the source confirms Nominal, the tracker exits its
    /// fail-closed seed; subsequent ticks use the full envelope.
    /// A 0.1 m/s request passes through unmodified.
    #[tokio::test(start_paused = true)]
    async fn tick_with_source_after_nominal_event_is_nominal() {
        let (infer, _rx) = build_loop(0.1, 0.2);
        let frame = make_frame(104, 0);
        let state = ParkoPostureState::with_source();
        state.observe(FleetPosture::Nominal);
        let outcome =
            run_pipeline_tick_with_posture_state(&default_config(), infer, frame, &state).await;
        assert!(outcome.error.is_none());
        assert!(
            (outcome.twist.linear_x_mps - 0.1).abs() < 1e-4,
            "Nominal observation must release the Degraded seed; got {}",
            outcome.twist.linear_x_mps
        );
    }

    // =======================================================================
    // WS-0.1 / #G2 — the fail-closed RSS default and the live scene→RSS→gate
    // edge, proven at the TICK level (the same composition the node runs).
    // =======================================================================

    /// THE DoD TEST (default axis) — "default posture without RSS input is
    /// not-safe", proven THROUGH `run_pipeline_tick`: a loop whose governors
    /// were never fed an RSS verdict and never declared external gating
    /// publishes a STOPPED twist for a command the envelope would admit.
    /// (Before #G2, the `safe: true` construction default let this through.)
    #[tokio::test(start_paused = true)]
    async fn unfed_governor_tick_holds_at_zero() {
        let mut outputs: HashMap<String, Vec<f32>> = HashMap::new();
        outputs.insert("cmd_vel_linear".to_string(), vec![0.1]);
        outputs.insert("cmd_vel_angular".to_string(), vec![0.0]);
        let backend = Arc::new(MockBackend::new(outputs, BackendDescriptor::Cpu));
        let model = backend.load_model("test.onnx").expect("mock model loads");
        let (tx, _rx) = mpsc::channel::<ControlCommand>(8);
        // UNFED governors — no update_rss_state, no with_external_rss_gate.
        let comparator = GovernorComparator::new(KirraGovernor::new(), KirraGovernor::new());
        let infer = Arc::new(Mutex::new(
            InferenceLoop::new(backend, model, tx)
                .with_governor(ComparatorAsGovernor(comparator))
                .with_tick_period(0.05),
        ));
        let outcome = run_pipeline_tick(
            &default_config(),
            infer,
            make_frame(201, 0),
            SafetyPosture::Nominal,
        )
        .await;
        assert_eq!(
            outcome.twist.linear_x_mps, 0.0,
            "an unfed governor must HOLD at zero through the live tick (fail-closed default)"
        );
        assert_eq!(outcome.twist.angular_z_rads, 0.0);
    }

    /// THE DoD TEST (scene axis) — "injected unsafe scene MRCs the live
    /// tick": the node's exact live composition (`run_pipeline_tick` →
    /// `apply_object_rss_gate`) with an object dead ahead stops the tick and
    /// tags `ObjectRssBreach`; the same composition with a verified-clear
    /// scene publishes the governed command.
    #[tokio::test(start_paused = true)]
    async fn injected_unsafe_scene_mrcs_the_live_tick() {
        use crate::taj_objects::{apply_object_rss_gate, courier_rss_params, ObjectSnapshot};
        use kirra_core::corridor::Point;
        use kirra_core::trajectory::PerceivedObject;

        let params = courier_rss_params(&crate::CourierPlatformProfile::courier_reference());
        let now = current_time_ms();

        // Unsafe scene: an ONCOMING object 0.5 m dead ahead closing at 2 m/s —
        // far inside the head-on RSS bound for any moving ego (the first-tick
        // accel clamp bounds the ego to ~0.125 m/s; a stationary far object
        // would be longitudinally SAFE at that speed, which is correct RSS,
        // not a gate miss).
        let blocker = PerceivedObject {
            id: 1,
            pos: Point { x_m: 0.5, y_m: 0.0 },
            velocity_mps: 2.0,
            heading_rad: 0.0,
            vel: Point {
                x_m: -2.0,
                y_m: 0.0,
            },
        };
        let unsafe_snapshot = ObjectSnapshot::from_objects(&[blocker], now);

        let (infer, _rx) = build_loop(1.0, 0.0);
        let tick = run_pipeline_tick(
            &default_config(),
            infer,
            make_frame(202, 0),
            SafetyPosture::Nominal,
        )
        .await;
        assert!(
            tick.twist.linear_x_mps > 0.0,
            "precondition: the tick admits motion"
        );
        let gated = apply_object_rss_gate(tick, Some(&unsafe_snapshot), &params, 500, now);
        assert_eq!(
            gated.twist.linear_x_mps, 0.0,
            "an injected unsafe scene must MRC the live tick"
        );
        assert_eq!(gated.error, Some(TickError::ObjectRssBreach));

        // Control: a fresh verified-clear scene admits the governed command.
        let clear_snapshot = ObjectSnapshot::from_objects(&[], now);
        let (infer2, _rx2) = build_loop(0.1, 0.0);
        let tick2 = run_pipeline_tick(
            &default_config(),
            infer2,
            make_frame(203, 0),
            SafetyPosture::Nominal,
        )
        .await;
        let gated2 = apply_object_rss_gate(tick2, Some(&clear_snapshot), &params, 500, now);
        assert!(
            gated2.error.is_none(),
            "a verified-clear scene passes; got {:?}",
            gated2.error
        );
        assert!(gated2.twist.linear_x_mps > 0.0);
    }

    // =======================================================================
    // EP-05 — the OOD monitor's live per-tick escalation, proven THROUGH
    // `run_pipeline_tick_with_ood` (the composition the node runs when
    // KIRRA_OOD_ENABLED arms the feed).
    // =======================================================================

    use crate::ood_feed::OodFeed;
    use parko_core::ood::{CalibrationBaseline, OodMonitor};

    /// Deterministic nominal-confidence sequence (≈uniform over [0.6, 0.9)) —
    /// used for BOTH the baseline corpus and the in-distribution live window,
    /// so a same-distribution window reads as Stable.
    fn nominal_conf(i: usize, n: usize) -> f64 {
        0.6 + 0.3 * ((i * 37 % n) as f64 / n as f64)
    }

    fn nominal_ood_feed() -> OodFeed {
        let corpus: Vec<f64> = (0..200).map(|i| nominal_conf(i, 200)).collect();
        let baseline = CalibrationBaseline::from_samples(&corpus, 10, 0.0, 1.0).unwrap();
        OodFeed::new(OodMonitor::new(baseline), 128)
    }

    /// THE DoD TEST (severe axis): a collapsed confidence stream — the whole
    /// window piling into the lowest bins — escalates the Nominal source to
    /// LockedOut, and the tick publishes a STOPPED twist for a command the
    /// envelope would otherwise admit.
    #[tokio::test(start_paused = true)]
    async fn ood_shifted_stream_locks_out_the_tick() {
        let mut feed = nominal_ood_feed();
        for _ in 0..100 {
            feed.observe(0.05);
        }
        let (infer, _rx) = build_loop(0.1, 0.0);
        let outcome = run_pipeline_tick_with_ood(
            &default_config(),
            infer,
            make_frame(301, 0),
            SafetyPosture::Nominal,
            &feed,
        )
        .await;
        assert_eq!(
            outcome.twist.linear_x_mps, 0.0,
            "a severe distribution shift must stop the tick (LockedOut escalation)"
        );
        assert_eq!(outcome.twist.angular_z_rads, 0.0);
    }

    /// THE DoD TEST (moderate axis): a moderately shifted stream derates the
    /// tick at least to the Degraded MRC cap — a 10 m/s request is clamped
    /// to ≤ 5 m/s (or stopped, if the shift reads severe).
    #[tokio::test(start_paused = true)]
    async fn ood_moderate_shift_derates_the_tick_to_mrc_cap() {
        let mut feed = nominal_ood_feed();
        for i in 0..100 {
            // Confidence sagging toward the low-mid range — a moderate shift.
            feed.observe(0.35 + 0.3 * ((i * 37 % 100) as f64 / 100.0));
        }
        let (infer, _rx) = build_loop(10.0, 0.0);
        let outcome = run_pipeline_tick_with_ood(
            &default_config(),
            infer,
            make_frame(302, 0),
            SafetyPosture::Nominal,
            &feed,
        )
        .await;
        assert!(
            outcome.twist.linear_x_mps <= 5.0 + 1e-9,
            "a moderate shift must derate at least to the Degraded MRC cap (≤5 m/s); got {}",
            outcome.twist.linear_x_mps
        );
    }

    /// Control (false-positive budget at the tick level): an in-distribution
    /// window does NOT escalate — the 0.1 m/s command passes untouched.
    #[tokio::test(start_paused = true)]
    async fn ood_nominal_stream_leaves_the_tick_alone() {
        let mut feed = nominal_ood_feed();
        for i in 0..100 {
            feed.observe(nominal_conf(i, 100));
        }
        let (infer, _rx) = build_loop(0.1, 0.2);
        let outcome = run_pipeline_tick_with_ood(
            &default_config(),
            infer,
            make_frame(303, 0),
            SafetyPosture::Nominal,
            &feed,
        )
        .await;
        assert!(outcome.error.is_none());
        assert!(
            (outcome.twist.linear_x_mps - 0.1).abs() < 1e-4,
            "an in-distribution window must not derate the tick; got {}",
            outcome.twist.linear_x_mps
        );
    }

    /// Absent-input no-op: an under-filled window (no evidence this tick) is
    /// byte-identical to the ungated tick — a quiet start never flaps posture.
    #[tokio::test(start_paused = true)]
    async fn ood_under_filled_window_is_a_noop() {
        let mut feed = nominal_ood_feed();
        feed.observe(0.05); // low — but one sample is no evidence
        let (infer, _rx) = build_loop(0.1, 0.2);
        let outcome = run_pipeline_tick_with_ood(
            &default_config(),
            infer,
            make_frame(304, 0),
            SafetyPosture::Nominal,
            &feed,
        )
        .await;
        assert!(outcome.error.is_none());
        assert!(
            (outcome.twist.linear_x_mps - 0.1).abs() < 1e-4,
            "an under-filled window is a no-op; got {}",
            outcome.twist.linear_x_mps
        );
    }
}
