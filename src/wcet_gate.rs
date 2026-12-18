// src/wcet_gate.rs
//
// S3 WCET measurement + CI regression gate (issue #115).
//
// FRAMING (important — read this once):
//
// This module characterizes the Governor verdict-path WCET on CI / dev
// hardware and provides a regression gate. It is NOT the certified target-
// hardware WCET. The certified bound is re-measured on the D3 independent
// compute under S8 (#120) — this establishes the method, the structural
// boundedness argument, and a relative bound suitable for catching gross
// regressions in CI.
//
// SAFETY GOAL: SG9 (OCCY_SAFETY_GOALS) / SG-004 + SG-006 + SG-008 + SG-015
// (AEGIS-SG-001) — the safety check fails closed within a proven bound.
// The bound proven here gates CI; re-validated on target by S8 sets the
// SG9 fail-closed timeout for deployment.
//
// LOOP CLOSURE (from SPEED_ENVELOPE.md + ADR-0001):
//   verdict_WCET  +  actuation_latency  <  control_cycle  <  0.5 s reaction
// On any reasonable target (≤ ms-scale control cycle, tens-of-ms actuation
// latency), a sub-100µs verdict WCET fits with multiple orders of magnitude
// of headroom.

// ---------------------------------------------------------------------------
// Structural boundedness argument (Pass A + B1 + B2 + B3 evidence)
// ---------------------------------------------------------------------------
//
// 1. NO HEAP ALLOCATION ON THE VERDICT PATH.
//    Pass A swapped `DenyBreach(String)` -> `DenyBreach(DenyCode)` (Copy,
//    `&'static str` reason), dropped two per-request `.to_string()` on
//    path+method in policy_layer.rs:224/229, and pinned the audit payload
//    types so the producer captures owned-Copy fields only. Pass B2 moved
//    the payload `serde_json::to_string` into the writer task (off the
//    verdict path). See src/audit_writer.rs::write_one for the only
//    serialization site.
//
// 2. EVERY LOOP IS BOUNDED.
//    - validate_vehicle_command (src/gateway/kinematics_contract.rs): no
//      loops. Linear pipeline of P0..P6 guards on a single command. O(1).
//    - validate_cmd_vel (src/gateway/cmd_vel.rs): scalar checks. O(1).
//    - parko-core::rss::lateral_safe_distance + longitudinal_safe_distance:
//      one closure called twice (ego + obj). O(1).
//    - should_route_command (src/posture_cache.rs): pattern match + bool
//      returns. O(1).
//    - resolve_posture (src/gateway/policy_layer.rs): one RwLock read +
//      enum match. O(1).
//    Per-command trajectory horizon length and per-evaluation agent count
//    are bounded by the CALLER's planning loop, not by code within the
//    Governor verdict path. The verdict path itself evaluates ONE command
//    per call.
//
// 3. NO UNBOUNDED RECURSION.
//    No recursion of any kind on the verdict path.
//
// 4. PANIC = ABORT (release).
//    Cargo.toml [profile.release] panic = "abort" (Pass A). Eliminates
//    unwind overhead and ensures any residual panic terminates the process
//    deterministically — caught fail-closed by the watchdog/peer detection.
//
// 5. LOCK-FREE VERDICT PATH (production).
//    - Pass B1: gate (`enforce_posture_routing`) reads `cached_db_epoch:
//      AtomicU64` (Acquire) instead of `store.lock()` + `current_epoch()`.
//    - Pass A: Allow + Clamp arms allocate nothing and never lock.
//    - Pass B2: Deny arm calls `audit_writer_tx.try_send(job)` —
//      tokio mpsc try_send is wait-free on the producer side under
//      bounded backpressure (Full = `Err`, not block).
//    The only `store.lock()` reachable from `policy_layer.rs` is the
//    test-fallback branch executed when `audit_writer_tx` is not
//    installed — unreachable in production main.
//
// 6. TRY_SEND IS O(1) BOUNDED.
//    tokio::sync::mpsc::Sender::try_send is documented as non-blocking
//    and returns immediately on Full / Closed. The queue itself is
//    bounded (AUDIT_QUEUE_BOUND = 2048) so production cannot grow the
//    queue beyond a fixed size.
//
// 7. THE RELEASE-TOKEN CRYPTO IS A SEPARATE, BOUNDED TERM — NOT IN §1–§6.
//    W3 (#1032): the §1–§6 argument bounds the CRYPTO-FREE verdict path
//    (`validate_vehicle_command` + the O(1) posture/cap reads). The ASSEMBLED
//    EP-01 enforced loop (`kirra_inline_governor::govern_and_release`) ALSO
//    mints/verifies a release token per cycle: 2× SHA-256 (payload digest) +
//    one Ed25519 SIGN (GovernorStation) + one Ed25519 verify_strict
//    (ActuatorStation). That crypto term is NOT covered by §1–§6 and must not be
//    folded into the crypto-free verdict budget. It IS still bounded: each op is
//    O(1) in the command (fixed-size 32-byte payload, fixed-size keys/signatures),
//    data-independent in time (no secret-dependent branching in the dalek impls),
//    and allocation-free on the release path. So a finite WCET for the ASSEMBLED
//    loop also exists by construction — but as `verdict_WCET + crypto_WCET`, two
//    SEPARATE budgets (`GOVERNOR_VERDICT_WCET_*` vs `GOVERNOR_RELEASE_TOKEN_WCET_*`
//    below), each with its own evidence. The crypto-free/verdict separation is a
//    CI invariant of its own (`ci/check_verdict_core_purity.py`): a signing op must
//    never slip INTO the verdict path, which is exactly what keeps the two budgets
//    decomposable.
//
// CONCLUSION: a finite WCET for the verdict path exists by construction, and a
// finite WCET for the assembled release loop exists as verdict + a bounded crypto
// term. This module measures both and gates CI against regressions.

// ---------------------------------------------------------------------------
// Budgets
// ---------------------------------------------------------------------------

/// SG9 fail-closed timeout TARGET (microseconds) for deployment hardware —
/// the CRYPTO-FREE verdict path only (W3 #1032).
///
/// This is the verdict-path WCET budget the Governor must stay under on the
/// target SoC. It must fit inside the control-cycle period minus the
/// actuation latency (loop closure: WCET + actuation < cycle < 0.5 s
/// reaction budget per SPEED_ENVELOPE.md). 100 µs is conservative for the
/// O(1) scalar-math kernel proven above (§1–§6); S8 (#120) re-measures on target.
///
/// SCOPE (W3): this budget covers `validate_vehicle_command` + the O(1)
/// posture/cap reads — it does NOT include the release-token crypto (2× SHA-256
/// + Ed25519 sign + verify) the assembled EP-01 loop runs. That term has its own
/// budget below (`GOVERNOR_RELEASE_TOKEN_WCET_TARGET_MICROS`); the two are
/// decomposable precisely because the crypto-free/verdict separation is a CI
/// invariant (`ci/check_verdict_core_purity.py`).
pub const GOVERNOR_VERDICT_WCET_TARGET_MICROS: u64 = 100;

/// TARGET (microseconds) for the ASSEMBLED release-token path — the crypto term
/// the verdict budget above deliberately excludes (W3 #1032).
///
/// The EP-01 enforced loop (`kirra_inline_governor::govern_and_release`) mints and
/// verifies a release token every cycle: 2× SHA-256 + one Ed25519 SIGN + one
/// Ed25519 `verify_strict`. The code's own estimate is ~50–100 µs each for sign
/// and verify on a release build, so ~200–300 µs for the whole crypto term. 500 µs
/// is a conservative target with headroom; it is a SEPARATE budget from the
/// crypto-free verdict path, NOT a revision of it. Both still fit the control cycle
/// with orders of magnitude of headroom against the 0.5 s reaction FTTI (crypto is
/// ~0.06% of it). PROVISIONAL / CI-relative — the certified number is the
/// QNX-target-under-FIFO measurement of the assembled loop (W1 #1027 remainder;
/// `docs/safety/WCET_MEASUREMENT_METHODOLOGY.md`), which the host proxy judge does
/// NOT yet represent. S8 (#120) re-measures on target.
pub const GOVERNOR_RELEASE_TOKEN_WCET_TARGET_MICROS: u64 = 500;

/// CI regression-gate threshold (microseconds) for the assembled release-token
/// loop. Generous (10× the target) for the same CI-hardware-variance reason as
/// the verdict threshold, plus the crypto term's own variance (dalek codepath +
/// the seqlock read/republish). Catches a GROSS regression on the assembled loop
/// (e.g. an accidental extra sign/verify, or an alloc on the release path) — it is
/// NOT certified timing. The certified number is the QNX-target measurement.
pub const GOVERNOR_RELEASE_TOKEN_WCET_CI_THRESHOLD_MICROS: u64 = 5_000;

/// CI regression-gate threshold (microseconds).
///
/// Generous (10× the target budget) to tolerate CI-hardware variance —
/// shared CI runners are typically virtualized, noisier than the target
/// SoC, and may share cores with other jobs. The gate's job is to catch
/// GROSS regressions (e.g. an accidentally re-introduced heap alloc on
/// the hot path, a `Mutex::lock()` slipping back into a verdict arm) —
/// not to prove certifiable timing. The certified number is re-measured
/// on target hardware under S8.
pub const GOVERNOR_VERDICT_WCET_CI_THRESHOLD_MICROS: u64 = 1000;

/// CI regression-gate threshold for the SG2 drivable-space containment
/// check (microseconds).
///
/// The containment check is structurally heavier than the per-command
/// kinematic guards: per call it does
///   `MAX_TRAJECTORY_HORIZON × (left_vertices + right_vertices) × 4`
/// polygon-edge tests at worst case (≈ 50 × 256 × 4 = 51 200 tests).
/// That's ~3 orders of magnitude more scalar work than the per-command
/// checks, so the per-command threshold (1 ms) does not apply directly.
///
/// Since the C1 swept-footprint change each test is a segment-to-segment
/// distance (an orientation-based crossing test, then up to four
/// point-to-segment distances) rather than a single point-to-segment
/// distance — the corner's whole CHORD between consecutive poses is checked,
/// not just its sampled endpoints. Same test COUNT and same `O(poses ×
/// vertices)`, roughly 3× the arithmetic inside each: measured ~340 µs → ~950 µs
/// p99.9 release on the CI-class host, still ~10× under this threshold.
///
/// 10 000 µs is generous for debug-mode CI (where this test runs by
/// default — release builds are ~5–10× faster, putting the same workload
/// well under 1 ms). Same caveat as the per-command threshold: this is
/// CI-relative; S8 (#120) re-measures on the target SoC for the SG9
/// fail-closed timeout setting.
pub const GOVERNOR_CONTAINMENT_WCET_CI_THRESHOLD_MICROS: u64 = 10_000;

/// CI regression-gate threshold for the Track-C perception kinematic-plausibility
/// guard (microseconds), evaluated at PERCEPTION-TICK rate — NOT per command
/// (KIRRA-OCCY-PMON-002, Option B).
///
/// Like the SG2 containment check, this guard is structurally heavier than the
/// O(1) per-command kernel: it is `O(MAX_TRACKED_OBJECTS)` (a finite/structural
/// check + a velocity-magnitude + a teleport implied-speed test per object,
/// `MAX_TRACKED_OBJECTS = 256`). It does NOT fold into the per-command budget —
/// under Option B it runs once per perception frame and publishes a cap; the
/// verdict path only does an O(1) cap read (gated separately by the per-command
/// threshold, see `wcet_perception_cap_read_is_o1`).
///
/// 10 000 µs is generous for debug-mode CI (same caveat / separate-budget
/// rationale as `GOVERNOR_CONTAINMENT_WCET_CI_THRESHOLD_MICROS`); S8 (#120)
/// re-measures on the target SoC. The exact value is provisional — confirmed
/// alongside the tick-rate worker's real cadence at deployment time.
pub const GOVERNOR_PERCEPTION_GUARD_WCET_CI_THRESHOLD_MICROS: u64 = 10_000;

// ---------------------------------------------------------------------------
// Measurement helpers
// ---------------------------------------------------------------------------

/// Measure elapsed-time stats across `iterations` invocations of `f`.
/// Returns `(max_ns, p99_9_ns)`.
///
/// Single-threaded, no warmup, `std::time::Instant` — adequate for a
/// gross-regression CI gate. The gate asserts on **p99.9** (the steady-state
/// regression signal); `max` is reported alongside for diagnostics but is NOT
/// gated, because a single-sample max in an `Instant`-based microbench is
/// dominated by OS / hypervisor jitter (cgroup preemption, steal time, page
/// faults), not code-path work. (F7: earlier docs here and on the module test
/// block claimed the gate asserts on *max* — it does not, and never did; the
/// assertion at `assert_under_budget` is on p99.9. The claim is corrected so
/// the safety case does not mis-cite this host gate as a max-WCET bound — real
/// WCET evidence is the QNX-target-under-FIFO measurement in
/// `docs/safety/WCET_MEASUREMENT_METHODOLOGY.md`, not this CI regression check.)
#[cfg(test)]
fn measure_stats<F: FnMut()>(iterations: u32, mut f: F) -> (u128, u128) {
    // Imported here (function-local, test-only) rather than at module scope:
    // `measure_stats` is the sole user and is itself `#[cfg(test)]`, so a
    // module-level `use std::time::Instant;` is flagged unused by non-test
    // `cargo build` (which is what previously prompted its erroneous removal).
    use std::time::Instant;
    let mut samples: Vec<u128> = Vec::with_capacity(iterations as usize);
    for _ in 0..iterations {
        let t0 = Instant::now();
        f();
        samples.push(t0.elapsed().as_nanos());
    }
    let s = summarize(samples);
    (s.max_ns, s.p999_ns)
}

/// Order statistics of one timing sample set (nanoseconds).
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
struct SampleStats {
    max_ns: u128,
    p999_ns: u128,
    p50_ns: u128,
}

/// Sort `samples` and summarize them. Shared by `measure_stats` and
/// `measure_paired_stats` so both use the identical percentile definition.
#[cfg(test)]
fn summarize(mut samples: Vec<u128>) -> SampleStats {
    samples.sort_unstable();
    let n = samples.len();
    SampleStats {
        max_ns: samples[n - 1],
        p999_ns: samples[(n * 999 / 1000).min(n - 1)],
        p50_ns: samples[n / 2],
    }
}

/// Measure a `target` closure and a same-run `baseline` closure INTERLEAVED, one
/// call of each per iteration, and return `(target stats, baseline stats)`.
///
/// Interleaving is the point: any runner-wide stall (hypervisor steal, a
/// neighbouring job, cgroup throttling) lands on both sample sets in the same
/// window, so the baseline's tail is a same-run measurement of how noisy THIS
/// runner was during THIS test. The call order flips every iteration so neither
/// closure systematically inherits the other's cache / allocator state.
#[cfg(test)]
fn measure_paired_stats<F: FnMut(), G: FnMut()>(
    iterations: u32,
    mut target: F,
    mut baseline: G,
) -> (SampleStats, SampleStats) {
    use std::time::Instant;
    let mut t_samples: Vec<u128> = Vec::with_capacity(iterations as usize);
    let mut b_samples: Vec<u128> = Vec::with_capacity(iterations as usize);
    for i in 0..iterations {
        if i % 2 == 0 {
            let t0 = Instant::now();
            target();
            t_samples.push(t0.elapsed().as_nanos());
            let t1 = Instant::now();
            baseline();
            b_samples.push(t1.elapsed().as_nanos());
        } else {
            let t1 = Instant::now();
            baseline();
            b_samples.push(t1.elapsed().as_nanos());
            let t0 = Instant::now();
            target();
            t_samples.push(t0.elapsed().as_nanos());
        }
    }
    (summarize(t_samples), summarize(b_samples))
}

// ---------------------------------------------------------------------------
// CI regression-gate tests
// ---------------------------------------------------------------------------
//
// Each test exercises one verdict-path entry point at a representative
// worst-case input + asserts the per-call **p99.9** latency stays under
// `GOVERNOR_VERDICT_WCET_CI_THRESHOLD_MICROS` (F7: the gate is p99.9, not max;
// max is printed for diagnostic / trend-tracking only). A failure here means
// either the verdict path's steady-state latency regressed past 1 ms (e.g. an
// accidental heap alloc / lock / I/O slipped onto the hot path) or CI hardware
// is severely degraded — both warrant investigation.
//
// HONEST FRAMING (F7): this is a HOST-SIDE, INDICATIVE regression-smoke gate —
// NOT certified WCET evidence, and NOT a max bound. It also benches the KERNEL
// verdict functions directly; the additional cost of the deployed HTTP path
// (serde deserialize + re-serialize on a clamp) is characterized separately by
// `regression_deployed_shape_serde_plus_verdict` below. The certified max-WCET
// number is the QNX-target-under-FIFO measurement
// (`docs/safety/WCET_MEASUREMENT_METHODOLOGY.md` / S8 #120), which sets the real
// SG9 fail-closed timeout for deployment.
#[cfg(test)]
mod ci_gate_tests {
    use super::*;
    use crate::gateway::policy::OperationalCommand;
    use crate::posture_cache::{should_route_command, CachedFleetPosture};
    use crate::verifier::FleetPosture;
    use kirra_core::kinematics_contract::{
        enforce_degraded_decel_to_stop, validate_vehicle_command, ProposedVehicleCommand,
        VehicleKinematicsContract,
    };

    const ITERS: u32 = 100_000;

    /// Max target/baseline MEDIAN ratio (thousandths) at which
    /// `assert_deployed_shape_under_budget_vs_baseline` excuses an over-threshold
    /// p99.9 as runner noise. Measured quiet-host ratio is ≈ 0.8–1.0 in both debug
    /// and release, and stays there with the host 3× oversubscribed; 3.0 leaves
    /// margin for that while still failing any change that triples the steady-state
    /// cost of the typed path relative to the untyped baseline.
    const DEPLOYED_SHAPE_MAX_BASELINE_RATIO_MILLI: u128 = 3_000;

    /// Hard ceiling (µs) on the deployed-shape p99.9 that NO baseline can excuse:
    /// 20× the verdict CI threshold (a 3× oversubscribed 4-core host measured
    /// ≈ 8 ms; the flakes on shared runners were ≈ 3 ms). Past this the gate fails even if the baseline
    /// was equally slow.
    const DEPLOYED_SHAPE_NOISE_CEILING_MICROS: u128 =
        20 * GOVERNOR_VERDICT_WCET_CI_THRESHOLD_MICROS as u128;

    fn assert_under_budget(name: &str, max_ns: u128, p999_ns: u128) {
        let max_us = max_ns / 1000;
        let p999_us = p999_ns / 1000;
        println!(
            "GOVERNOR REGRESSION-GATE (host-indicative p99.9, NOT certified WCET) {name}: \
             max={max_ns}ns ({max_us}us)  p99.9={p999_ns}ns ({p999_us}us) \
             over {ITERS} iterations  vs CI-threshold {}us  (target {}us)",
            GOVERNOR_VERDICT_WCET_CI_THRESHOLD_MICROS, GOVERNOR_VERDICT_WCET_TARGET_MICROS,
        );
        // Gate on p99.9, not max: max in `Instant`-based microbenchmarks is
        // dominated by OS scheduler / VM-hypervisor jitter (cgroup preemption,
        // hypervisor steal time, IPI, page-fault servicing) — not code-path
        // work. p99.9 cleanly tracks the steady-state verdict-path latency,
        // so any real regression (heap alloc / Mutex / I/O slipping back
        // onto the hot path) shifts p99.9 by orders of magnitude. Max
        // is reported for diagnostic / trend-tracking and to make rare
        // outliers visible.
        assert!(
            p999_us < GOVERNOR_VERDICT_WCET_CI_THRESHOLD_MICROS as u128,
            "GOVERNOR LATENCY REGRESSION on {name}: p99.9 {p999_us}us exceeds CI threshold {}us \
             — a verdict-path p99.9 this large indicates an accidental heap alloc, \
             Mutex acquisition, or I/O on the hot path. Investigate before merging. \
             (This is a host-indicative regression gate, NOT certified WCET; max={max_us}us is \
             reported for diagnostic but NOT gated, since single-sample max in `Instant`-based \
             microbenchmarks reflects OS scheduler / VM jitter, not code-path work.)",
            GOVERNOR_VERDICT_WCET_CI_THRESHOLD_MICROS,
        );
    }

    /// Same-run relative-baseline gate for `regression_deployed_shape_serde_plus_verdict`
    /// (#1514 / #1522 flake: p99.9 3032us on a contended shared runner, verdict path
    /// untouched).
    ///
    /// The baseline is a `serde_json::Value` round-trip of the SAME wire bytes,
    /// measured interleaved with the target (`measure_paired_stats`). It does the
    /// same kind of work (parse + allocate + re-serialize) at a similar cost in both
    /// debug and release (quiet-host target/baseline median ratio ≈ 0.8–1.0), but it
    /// never touches `ProposedVehicleCommand`'s deserializer or
    /// `validate_vehicle_command`.
    ///
    /// Why the MEDIAN ratio decides: runner noise (steal, throttling, a busy
    /// neighbour) either slows both closures proportionally or lands as sporadic
    /// tail spikes, and neither moves the median ratio. A real regression in the
    /// typed deserializer or the verdict path adds cost to EVERY target call, so the
    /// median ratio moves with it even when the tail is buried in noise. (A p99.9
    /// ratio does not have this property: under heavy contention both tails sit at
    /// the scheduler's stall length and hide a regression smaller than it.)
    ///
    /// Decision (fail-closed for a regression, tolerant of noise):
    ///  1. target p99.9 under `GOVERNOR_VERDICT_WCET_CI_THRESHOLD_MICROS` → pass
    ///     (unchanged from the old absolute gate; a quiet runner never needs the
    ///     baseline);
    ///  2. over it, the run is excused as noise ONLY if ALL of:
    ///     * the target/baseline MEDIAN ratio is within
    ///       `DEPLOYED_SHAPE_MAX_BASELINE_RATIO_MILLI` (steady-state cost unchanged);
    ///     * the target/baseline p99.9 ratio is within the same limit — the
    ///       baseline's tail must CORROBORATE the noise. Without this, a
    ///       target-only tail regression (e.g. 0.2% of calls hitting a 5 ms lock
    ///       wait) leaves the median untouched and would be excused;
    ///     * the target p99.9 is under `DEPLOYED_SHAPE_NOISE_CEILING_MICROS`, which
    ///       bounds what the baseline can excuse, so a regression that slows the
    ///       baseline too (a serde_json-wide blowup) cannot hide behind it;
    ///  3. anything else fails.
    ///
    /// The decision itself is the pure `deployed_shape_gate_decision`, pinned by
    /// deterministic synthetic-distribution tests below.
    fn assert_deployed_shape_under_budget_vs_baseline(
        name: &str,
        target: SampleStats,
        baseline: SampleStats,
    ) {
        let threshold_us = GOVERNOR_VERDICT_WCET_CI_THRESHOLD_MICROS as u128;
        let (max_us, p999_us) = (target.max_ns / 1000, target.p999_ns / 1000);
        // Median ratio in thousandths, integer-only. A zero-ns baseline median
        // cannot happen for a real parse, but guard the division anyway.
        let ratio_milli = target.p50_ns.saturating_mul(1000) / baseline.p50_ns.max(1);
        println!(
            "GOVERNOR REGRESSION-GATE (host-indicative p99.9, NOT certified WCET) {name}: \
             max={}ns ({max_us}us)  p99.9={}ns ({p999_us}us)  p50={}ns  |  same-run \
             baseline p50={}ns p99.9={}ns max={}ns  |  median ratio={}.{:03}  over {ITERS} \
             iterations  vs CI-threshold {threshold_us}us  (target {}us)",
            target.max_ns,
            target.p999_ns,
            target.p50_ns,
            baseline.p50_ns,
            baseline.p999_ns,
            baseline.max_ns,
            ratio_milli / 1000,
            ratio_milli % 1000,
            GOVERNOR_VERDICT_WCET_TARGET_MICROS,
        );
        let tail_ratio_milli = target.p999_ns.saturating_mul(1000) / baseline.p999_ns.max(1);
        match deployed_shape_gate_decision(target, baseline) {
            DeployedShapeGate::UnderThreshold => {}
            DeployedShapeGate::ExcusedAsNoise => println!(
                "NOTE {name}: p99.9 {p999_us}us is over the {threshold_us}us threshold, but \
                 the same-run baseline's tail inflated with it (p99.9 ratio {}.{:03}), the \
                 median cost relative to it is unchanged, and the tail is under the {}us \
                 ceiling: runner noise, not a regression.",
                tail_ratio_milli / 1000,
                tail_ratio_milli % 1000,
                DEPLOYED_SHAPE_NOISE_CEILING_MICROS,
            ),
            DeployedShapeGate::Regression => panic!(
                "GOVERNOR LATENCY REGRESSION on {name}: p99.9 {p999_us}us exceeds CI \
                 threshold {threshold_us}us and is NOT explained by runner noise \
                 (target/baseline median ratio {}.{:03}, p99.9 ratio {}.{:03}, limit {}.{:03} \
                 for both; p99.9 noise ceiling {}us). The typed deserializer or the verdict \
                 path got slower relative to an identical-bytes serde_json::Value round-trip \
                 measured in the same window. Investigate before merging. (Host-indicative \
                 regression gate, NOT certified WCET.)",
                ratio_milli / 1000,
                ratio_milli % 1000,
                tail_ratio_milli / 1000,
                tail_ratio_milli % 1000,
                DEPLOYED_SHAPE_MAX_BASELINE_RATIO_MILLI / 1000,
                DEPLOYED_SHAPE_MAX_BASELINE_RATIO_MILLI % 1000,
                DEPLOYED_SHAPE_NOISE_CEILING_MICROS,
            ),
        }
    }

    /// Outcome of the deployed-shape gate (see
    /// `assert_deployed_shape_under_budget_vs_baseline` for the rules).
    #[derive(Debug, PartialEq, Eq)]
    enum DeployedShapeGate {
        UnderThreshold,
        ExcusedAsNoise,
        Regression,
    }

    /// Pure decision for the deployed-shape gate. Integer-only; fails closed (any
    /// condition not proven → `Regression`).
    fn deployed_shape_gate_decision(
        target: SampleStats,
        baseline: SampleStats,
    ) -> DeployedShapeGate {
        let threshold_us = GOVERNOR_VERDICT_WCET_CI_THRESHOLD_MICROS as u128;
        let p999_us = target.p999_ns / 1000;
        if p999_us < threshold_us {
            return DeployedShapeGate::UnderThreshold;
        }
        let median_ratio_milli = target.p50_ns.saturating_mul(1000) / baseline.p50_ns.max(1);
        let tail_ratio_milli = target.p999_ns.saturating_mul(1000) / baseline.p999_ns.max(1);
        let median_ok = median_ratio_milli <= DEPLOYED_SHAPE_MAX_BASELINE_RATIO_MILLI;
        let tail_corroborated = tail_ratio_milli <= DEPLOYED_SHAPE_MAX_BASELINE_RATIO_MILLI;
        let under_ceiling = p999_us < DEPLOYED_SHAPE_NOISE_CEILING_MICROS;
        if median_ok && tail_corroborated && under_ceiling {
            DeployedShapeGate::ExcusedAsNoise
        } else {
            DeployedShapeGate::Regression
        }
    }

    /// Build a synthetic sample set and summarize it exactly as a measurement would.
    fn synthetic(runs: &[(usize, u128)]) -> SampleStats {
        let mut v = Vec::new();
        for &(count, ns) in runs {
            v.extend(std::iter::repeat_n(ns, count));
        }
        summarize(v)
    }

    #[test]
    fn deployed_shape_gate_quiet_runner_passes_without_baseline() {
        let t = synthetic(&[(100_000, 20_000)]);
        let b = synthetic(&[(100_000, 25_000)]);
        assert_eq!(
            deployed_shape_gate_decision(t, b),
            DeployedShapeGate::UnderThreshold
        );
    }

    #[test]
    fn deployed_shape_gate_excuses_noise_that_hits_both_tails() {
        // The #1514/#1522 shape: a runner stall lands on ~0.2% of BOTH sample sets.
        let t = synthetic(&[(99_800, 20_000), (200, 3_000_000)]);
        let b = synthetic(&[(99_800, 25_000), (200, 3_000_000)]);
        assert_eq!(
            deployed_shape_gate_decision(t, b),
            DeployedShapeGate::ExcusedAsNoise
        );
    }

    #[test]
    fn deployed_shape_gate_rejects_target_only_tail_regression() {
        // Review finding on #1542: 0.2% of target calls at 5 ms against a FLAT
        // baseline. Median ratio 0.8 — only the tail-corroboration rule catches it.
        let t = synthetic(&[(99_800, 20_000), (200, 5_000_000)]);
        let b = synthetic(&[(100_000, 25_000)]);
        assert_eq!(
            deployed_shape_gate_decision(t, b),
            DeployedShapeGate::Regression
        );
    }

    #[test]
    fn deployed_shape_gate_rejects_steady_state_regression_under_noise() {
        // Every target call got 13× slower AND the runner was noisy: median ratio fails.
        let t = synthetic(&[(99_800, 160_000), (200, 8_000_000)]);
        let b = synthetic(&[(99_800, 12_000), (200, 8_000_000)]);
        assert_eq!(
            deployed_shape_gate_decision(t, b),
            DeployedShapeGate::Regression
        );
    }

    #[test]
    fn deployed_shape_gate_rejects_tail_past_ceiling_even_if_baseline_matches() {
        let t = synthetic(&[(99_800, 20_000), (200, 25_000_000)]);
        let b = synthetic(&[(99_800, 25_000), (200, 25_000_000)]);
        assert_eq!(
            deployed_shape_gate_decision(t, b),
            DeployedShapeGate::Regression
        );
    }

    /// W3 (#1032): the assembled release-token loop is gated against its OWN,
    /// larger budget — the crypto term the crypto-free verdict budget excludes —
    /// NOT the verdict threshold. Same p99.9 / host-indicative framing.
    fn assert_under_release_token_budget(name: &str, max_ns: u128, p999_ns: u128) {
        let (max_us, p999_us) = (max_ns / 1000, p999_ns / 1000);
        println!(
            "GOVERNOR RELEASE-TOKEN REGRESSION-GATE (host-indicative p99.9, NOT certified WCET) \
             {name}: max={max_ns}ns ({max_us}us)  p99.9={p999_ns}ns ({p999_us}us)  vs \
             release-token CI-threshold {}us  (release-token target {}us; the crypto-free verdict \
             budget is a SEPARATE {}us)",
            GOVERNOR_RELEASE_TOKEN_WCET_CI_THRESHOLD_MICROS,
            GOVERNOR_RELEASE_TOKEN_WCET_TARGET_MICROS,
            GOVERNOR_VERDICT_WCET_TARGET_MICROS,
        );
        assert!(
            p999_us < GOVERNOR_RELEASE_TOKEN_WCET_CI_THRESHOLD_MICROS as u128,
            "RELEASE-TOKEN LATENCY REGRESSION on {name}: p99.9 {p999_us}us exceeds the \
             release-token CI threshold {}us — the assembled sign→verify loop regressed \
             (an extra crypto op, or an alloc on the release path). (Host-indicative, NOT \
             certified WCET; max={max_us}us reported but not gated.)",
            GOVERNOR_RELEASE_TOKEN_WCET_CI_THRESHOLD_MICROS,
        );
    }

    fn nominal_cmd() -> ProposedVehicleCommand {
        // Worst-case Allow path: all P0..P6 guards run to completion
        // without returning early. This is the full pipeline depth.
        ProposedVehicleCommand {
            linear_velocity_mps: 10.0,
            current_velocity_mps: 9.0,
            delta_time_s: 0.05,
            steering_angle_deg: 5.0,
            current_steering_angle_deg: 0.0,
        }
    }

    #[test]
    fn wcet_validate_vehicle_command_allow_path() {
        let contract = VehicleKinematicsContract::nominal_reference_profile();
        let cmd = nominal_cmd();
        let (max_ns, p999_ns) = measure_stats(ITERS, || {
            let _ = std::hint::black_box(validate_vehicle_command(
                std::hint::black_box(&cmd),
                std::hint::black_box(&contract),
            ));
        });
        assert_under_budget("validate_vehicle_command::Allow", max_ns, p999_ns);
    }

    /// EP-01 — the WCET gate extended to the IN-LINE enforcement loop: one
    /// full `govern_and_release` step (coherent seqlock read → transport
    /// validate → decode → kinematic bound → Ed25519 sign → actuator verify →
    /// release decision) over the in-process reference carrier, through the
    /// assembled `kirra-inline-governor` API — the exact composition the SHM
    /// path runs. The Ed25519 sign+verify dominates (~50-100 µs release-build).
    /// The in-loop republish (sub-µs CRC + stores) is included and negligible at
    /// this scale. W3 (#1032): gated against the SEPARATE release-token budget (the
    /// crypto term the crypto-free verdict budget excludes), NOT the verdict
    /// threshold. HOST-INDICATIVE p99.9, NOT certified WCET — the QNX-target
    /// measurement remains the certified path (and the on-target proxy judge does
    /// NOT yet measure THIS crypto term — W1 #1027 remainder).
    #[test]
    fn regression_inline_loop_full_step() {
        use kirra_contract_channel::reference::InProcessRegion;
        use kirra_contract_channel::{publish, ContractReader, VehicleCommandPayload};
        use kirra_inline_governor::{govern_and_release, ActuatorStation, GovernorStation};

        let region = InProcessRegion::new();
        let mut governor = GovernorStation::new(
            kirra_core::kinematics_contract::VehicleKinematicsContract::nominal_reference_profile(),
            ed25519_dalek::SigningKey::from_bytes(&[42u8; 32]),
        );
        let mut actuator = ActuatorStation::new(governor.verifying_key());
        let payload = VehicleCommandPayload {
            linear_velocity_mps: 10.0,
            current_velocity_mps: 9.0,
            delta_time_s: 0.05,
            steering_angle_deg: 5.0,
            current_steering_angle_deg: 0.0,
        };

        // Crypto-scale step → fewer iterations than the ns-scale kernel gates
        // (the same reduction the l3-e2e harness applies to its crypto rows).
        // Debug builds run a SMALL structural pass only: unoptimized Ed25519 is
        // ~10 ms/cycle, so the wall-clock budget is asserted ONLY when optimized
        // (the containment-guard precedent below; the dedicated `wcet-gate` CI
        // lane runs --release and is the authoritative measurement).
        let iters: u32 = if cfg!(debug_assertions) {
            200
        } else {
            ITERS / 10
        };
        let mut seq: u64 = 0;
        let (max_ns, p999_ns) = measure_stats(iters, || {
            seq += 1;
            let generation = region.load_generation();
            publish(
                &region,
                generation,
                &payload.to_view(generation, seq, 0, u64::MAX / 2),
            );
            let released = govern_and_release(&mut governor, &mut actuator, &region, 0);
            assert!(
                released.is_ok(),
                "gate loop cycle must release: {released:?}"
            );
            let _ = std::hint::black_box(released);
        });
        if cfg!(not(debug_assertions)) {
            assert_under_release_token_budget("inline_loop::govern_and_release", max_ns, p999_ns);
        } else {
            println!(
                "inline_loop::govern_and_release (DEBUG structural pass, not gated): \
                 max={max_ns}ns p99.9={p999_ns}ns over {iters} iters"
            );
        }
    }

    #[test]
    fn regression_deployed_shape_serde_plus_verdict() {
        // F7: the kernel benches measure `validate_vehicle_command` ALONE. The
        // DEPLOYED actuator path (`enforce_actuator_safety_envelope`) additionally
        // DESERIALIZES the JSON command and, on a clamp, RE-SERIALIZES it — serde
        // work the kernel-only gate never sees, and the exact "measured thing is not
        // the deployed thing" gap the review flags. Characterize that deployed shape:
        // deserialize a representative wire payload, run the verdict, and re-serialize
        // (the clamp worst case).
        //
        // Unlike the kernel gate, serde allocation here is EXPECTED — this gate
        // catches a GROSS regression (a serde blowup, or the verdict path slipping),
        // not "any heap alloc". It is still HOST-INDICATIVE p99.9, NOT certified WCET,
        // and it does NOT capture the async Tower/axum layer cost (a sync microbench
        // cannot); the certified end-to-end number remains the QNX-target measurement.
        let contract = VehicleKinematicsContract::nominal_reference_profile();
        let wire = serde_json::to_vec(&nominal_cmd()).expect("serialize representative command");
        let (target, baseline) = measure_paired_stats(
            ITERS,
            || {
                let cmd: ProposedVehicleCommand =
                    serde_json::from_slice(std::hint::black_box(&wire)).expect("deserialize");
                let _ = std::hint::black_box(validate_vehicle_command(
                    std::hint::black_box(&cmd),
                    std::hint::black_box(&contract),
                ));
                // The deployed path re-serializes only on a clamp — measure that worst case.
                let _ = std::hint::black_box(
                    serde_json::to_vec(std::hint::black_box(&cmd)).expect("re-serialize"),
                );
            },
            // Same-run baseline: identical bytes, untyped round-trip — no typed
            // deserializer, no verdict. See `assert_deployed_shape_under_budget_vs_baseline`.
            || {
                let v: serde_json::Value =
                    serde_json::from_slice(std::hint::black_box(&wire)).expect("baseline parse");
                let _ = std::hint::black_box(
                    serde_json::to_vec(std::hint::black_box(&v)).expect("baseline reserialize"),
                );
            },
        );
        assert_deployed_shape_under_budget_vs_baseline(
            "deployed_shape::serde_deser+verdict+reserialize",
            target,
            baseline,
        );
    }

    #[test]
    fn wcet_validate_vehicle_command_p0_nan_deny() {
        // P0 NaN/Inf guard — first check, returns DenyBreach early.
        let contract = VehicleKinematicsContract::nominal_reference_profile();
        let cmd = ProposedVehicleCommand {
            linear_velocity_mps: f64::NAN,
            current_velocity_mps: 0.0,
            delta_time_s: 0.05,
            steering_angle_deg: 0.0,
            current_steering_angle_deg: 0.0,
        };
        let (max_ns, p999_ns) = measure_stats(ITERS, || {
            let _ = std::hint::black_box(validate_vehicle_command(
                std::hint::black_box(&cmd),
                std::hint::black_box(&contract),
            ));
        });
        assert_under_budget("validate_vehicle_command::P0_NaN_Deny", max_ns, p999_ns);
    }

    #[test]
    fn wcet_validate_vehicle_command_p2_velocity_clamp() {
        // P2 velocity hard ceiling — returns ClampLinear early.
        let contract = VehicleKinematicsContract::nominal_reference_profile();
        let cmd = ProposedVehicleCommand {
            linear_velocity_mps: 100.0, // > 35.0 nominal max
            current_velocity_mps: 10.0,
            delta_time_s: 0.05,
            steering_angle_deg: 0.0,
            current_steering_angle_deg: 0.0,
        };
        let (max_ns, p999_ns) = measure_stats(ITERS, || {
            let _ = std::hint::black_box(validate_vehicle_command(
                std::hint::black_box(&cmd),
                std::hint::black_box(&contract),
            ));
        });
        assert_under_budget("validate_vehicle_command::P2_ClampLinear", max_ns, p999_ns);
    }

    #[test]
    fn wcet_validate_vehicle_command_p6_lateral_clamp() {
        // P6 lateral-accel envelope — runs the full pipeline including
        // the bicycle-model calculation, then returns ClampSteering.
        let contract = VehicleKinematicsContract::nominal_reference_profile();
        let cmd = ProposedVehicleCommand {
            linear_velocity_mps: 30.0,
            current_velocity_mps: 30.0,
            delta_time_s: 1.0,
            steering_angle_deg: 20.0,
            current_steering_angle_deg: 0.0,
        };
        let (max_ns, p999_ns) = measure_stats(ITERS, || {
            let _ = std::hint::black_box(validate_vehicle_command(
                std::hint::black_box(&cmd),
                std::hint::black_box(&contract),
            ));
        });
        assert_under_budget(
            "validate_vehicle_command::P6_ClampSteering",
            max_ns,
            p999_ns,
        );
    }

    #[test]
    fn wcet_validate_vehicle_command_clamp_both() {
        // review H1: the ClampBoth path (P3 longitudinal ceiling AND P6 lateral
        // envelope both breached). It runs the SAME full P0..P6 pipeline as the
        // P6 case — no early return — plus the O(1) two-field enum construction,
        // so its verdict cost must stay under the same budget. Confirms the new
        // arm added no unbounded work to the hot path.
        let contract = VehicleKinematicsContract::nominal_reference_profile();
        let cmd = ProposedVehicleCommand {
            linear_velocity_mps: 20.0, // 30 m/s² implied accel from 5 → P3
            current_velocity_mps: 5.0,
            delta_time_s: 0.5,
            steering_angle_deg: 20.0, // lateral envelope breach at 20 m/s → P6
            current_steering_angle_deg: 0.0,
        };
        let (max_ns, p999_ns) = measure_stats(ITERS, || {
            let _ = std::hint::black_box(validate_vehicle_command(
                std::hint::black_box(&cmd),
                std::hint::black_box(&contract),
            ));
        });
        assert_under_budget("validate_vehicle_command::ClampBoth", max_ns, p999_ns);
    }

    #[test]
    fn wcet_enforce_degraded_decel_to_stop_worst_case() {
        // Issue #70 (STEP 5): the Degraded gate adds only a fixed set of
        // finite-checks + magnitude/sign comparisons before delegating to the
        // already-budgeted validate_vehicle_command. Worst case is the
        // PASS-the-gate path (a decelerating command), which runs the gate's
        // O(1) checks AND the full P0..P6 envelope pipeline — strictly more
        // work than a denied command (which returns at the gate). The Nominal
        // path is unchanged and benched separately above; this confirms the
        // Degraded path stays under the same per-verdict budget.
        let mrc = VehicleKinematicsContract::mrc_fallback_profile();
        let cmd = ProposedVehicleCommand {
            linear_velocity_mps: 4.0, // decelerating from 4.5 → passes gate
            current_velocity_mps: 4.5,
            delta_time_s: 0.05,
            steering_angle_deg: 5.0,
            current_steering_angle_deg: 0.0,
        };
        let (max_ns, p999_ns) = measure_stats(ITERS, || {
            let _ = std::hint::black_box(enforce_degraded_decel_to_stop(
                std::hint::black_box(&cmd),
                std::hint::black_box(&mrc),
            ));
        });
        assert_under_budget(
            "enforce_degraded_decel_to_stop::pass_then_envelope",
            max_ns,
            p999_ns,
        );
    }

    #[test]
    fn wcet_should_route_command_nominal() {
        // Posture gate hot path: cache fresh + Nominal -> route true.
        let cache = Some(CachedFleetPosture::new(FleetPosture::Nominal));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let (max_ns, p999_ns) = measure_stats(ITERS, || {
            let _ = std::hint::black_box(should_route_command(
                std::hint::black_box(&cache),
                std::hint::black_box(now),
                std::hint::black_box(OperationalCommand::WriteState),
            ));
        });
        assert_under_budget("should_route_command::Nominal", max_ns, p999_ns);
    }

    #[test]
    fn wcet_validate_trajectory_containment_worst_case() {
        // SAFETY: SG2 SG9 | REQ: drivable-space-containment-wcet | TEST: wcet_validate_trajectory_containment_worst_case
        // Worst-case input: MAX_TRAJECTORY_HORIZON poses × MAX_CORRIDOR_VERTICES
        // per side, all-Allow path (forces the inner loop to walk every polygon
        // edge against every footprint corner of every pose, max work). A
        // regression that introduces an alloc, Mutex, or unbounded loop on the
        // SG2 check would surface here.
        use kirra_core::containment::{
            validate_trajectory_containment, Corridor, Point, Pose, VehicleFootprint,
            MAX_CORRIDOR_VERTICES, MAX_TRAJECTORY_HORIZON,
        };
        use kirra_core::frame_integrity::FrameTrust;
        use kirra_core::kinematics_contract::VehicleKinematicsContract;

        let n = MAX_CORRIDOR_VERTICES;
        let half_w = 6.0;
        let x_max = 200.0;
        let dx = x_max / (n as f64 - 1.0);
        let left: Vec<Point> = (0..n)
            .map(|i| Point {
                x_m: i as f64 * dx,
                y_m: half_w,
            })
            .collect();
        let right: Vec<Point> = (0..n)
            .map(|i| Point {
                x_m: i as f64 * dx,
                y_m: -half_w,
            })
            .collect();
        let corridor = Corridor {
            left: &left,
            right: &right,
            confidence: 0.95,
            age_ms: 0,
            min_confidence: 0.5,
            max_age_ms: 500,
        };
        let traj: Vec<Pose> = (0..MAX_TRAJECTORY_HORIZON)
            .map(|i| Pose {
                x_m: 10.0 + (i as f64) * 2.0,
                y_m: 0.0,
                heading_rad: 0.0,
            })
            .collect();
        let footprint =
            VehicleFootprint::from(&VehicleKinematicsContract::nominal_reference_profile());

        // Slightly fewer iterations than the per-command checks because the
        // per-call work is O(poses × vertices × 4) — still plenty of samples
        // for p99.9.
        const CONTAINMENT_ITERS: u32 = 1_000;
        let (max_ns, p999_ns) = measure_stats(CONTAINMENT_ITERS, || {
            let _ = std::hint::black_box(validate_trajectory_containment(
                std::hint::black_box(&traj),
                std::hint::black_box(&corridor),
                std::hint::black_box(&footprint),
                // WCET measures the Nominal hot path: Trusted → primary 0.40 m margin.
                std::hint::black_box(FrameTrust::Trusted),
            ));
        });
        let max_us = max_ns / 1000;
        let p999_us = p999_ns / 1000;
        println!(
            "WCET-GATE validate_trajectory_containment::worst_case ({}poses × {}verts/side): \
             max={max_ns}ns ({max_us}us)  p99.9={p999_ns}ns ({p999_us}us)  \
             vs SG2-CI-threshold {}us (per-cmd target {}us; containment is structurally heavier — see GOVERNOR_CONTAINMENT_WCET_CI_THRESHOLD_MICROS)",
            MAX_TRAJECTORY_HORIZON, MAX_CORRIDOR_VERTICES,
            GOVERNOR_CONTAINMENT_WCET_CI_THRESHOLD_MICROS,
            GOVERNOR_VERDICT_WCET_TARGET_MICROS,
        );
        // WCET timing is only meaningful on an OPTIMIZED build. On an unoptimized
        // DEBUG build this heavy O(poses × vertices × 4) path runs ~3–4× slower and,
        // because p99.9 collapses to the single worst SAMPLE at this iteration count
        // (1000 iters → the 99.9th percentile IS the max), one lone VM
        // scheduler/steal spike blows the budget — a flake, not a regression (unlike
        // the ~microsecond per-command guards, whose debug timing stays far under
        // budget). So assert the budget only when optimized; the dedicated `wcet-gate`
        // CI lane runs this release (the authoritative measurement). In debug we still
        // run the path — structural coverage for an alloc/Mutex/unbounded-loop
        // regression, which blows the budget by ORDERS of magnitude in either mode —
        // and print the numbers, but do not gate on the jitter-dominated wall clock.
        if cfg!(not(debug_assertions)) {
            assert!(
                p999_us < GOVERNOR_CONTAINMENT_WCET_CI_THRESHOLD_MICROS as u128,
                "WCET REGRESSION on validate_trajectory_containment::worst_case: \
                 p99.9 {p999_us}us exceeds SG2-specific CI threshold {}us — the \
                 SG2 containment path has acquired a heap alloc, Mutex, or I/O \
                 on top of its expected O(poses × vertices × 4) edge work.",
                GOVERNOR_CONTAINMENT_WCET_CI_THRESHOLD_MICROS,
            );
        }
    }

    // -----------------------------------------------------------------------
    // KIRRA-OCCY-PMON-002 — perception-derate composition WCET coverage.
    //
    // Two separate budgets, mirroring the containment precedent:
    //   (1) the tick-rate kinematic guard (O(MAX_TRACKED_OBJECTS)) — its OWN
    //       budget, NOT the per-command one;
    //   (2) the per-command cap read+compose (resolve_perception_cap +
    //       apply_perception_cap) — must stay O(1), under the per-command budget
    //       (no per-command budget revision).
    // -----------------------------------------------------------------------

    #[test]
    fn wcet_perception_kinematic_guard_worst_case() {
        use kirra_core::perception_monitor::{
            kinematic_plausibility_derate, KinematicPlausibilityContract, PerceptionOutput,
            TrackedObject, Vec2, MAX_TRACKED_OBJECTS,
        };
        // Worst case: a full MAX_TRACKED_OBJECTS slice of valid, plausible
        // objects (every object runs the finite + velocity + teleport checks to
        // completion — no early structural-failure return).
        let objs: Vec<TrackedObject> = (0..MAX_TRACKED_OBJECTS as u64)
            .map(|id| TrackedObject {
                id,
                pos_m: Vec2 { x: 10.0, y: 0.0 },
                vel_mps: Vec2 { x: 5.0, y: 0.0 },
                prev_pos_m: Vec2 { x: 9.5, y: 0.0 },
                dt_s: 0.1,
            })
            .collect();
        let perception = PerceptionOutput {
            objects: &objs,
            confidence: 0.95,
            age_ms: 10,
            min_confidence: 0.5,
            max_age_ms: 500,
        };
        let contract = KinematicPlausibilityContract::urban_reference();

        const GUARD_ITERS: u32 = 2_000;
        let (max_ns, p999_ns) = measure_stats(GUARD_ITERS, || {
            let _ = std::hint::black_box(kinematic_plausibility_derate(
                std::hint::black_box(&perception),
                std::hint::black_box(&contract),
            ));
        });
        let (max_us, p999_us) = (max_ns / 1000, p999_ns / 1000);
        println!(
            "WCET-GATE perception_kinematic_guard::worst_case ({MAX_TRACKED_OBJECTS} objects): \
             max={max_ns}ns ({max_us}us)  p99.9={p999_ns}ns ({p999_us}us)  \
             vs PMON-guard CI-threshold {}us (TICK-rate, not per-command — see \
             GOVERNOR_PERCEPTION_GUARD_WCET_CI_THRESHOLD_MICROS)",
            GOVERNOR_PERCEPTION_GUARD_WCET_CI_THRESHOLD_MICROS,
        );
        assert!(
            p999_us < GOVERNOR_PERCEPTION_GUARD_WCET_CI_THRESHOLD_MICROS as u128,
            "WCET REGRESSION on perception_kinematic_guard::worst_case: p99.9 {p999_us}us \
             exceeds the PMON-guard CI threshold {}us — the O(MAX_TRACKED_OBJECTS) guard \
             has acquired a heap alloc / lock / I/O on top of its per-object scalar work.",
            GOVERNOR_PERCEPTION_GUARD_WCET_CI_THRESHOLD_MICROS,
        );
    }

    #[test]
    fn wcet_perception_cap_read_is_o1() {
        use kirra_core::kinematics_contract::VehicleKinematicsContract;
        use kirra_core::perception_monitor::{
            apply_perception_cap, empty_perception_cap, resolve_perception_cap,
            CachedPerceptionCap, DerateCode,
        };
        // The per-command hot-path addition: resolve (one RwLock read + staleness
        // compare) + apply (clone + one min). Must stay under the PER-COMMAND
        // budget — this is the cost the verdict path actually pays per command.
        let cache = empty_perception_cap();
        let now = crate::posture_cache::now_ms();
        *cache.write().unwrap() = Some(CachedPerceptionCap {
            cap_mps: 12.0,
            generated_at_ms: now,
            ttl_ms: 5_000,
            reason: DerateCode::ObjectVelocityImplausible,
        });
        let base = VehicleKinematicsContract::nominal_reference_profile();

        let (max_ns, p999_ns) = measure_stats(ITERS, || {
            let eff = std::hint::black_box(resolve_perception_cap(
                std::hint::black_box(true),
                std::hint::black_box(&cache),
                std::hint::black_box(now),
            ));
            let _ = std::hint::black_box(apply_perception_cap(std::hint::black_box(&base), eff));
        });
        assert_under_budget("perception_cap_read+compose::per_command", max_ns, p999_ns);
    }

    #[test]
    fn wcet_should_route_command_stale_fail_closed() {
        // Stale cache -> SG9 fail-closed Deny. This is the path SG9 most
        // directly governs; verifies it stays under the budget.
        let cache = Some(CachedFleetPosture::new(FleetPosture::Nominal));
        let stale_now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 10_000_000_000; // ~115 days in ms; orders of magnitude past any TTL
        let (max_ns, p999_ns) = measure_stats(ITERS, || {
            let _ = std::hint::black_box(should_route_command(
                std::hint::black_box(&cache),
                std::hint::black_box(stale_now),
                std::hint::black_box(OperationalCommand::WriteState),
            ));
        });
        assert_under_budget("should_route_command::Stale_FailClosed", max_ns, p999_ns);
    }
}
