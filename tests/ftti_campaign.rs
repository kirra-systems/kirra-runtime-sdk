// tests/ftti_campaign.rs
//
// Host-side FTTI fault campaign: how long each fault class takes to reach a
// safe stop, measured through the REAL fail-closed code, no robot needed.
//
// WHAT RUNS FOR REAL (nothing below is re-implemented here):
//   - the in-line governor: `kirra_inline_governor::{GovernorStation,
//     ActuatorStation, govern_and_release}` over the real seqlock region
//     (`InProcessRegion` + `publish`), i.e. `decide_cycle` → release token →
//     verify-before-release;
//   - the posture routing gate: `posture_cache::route_command_verdict`
//     (the single decision authority behind `should_route_command`);
//   - the SG-003 dead-man's switch: the SPAWNED telemetry watchdog task
//     (`spawn_telemetry_watchdog_with_clock`) feeding the SPAWNED posture
//     engine worker (`start_posture_engine_worker`) over an in-memory store,
//     driven on paused tokio time + a `VirtualClock`;
//   - the SS-002 motor consumer: `kirra_actuation_consumer::MotorConsumer`
//     (release gate, liveness deadline, decel-to-zero ramp, silence).
//
// WHAT IS HARNESS GLUE (stated so nobody mistakes it for product code):
//   - the per-period control loop that calls the stations in order
//     (planner publish → posture gate → governor/actuator → signed twist frame
//     → consumer `on_frame` → consumer `on_tick`). On the R2 the verifier→consumer
//     hop is HTTP + DDS; here it is a direct call, so transport latency is zero.
//   - the posture-cache refresher for the stale-cache class (a fresh
//     `CachedFleetPosture` every `POSTURE_REFRESH_INTERVAL_MS`, then it stops).
//
// TIME. Every latency in the table is in the control-loop's own (virtual)
// millisecond domain: the result of the fail-closed LOGIC and its cadences
// (sweep period, control period, liveness deadline, ramp), with compute time
// taken as zero. Each trial randomises the fault's phase against those
// cadences (seeded, reproducible), so the histogram shows the real spread.
// The `host_step_ns` column is the wall-clock cost of the detecting step on
// this host — INDICATIVE only, never WCET
// (docs/safety/WCET_MEASUREMENT_METHODOLOGY.md).
//
// BUDGETS. Detection budgets come from docs/safety/SAFETY_GOALS.md where a
// kernel goal exists (SG-003 2100 ms, SG-005 5000 ms), from the per-cycle
// fail-closed rule (OCCY_SAFETY_GOALS.md SG7/SG9: ≤ 1 control cycle) for the
// in-line channel faults, and from ADR-0033's liveness deadline for a lost
// release. SAFETY_GOALS.md allocates NO fault→zero-output budget; the
// "zero bound" column is the analytic bound of the consumer design
// (detection budget + liveness deadline + decel ramp), and the campaign checks
// the measured value against it.
//
// The test always runs (and fails on any budget breach). To write the
// evidence files, set KIRRA_FTTI_OUT to a directory:
//
//   KIRRA_FTTI_OUT=/tmp/ftti KIRRA_FTTI_TRIALS=500 \
//     cargo test --release --test ftti_campaign -- --nocapture
//
// It writes ftti_trials.csv, ftti_summary.json and FTTI_REPORT.md (table +
// histograms). `robot/evidence_bundle.py --ftti /tmp/ftti` packages them.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ed25519_dalek::SigningKey;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use kirra_actuation_consumer::{ConsumerConfig, FrameOutcome, MotorConsumer, MotorSerial};
use kirra_contract_channel::reference::InProcessRegion;
use kirra_contract_channel::{publish, ContractReader, ContractWriter, VehicleCommandPayload};
use kirra_core::kinematics_contract::VehicleKinematicsContract;
use kirra_inline_governor::{govern_and_release, ActuatorStation, GovernorStation};
use kirra_policy_types::OperationalCommand;
use kirra_release_token::ros_twist::{issue_ros_release, RosTwistPayload};
use kirra_verifier::clock::VirtualClock;
use kirra_verifier::metrics::GateDenialReason;
use kirra_verifier::posture_cache::{
    route_command_verdict, CachedFleetPosture, SharedPostureCache, POSTURE_CACHE_TTL_MS,
    POSTURE_REFRESH_INTERVAL_MS,
};
use kirra_verifier::posture_engine_v2::{now_ms_engine, start_posture_engine_worker};
use kirra_verifier::telemetry_watchdog::{
    spawn_telemetry_watchdog_with_clock, AV_TELEMETRY_TIMEOUT_MS, AV_WATCHDOG_SWEEP_MS,
};
use kirra_verifier::verifier::{
    AppState, FleetPosture, NodeTrustState, RegisteredNode, VerifierOperationMode,
};

// ---------------------------------------------------------------------------
// Deployment numbers: the R2 consumer defaults (robot/run_consumer_r2.sh,
// docs/hardware/ROSMASTER_X3_BRINGUP.md).
// ---------------------------------------------------------------------------
const CONTROL_PERIOD_MS: u64 = 100;
const MISSED_PERIODS: u32 = kirra_actuation_consumer::DEFAULT_MISSED_PERIODS; // 3
const STOP_DECEL_MPS2: f64 = 0.5;
const FRESHNESS_WINDOW_MS: u64 = 200;
/// Cruise speed before the fault. r2.max_speed is 1.5 m/s (CONTRACT_PROFILES.md);
/// 0.5 m/s is a typical indoor floor speed and sets the ramp length.
const CRUISE_MPS: f64 = 0.5;
/// The planner's per-proposal validity window (deadline = publication + this).
const PLANNER_VALIDITY_MS: u64 = 2 * CONTROL_PERIOD_MS;
const WARMUP_TICKS: u64 = 4;
const NS_PER_MS: u64 = 1_000_000;

const SEED: u64 = 0x00F7_7100_2026_1218;
/// Trials per in-line class. The default keeps the plain `cargo test` lane
/// short (the release-token Ed25519 work is slow in debug builds);
/// KIRRA_FTTI_TRIALS=N raises it for an evidence run (run with --release).
const DEFAULT_SYNC_TRIALS: u32 = 20;

fn sync_trials() -> u32 {
    std::env::var("KIRRA_FTTI_TRIALS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_SYNC_TRIALS)
}

/// The stale-sensor class drives two spawned tasks for ~3.5 s of virtual time
/// per trial in 1 ms steps, so it runs a fifth as many trials.
fn sensor_trials() -> u32 {
    (sync_trials() / 5).max(4)
}

/// Decel ramp length in control periods. `+ 1` absorbs the float rounding of the
/// consumer's repeated `current - step` subtraction (it can take one extra step
/// to reach `|current| <= step`).
fn ramp_periods_bound() -> u64 {
    let step = STOP_DECEL_MPS2 * CONTROL_PERIOD_MS as f64 / 1000.0;
    (CRUISE_MPS / step).ceil() as u64 + 1
}

/// Liveness deadline + ramp: from the LAST valid release to the final zero
/// twist the consumer can take at most this long.
fn consumer_stop_bound_ms() -> u64 {
    (u64::from(MISSED_PERIODS) + ramp_periods_bound()) * CONTROL_PERIOD_MS
}

// ---------------------------------------------------------------------------
// Fault classes
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum FaultClass {
    StaleSensor,
    TornShmFrame,
    StalledPlanner,
    MissedRelease,
    StalePostureCache,
}

impl FaultClass {
    fn name(self) -> &'static str {
        match self {
            Self::StaleSensor => "stale_sensor",
            Self::TornShmFrame => "torn_shm_frame",
            Self::StalledPlanner => "stalled_planner",
            Self::MissedRelease => "missed_release",
            Self::StalePostureCache => "stale_posture_cache",
        }
    }

    /// What "fault onset" means for this class.
    fn onset(self) -> &'static str {
        match self {
            Self::StaleSensor => "last telemetry report before the sensor went silent",
            Self::TornShmFrame => "planner dies mid-write (seqlock generation left odd)",
            Self::StalledPlanner => "planner stops publishing",
            Self::MissedRelease => "release frames stop reaching the consumer",
            Self::StalePostureCache => "last successful posture-cache refresh",
        }
    }

    /// What "detected" means: the first fail-closed state change.
    fn detection(self) -> &'static str {
        match self {
            Self::StaleSensor => "node Untrusted + fleet posture LockedOut (watchdog → engine)",
            Self::TornShmFrame => "governor SafeStop (RetryExhausted) — no release token",
            Self::StalledPlanner => "governor SafeStop (sequence not advanced) — no release token",
            Self::MissedRelease => "consumer liveness deadline → decel ramp begins",
            Self::StalePostureCache => "gate denies ActuatorMotion (PostureCacheStale)",
        }
    }

    fn detect_budget_ms(self) -> u64 {
        match self {
            Self::StaleSensor => AV_TELEMETRY_TIMEOUT_MS + AV_WATCHDOG_SWEEP_MS,
            Self::TornShmFrame | Self::StalledPlanner => CONTROL_PERIOD_MS,
            Self::MissedRelease => (u64::from(MISSED_PERIODS) + 1) * CONTROL_PERIOD_MS,
            // SG-005 bounds the cache AGE at which a command may still be
            // evaluated; the gate is evaluation-driven, so the denial lands on
            // the first command at age >= TTL — up to one period after it.
            Self::StalePostureCache => POSTURE_CACHE_TTL_MS + CONTROL_PERIOD_MS,
        }
    }

    fn budget_source(self) -> &'static str {
        match self {
            Self::StaleSensor => "SG-003 FTTI (2000 + 100 ms)",
            Self::TornShmFrame | Self::StalledPlanner => {
                "per-cycle fail-closed (OCCY SG7/SG9: <= 1 control cycle)"
            }
            Self::MissedRelease => "ADR-0033 liveness deadline (3 periods, first tick past it)",
            Self::StalePostureCache => {
                "SG-005 TTL 5000 ms + one command period (evaluation-driven gate)"
            }
        }
    }

    /// Analytic fault→zero bound. Upstream classes stop releases at detection,
    /// so the consumer bound is added on top; a lost release IS the consumer's
    /// own fault, so its bound is the consumer's alone.
    fn zero_bound_ms(self) -> u64 {
        match self {
            Self::MissedRelease => consumer_stop_bound_ms(),
            other => other.detect_budget_ms() + consumer_stop_bound_ms(),
        }
    }
}

// ---------------------------------------------------------------------------
// The rig: real stations, harness loop
// ---------------------------------------------------------------------------

/// The consumer's serial seam, recording (virtual time, linear) per write.
#[derive(Default)]
struct TimedSerial {
    now_ms: u64,
    writes: Vec<(u64, f64)>,
}

impl MotorSerial for TimedSerial {
    type Error = Infallible;
    fn write_twist(&mut self, linear_mps: f64, _angular_rad_s: f64) -> Result<(), Infallible> {
        self.writes.push((self.now_ms, linear_mps));
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct TickObs {
    gate_denied: bool,
    governor_refused: bool,
    host_step_ns: u64,
}

struct Rig {
    region: InProcessRegion,
    governor: GovernorStation,
    actuator: ActuatorStation,
    consumer: MotorConsumer<TimedSerial>,
    governor_key: SigningKey,
    planner_seq: u64,
    twist_seq: u64,
}

impl Rig {
    fn new() -> Self {
        let governor_key = SigningKey::from_bytes(&[0x5A; 32]);
        let governor = GovernorStation::new(
            VehicleKinematicsContract::nominal_reference_profile(),
            governor_key.clone(),
        );
        let actuator = ActuatorStation::new(governor.verifying_key());
        let consumer = MotorConsumer::new(
            governor_key.verifying_key(),
            ConsumerConfig {
                freshness_window_ms: FRESHNESS_WINDOW_MS,
                control_period_ms: CONTROL_PERIOD_MS,
                missed_periods: MISSED_PERIODS,
                stop_decel_mps2: STOP_DECEL_MPS2,
            },
            TimedSerial::default(),
        )
        .expect("valid consumer config");
        Self {
            region: InProcessRegion::new(),
            governor,
            actuator,
            consumer,
            governor_key,
            planner_seq: 0,
            twist_seq: 0,
        }
    }

    /// The planner (DOER) publishes one cruise proposal under the seqlock.
    fn planner_publish(&mut self, t_ms: u64) {
        self.planner_seq += 1;
        let p = VehicleCommandPayload {
            linear_velocity_mps: CRUISE_MPS,
            current_velocity_mps: CRUISE_MPS,
            delta_time_s: CONTROL_PERIOD_MS as f64 / 1000.0,
            steering_angle_deg: 0.0,
            current_steering_angle_deg: 0.0,
        };
        let gen = self.region.load_generation();
        let view = p.to_view(
            gen,
            self.planner_seq,
            t_ms * NS_PER_MS,
            (t_ms + PLANNER_VALIDITY_MS) * NS_PER_MS,
        );
        publish(&self.region, gen, &view);
    }

    /// The planner dies mid-write: the seqlock generation is left odd.
    fn tear_region(&self) {
        let gen = self.region.load_generation();
        self.region.store_generation(gen | 1);
    }

    /// One control period: posture gate → governor/actuator → signed twist →
    /// consumer frame (if the link is up) → consumer liveness tick.
    fn tick(&mut self, t_ms: u64, gate: Result<(), GateDenialReason>, link_up: bool) -> TickObs {
        let start = Instant::now();
        let mut obs = TickObs::default();
        self.consumer.serial_mut().now_ms = t_ms;
        if gate.is_err() {
            obs.gate_denied = true;
        } else {
            match govern_and_release(
                &mut self.governor,
                &mut self.actuator,
                &self.region,
                t_ms * NS_PER_MS,
            ) {
                Ok(released) => {
                    self.twist_seq += 1;
                    let payload = RosTwistPayload {
                        sequence: self.twist_seq,
                        issued_at_ms: t_ms,
                        linear_mps: released.command.linear_velocity_mps,
                        angular_rad_s: 0.0,
                    };
                    if link_up {
                        let token = issue_ros_release(&payload, &self.governor_key);
                        let outcome = self
                            .consumer
                            .on_frame(&payload.encode(), Some(&token), t_ms);
                        assert!(
                            matches!(outcome, FrameOutcome::Released { .. }),
                            "a governor-released frame must pass the consumer gate: {outcome:?}"
                        );
                    }
                }
                Err(_) => obs.governor_refused = true,
            }
        }
        self.consumer.on_tick(t_ms);
        obs.host_step_ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        obs
    }

    /// (first ramp write, first zero write) strictly after `onset_ms`.
    fn stop_times_after(&self, onset_ms: u64) -> (Option<u64>, Option<u64>) {
        let writes = &self.consumer.serial().writes;
        let ramp = writes
            .iter()
            .find(|(t, l)| *t > onset_ms && *l < CRUISE_MPS)
            .map(|(t, _)| *t);
        let zero = writes
            .iter()
            .find(|(t, l)| *t > onset_ms && *l == 0.0)
            .map(|(t, _)| *t);
        (ramp, zero)
    }
}

// ---------------------------------------------------------------------------
// Trial records
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Trial {
    class: FaultClass,
    trial: u32,
    onset_ms: u64,
    detect_ms: u64,
    deny_ms: u64,
    ramp_ms: u64,
    zero_ms: u64,
    host_step_ns: Option<u64>,
    /// Stale cache only: the oldest cache age any ADMITTED command saw.
    max_admitted_age_ms: Option<u64>,
}

impl Trial {
    fn fault_to_detect(&self) -> u64 {
        self.detect_ms - self.onset_ms
    }
    fn fault_to_zero(&self) -> u64 {
        self.zero_ms - self.onset_ms
    }
}

// ---------------------------------------------------------------------------
// Synchronous classes: torn frame, stalled planner, missed release, stale cache
// ---------------------------------------------------------------------------

fn run_sync_trial(class: FaultClass, trial: u32, rng: &mut StdRng) -> Trial {
    let mut rig = Rig::new();
    let p = CONTROL_PERIOD_MS;

    // Stale cache: refresher with a random phase; the onset is a refresh
    // instant after warm-up (the last one that ever happens).
    let refresh_phase = rng.gen_range(1..POSTURE_REFRESH_INTERVAL_MS);
    let onset_ms = match class {
        FaultClass::StalePostureCache => {
            let mut r = refresh_phase;
            while r < WARMUP_TICKS * p {
                r += POSTURE_REFRESH_INTERVAL_MS;
            }
            r
        }
        _ => WARMUP_TICKS * p + rng.gen_range(1..p),
    };
    let mut cache = Some(CachedFleetPosture::new_with_generation(
        FleetPosture::Nominal,
        1,
        0,
    ));
    let mut cache_gen = 1u64;
    let mut next_refresh = refresh_phase;

    let mut torn = false;
    let mut detect: Option<(u64, u64)> = None;
    let mut deny_ms: Option<u64> = None;
    let mut max_admitted_age = 0u64;
    let horizon = onset_ms + class.zero_bound_ms() + 20 * p;

    let mut t = p;
    while t <= horizon {
        let after = t > onset_ms;

        // Refresher (stale-cache class only; others keep a fresh Nominal cache).
        if class == FaultClass::StalePostureCache {
            while next_refresh <= t && next_refresh <= onset_ms {
                cache_gen += 1;
                cache = Some(CachedFleetPosture::new_with_generation(
                    FleetPosture::Nominal,
                    cache_gen,
                    next_refresh,
                ));
                next_refresh += POSTURE_REFRESH_INTERVAL_MS;
            }
        } else {
            cache_gen += 1;
            cache = Some(CachedFleetPosture::new_with_generation(
                FleetPosture::Nominal,
                cache_gen,
                t,
            ));
        }

        // Planner side.
        match class {
            FaultClass::TornShmFrame if after => {
                if !torn {
                    rig.tear_region();
                    torn = true;
                }
            }
            FaultClass::StalledPlanner if after => {}
            _ => rig.planner_publish(t),
        }

        let gate = route_command_verdict(&cache, t, OperationalCommand::ActuatorMotion);
        if gate.is_ok() {
            if let Some(c) = &cache {
                max_admitted_age = max_admitted_age.max(t.saturating_sub(c.generated_at_ms));
            }
        }
        let link_up = !(class == FaultClass::MissedRelease && after);
        let obs = rig.tick(t, gate, link_up);

        if !after {
            assert!(
                !obs.gate_denied && !obs.governor_refused,
                "{}: trial {trial} refused BEFORE the fault at t={t}",
                class.name()
            );
        } else {
            if obs.gate_denied && deny_ms.is_none() {
                deny_ms = Some(t);
            }
            if obs.governor_refused && deny_ms.is_none() {
                deny_ms = Some(t);
            }
            let detected_now = match class {
                FaultClass::TornShmFrame | FaultClass::StalledPlanner => obs.governor_refused,
                FaultClass::StalePostureCache => obs.gate_denied,
                FaultClass::MissedRelease => rig.stop_times_after(onset_ms).0 == Some(t),
                FaultClass::StaleSensor => unreachable!("async class"),
            };
            if detected_now && detect.is_none() {
                detect = Some((t, obs.host_step_ns));
            }
            if rig.consumer.is_silent() {
                break;
            }
        }
        t += p;
    }

    let (ramp, zero) = rig.stop_times_after(onset_ms);
    let (detect_ms, host) = detect
        .unwrap_or_else(|| panic!("{}: trial {trial} never detected the fault", class.name()));
    let deny_ms = match class {
        // A lost release does not stop the governor; "deny" = consumer detection.
        FaultClass::MissedRelease => detect_ms,
        _ => deny_ms.expect("upstream classes must deny"),
    };
    Trial {
        class,
        trial,
        onset_ms,
        detect_ms,
        deny_ms,
        ramp_ms: ramp.expect("consumer must begin its ramp"),
        zero_ms: zero.expect("consumer must reach a zero twist"),
        host_step_ns: Some(host),
        max_admitted_age_ms: (class == FaultClass::StalePostureCache).then_some(max_admitted_age),
    }
}

// ---------------------------------------------------------------------------
// Async class: stale sensor through the spawned watchdog + posture engine
// ---------------------------------------------------------------------------

const SENSORS: [&str; 2] = ["lidar_front", "camera_front"];
const FAULTED_SENSOR: &str = "lidar_front";

fn insert_node(app: &Arc<AppState>, node_id: &str, at_ms: u64) {
    app.fleet.nodes.insert(
        node_id.to_string(),
        RegisteredNode {
            node_id: node_id.to_string(),
            status: NodeTrustState::Trusted,
            registered_at_ms: at_ms,
            last_trust_update_ms: at_ms,
            ak_public_pem: None,
            expected_pcr16_digest_hex: None,
            site: None,
            firmware_version: None,
        },
    );
}

fn watchdog_sweeps(app: &Arc<AppState>) -> u64 {
    app.observability
        .deadline_registry
        .stats("telemetry_watchdog")
        .map(|s| s.cycles())
        .unwrap_or(0)
}

/// Let the spawned tasks (and their spawn_blocking work) settle WITHOUT moving
/// virtual time, until `done()` holds. Panics after 10 s of wall time.
async fn settle(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::task::yield_now().await;
        std::thread::sleep(Duration::from_micros(50));
    }
}

fn run_stale_sensor_trial(trial: u32, rng: &mut StdRng) -> Trial {
    let report_phase = rng.gen_range(1..AV_WATCHDOG_SWEEP_MS);
    let control_phase = rng.gen_range(1..CONTROL_PERIOD_MS);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("runtime");
    rt.block_on(async move {
        use kirra_persistence::VerifierStore;

        // Virtual time starts at wall time so the engine's own (wall-clock)
        // cache stamps stay in the same domain as the virtual clock.
        let base = now_ms_engine();
        let clock = VirtualClock::starting_at(base);
        let store = VerifierStore::new(":memory:").expect("in-memory store");
        let app = Arc::new(AppState::new(store, VerifierOperationMode::Active));
        for s in SENSORS {
            app.store
                .with(|st| st.register_av_subsystem_meta(s, "Perception", s, 0.70, 0))
                .expect("register sensor");
            app.store
                .with(|st| st.touch_av_telemetry_timestamp(s, base))
                .expect("seed telemetry");
            insert_node(&app, s, base);
        }
        insert_node(&app, "perception_fusion", base);
        app.fleet.dependency_graph.insert(
            "perception_fusion".to_string(),
            SENSORS.iter().map(|s| s.to_string()).collect(),
        );
        let cache: SharedPostureCache = Arc::new(std::sync::RwLock::new(Some(
            // Generation 0: the engine's first recalc (generation 1) must win
            // the generation-monotonic replace.
            CachedFleetPosture::new_with_generation(FleetPosture::Nominal, 0, base),
        )));

        let tx = start_posture_engine_worker(Arc::clone(&app), cache.clone());
        spawn_telemetry_watchdog_with_clock(
            Arc::clone(&app),
            tx,
            cache.clone(),
            Arc::clone(&clock) as Arc<dyn kirra_verifier::clock::Clock>,
        );
        let t0 = tokio::time::Instant::now();
        settle("first watchdog sweep", || watchdog_sweeps(&app) >= 1).await;

        // The faulted sensor's last report lands ~1 s in, at a random phase.
        let onset_rel = 10 * AV_WATCHDOG_SWEEP_MS + report_phase;
        let onset_ms = base + onset_rel;
        let horizon = onset_rel + FaultClass::StaleSensor.zero_bound_ms() + 2_000;

        let mut rig = Rig::new();
        let mut untrusted_ms = None;
        let mut deny_ms = None;
        let mut ms = 0u64;
        while ms < horizon {
            ms += 1;
            let now = base + ms;
            clock.set_ms(now);
            tokio::time::advance(Duration::from_millis(1)).await;
            assert_eq!(
                tokio::time::Instant::now().duration_since(t0),
                Duration::from_millis(ms),
                "tokio time drifted from the virtual clock"
            );
            // Every sweep due by now must have run before anything else at `now`.
            let due = ms / AV_WATCHDOG_SWEEP_MS + 1;
            settle("watchdog sweep", || watchdog_sweeps(&app) >= due).await;

            if untrusted_ms.is_none() {
                let st = app
                    .fleet
                    .nodes
                    .get(FAULTED_SENSOR)
                    .map(|n| n.status.clone());
                if let Some(NodeTrustState::Untrusted(_)) = st {
                    assert!(now > onset_ms, "sensor marked Untrusted before the fault");
                    untrusted_ms = Some(now);
                    // The engine worker recomputes posture off this trigger; it
                    // must land before virtual time moves on.
                    settle("posture LockedOut", || {
                        matches!(
                            cache.read().unwrap().as_ref().map(|c| c.posture),
                            Some(FleetPosture::LockedOut)
                        )
                    })
                    .await;
                }
            }

            // Sensor reports (every sweep period, at its own phase).
            if ms % AV_WATCHDOG_SWEEP_MS == report_phase {
                for s in SENSORS {
                    if s == FAULTED_SENSOR && now > onset_ms {
                        continue; // silent
                    }
                    app.store
                        .with(|st| st.touch_av_telemetry_timestamp(s, now))
                        .expect("telemetry touch");
                }
            }

            // Control loop (planner → gate → governor → consumer).
            if ms % CONTROL_PERIOD_MS == control_phase {
                rig.planner_publish(now);
                let snapshot = *cache.read().unwrap();
                let gate =
                    route_command_verdict(&snapshot, now, OperationalCommand::ActuatorMotion);
                let obs = rig.tick(now, gate, true);
                if untrusted_ms.is_none() {
                    assert!(!obs.gate_denied, "gate denied before detection at {now}");
                }
                if obs.gate_denied && deny_ms.is_none() {
                    deny_ms = Some(now);
                }
                if deny_ms.is_some() && rig.consumer.is_silent() {
                    break;
                }
            }
        }

        let (ramp, zero) = rig.stop_times_after(onset_ms);
        Trial {
            class: FaultClass::StaleSensor,
            trial,
            onset_ms,
            detect_ms: untrusted_ms.expect("watchdog never marked the silent sensor"),
            deny_ms: deny_ms.expect("gate never denied after LockedOut"),
            ramp_ms: ramp.expect("consumer must begin its ramp"),
            zero_ms: zero.expect("consumer must reach a zero twist"),
            host_step_ns: None,
            max_admitted_age_ms: None,
        }
    })
}

// ---------------------------------------------------------------------------
// Statistics + report
// ---------------------------------------------------------------------------

fn percentile(sorted: &[u64], p: f64) -> u64 {
    // Nearest-rank.
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

struct Stats {
    n: usize,
    min: u64,
    p50: u64,
    p99: u64,
    max: u64,
}

fn stats(mut v: Vec<u64>) -> Stats {
    v.sort_unstable();
    Stats {
        n: v.len(),
        min: v[0],
        p50: percentile(&v, 50.0),
        p99: percentile(&v, 99.0),
        max: v[v.len() - 1],
    }
}

fn histogram(values: &[u64], bins: u64) -> Vec<(u64, u64, usize)> {
    let lo = *values.iter().min().unwrap();
    let hi = *values.iter().max().unwrap();
    let width = (hi - lo + 1).div_ceil(bins);
    let width = width.max(1);
    let mut out = Vec::new();
    let mut start = lo;
    while start <= hi {
        let end = start + width; // [start, end)
        let count = values.iter().filter(|v| **v >= start && **v < end).count();
        out.push((start, end, count));
        start = end;
    }
    out
}

fn write_evidence(dir: &Path, by_class: &BTreeMap<FaultClass, Vec<Trial>>) {
    std::fs::create_dir_all(dir).expect("create KIRRA_FTTI_OUT");

    // CSV — one row per trial.
    let mut csv = String::from(
        "class,trial,onset_ms,detect_ms,deny_ms,ramp_ms,zero_ms,fault_to_detect_ms,\
         fault_to_deny_ms,fault_to_zero_ms,host_step_ns,max_admitted_age_ms\n",
    );
    for trials in by_class.values() {
        for t in trials {
            csv.push_str(&format!(
                "{},{},{},{},{},{},{},{},{},{},{},{}\n",
                t.class.name(),
                t.trial,
                t.onset_ms,
                t.detect_ms,
                t.deny_ms,
                t.ramp_ms,
                t.zero_ms,
                t.fault_to_detect(),
                t.deny_ms - t.onset_ms,
                t.fault_to_zero(),
                t.host_step_ns.map(|n| n.to_string()).unwrap_or_default(),
                t.max_admitted_age_ms
                    .map(|n| n.to_string())
                    .unwrap_or_default(),
            ));
        }
    }
    std::fs::write(dir.join("ftti_trials.csv"), csv).expect("write csv");

    // Summary JSON + Markdown report.
    let mut classes = Vec::new();
    let mut md = String::new();
    md.push_str("# FTTI fault campaign (host, no robot)\n\n");
    md.push_str(
        "Generated by `tests/ftti_campaign.rs`. Latencies are in the control loop's \
         virtual-time domain: the result of the real fail-closed logic and its cadences, \
         with compute time taken as zero. Each trial randomises the fault phase. \
         `host p99 step` is the wall-clock cost of the detecting step on this host — \
         INDICATIVE, never WCET.\n\n",
    );
    md.push_str(&format!(
        "Deployment numbers (R2 consumer defaults): control period {CONTROL_PERIOD_MS} ms, \
         liveness deadline {MISSED_PERIODS} periods, stop decel {STOP_DECEL_MPS2} m/s², \
         cruise {CRUISE_MPS} m/s, seed `{SEED:#x}`.\n\n"
    ));
    md.push_str(
        "| Fault class | n | Fault → detect ms (min / p50 / p99 / max) | Detect budget | \
         Fault → zero output ms (min / p50 / p99 / max) | Zero bound | Host p99 step | Result |\n\
         |---|---|---|---|---|---|---|---|\n",
    );
    let mut all_pass = true;
    for (class, trials) in by_class {
        let d = stats(trials.iter().map(Trial::fault_to_detect).collect());
        let z = stats(trials.iter().map(Trial::fault_to_zero).collect());
        let host: Vec<u64> = trials.iter().filter_map(|t| t.host_step_ns).collect();
        let host_p99 = (!host.is_empty()).then(|| stats(host).p99);
        let detect_ok = d.max <= class.detect_budget_ms();
        let zero_ok = z.max <= class.zero_bound_ms();
        let age_max = trials.iter().filter_map(|t| t.max_admitted_age_ms).max();
        let age_ok = age_max.is_none_or(|a| a < POSTURE_CACHE_TTL_MS);
        let pass = detect_ok && zero_ok && age_ok;
        all_pass &= pass;
        md.push_str(&format!(
            "| `{}` | {} | {} / {} / {} / {} | {} | {} / {} / {} / {} | {} | {} | {} |\n",
            class.name(),
            d.n,
            d.min,
            d.p50,
            d.p99,
            d.max,
            class.detect_budget_ms(),
            z.min,
            z.p50,
            z.p99,
            z.max,
            class.zero_bound_ms(),
            host_p99
                .map(|n| format!("{:.1} µs", n as f64 / 1000.0))
                .unwrap_or_else(|| "n/a".into()),
            if pass { "PASS" } else { "FAIL" },
        ));
        classes.push(serde_json::json!({
            "class": class.name(),
            "n": d.n,
            "onset": class.onset(),
            "detection": class.detection(),
            "detect_budget_ms": class.detect_budget_ms(),
            "detect_budget_source": class.budget_source(),
            "fault_to_detect_ms": {"min": d.min, "p50": d.p50, "p99": d.p99, "max": d.max},
            "zero_bound_ms": class.zero_bound_ms(),
            "fault_to_zero_ms": {"min": z.min, "p50": z.p50, "p99": z.p99, "max": z.max},
            "host_step_p99_ns": host_p99,
            "max_admitted_cache_age_ms": age_max,
            "pass": pass,
        }));
    }

    md.push_str("\n## Definitions\n\n| Fault class | Onset | Detected when | Budget source |\n|---|---|---|---|\n");
    for class in by_class.keys() {
        md.push_str(&format!(
            "| `{}` | {} | {} | {} |\n",
            class.name(),
            class.onset(),
            class.detection(),
            class.budget_source()
        ));
    }
    md.push_str(&format!(
        "\nZero output = the consumer's final zero twist (SS-002 decel ramp complete). \
         SAFETY_GOALS.md allocates no fault→zero-output budget; the zero bound is the \
         consumer design's analytic bound: detect budget + (liveness deadline + ramp) = \
         detect budget + {} ms.\n",
        consumer_stop_bound_ms()
    ));
    if let Some(a) = by_class
        .get(&FaultClass::StalePostureCache)
        .and_then(|ts| ts.iter().filter_map(|t| t.max_admitted_age_ms).max())
    {
        md.push_str(&format!(
            "\nSG-005 check: the oldest cache any admitted command was evaluated against was \
             {a} ms (must be < {POSTURE_CACHE_TTL_MS} ms).\n"
        ));
    }

    md.push_str("\n## Histograms (fault → detect, ms)\n");
    for (class, trials) in by_class {
        let vals: Vec<u64> = trials.iter().map(Trial::fault_to_detect).collect();
        let hist = histogram(&vals, 10);
        let peak = hist.iter().map(|h| h.2).max().unwrap_or(1).max(1);
        md.push_str(&format!(
            "\n`{}` (n = {})\n\n```\n",
            class.name(),
            vals.len()
        ));
        for (lo, hi, count) in hist {
            let bar = "#".repeat((count * 40).div_ceil(peak));
            md.push_str(&format!("{lo:>6}–{:<6} | {bar:<40} {count}\n", hi - 1));
        }
        md.push_str("```\n");
    }
    std::fs::write(dir.join("FTTI_REPORT.md"), md).expect("write report");

    let summary = serde_json::json!({
        "generator": "tests/ftti_campaign.rs",
        "evidence_class": "HOST-INDICATIVE (virtual-time latencies; host step times are not WCET)",
        "seed": SEED,
        "deployment": {
            "control_period_ms": CONTROL_PERIOD_MS,
            "missed_periods": MISSED_PERIODS,
            "stop_decel_mps2": STOP_DECEL_MPS2,
            "freshness_window_ms": FRESHNESS_WINDOW_MS,
            "cruise_mps": CRUISE_MPS,
        },
        "all_pass": all_pass,
        "classes": classes,
    });
    std::fs::write(
        dir.join("ftti_summary.json"),
        serde_json::to_string_pretty(&summary).expect("json") + "\n",
    )
    .expect("write summary");
}

// ---------------------------------------------------------------------------
// The campaign
// ---------------------------------------------------------------------------

#[test]
fn ftti_fault_campaign() {
    let mut rng = StdRng::seed_from_u64(SEED);
    let mut by_class: BTreeMap<FaultClass, Vec<Trial>> = BTreeMap::new();

    for class in [
        FaultClass::TornShmFrame,
        FaultClass::StalledPlanner,
        FaultClass::MissedRelease,
        FaultClass::StalePostureCache,
    ] {
        let started = Instant::now();
        let n = sync_trials();
        let trials = (0..n).map(|i| run_sync_trial(class, i, &mut rng)).collect();
        eprintln!("ftti: {} x{n} in {:?}", class.name(), started.elapsed());
        by_class.insert(class, trials);
    }
    let started = Instant::now();
    let n = sensor_trials();
    let sensor = (0..n)
        .map(|i| run_stale_sensor_trial(i, &mut rng))
        .collect();
    eprintln!("ftti: stale_sensor x{n} in {:?}", started.elapsed());
    by_class.insert(FaultClass::StaleSensor, sensor);

    if let Some(dir) = std::env::var_os("KIRRA_FTTI_OUT") {
        write_evidence(Path::new(&dir), &by_class);
        eprintln!("FTTI evidence written to {}", Path::new(&dir).display());
    }

    // Every trial must meet its budgets. Fail loudly with the worst case.
    for (class, trials) in &by_class {
        for t in trials {
            assert!(
                t.fault_to_detect() <= class.detect_budget_ms(),
                "{}: trial {} detected in {} ms > budget {} ms ({:?})",
                class.name(),
                t.trial,
                t.fault_to_detect(),
                class.detect_budget_ms(),
                t
            );
            assert!(
                t.fault_to_zero() <= class.zero_bound_ms(),
                "{}: trial {} reached zero in {} ms > bound {} ms ({:?})",
                class.name(),
                t.trial,
                t.fault_to_zero(),
                class.zero_bound_ms(),
                t
            );
            assert!(
                t.detect_ms <= t.deny_ms || *class == FaultClass::StaleSensor,
                "{}: denial before detection ({t:?})",
                class.name()
            );
            assert!(t.ramp_ms <= t.zero_ms, "ramp must precede zero ({t:?})");
            if let Some(age) = t.max_admitted_age_ms {
                assert!(
                    age < POSTURE_CACHE_TTL_MS,
                    "SG-005: a command was admitted against a {age} ms old cache"
                );
            }
        }
    }
}
