# FTTI fault campaign (host, no robot)

Status: host evidence, INDICATIVE. Not a WCET claim and not target evidence.

`tests/ftti_campaign.rs` injects five fault classes into the real fail-closed
code and measures, per trial, how long the system takes to go from the fault
to a fail-closed state change ("detect") and on to the consumer's final zero
twist ("zero output"). It runs in the plain `cargo test` lane with a small
trial count and fails on any budget breach. An evidence run writes a table,
per-trial CSV and histograms that `robot/evidence_bundle.py --ftti` packages.

```bash
KIRRA_FTTI_OUT=/tmp/ftti KIRRA_FTTI_TRIALS=500 \
    cargo test --release --test ftti_campaign -- --nocapture
```

## What runs for real

| Stage | Code |
|---|---|
| Planner → governor channel | `kirra_contract_channel` seqlock region + `publish` |
| Governor and release gate | `kirra_inline_governor::govern_and_release` (`decide_cycle`, release token, verify-before-release) |
| Posture routing gate | `posture_cache::route_command_verdict` (behind `should_route_command`) |
| SG-003 dead-man's switch | the spawned `telemetry_watchdog` task feeding the spawned posture engine worker, on paused tokio time + `VirtualClock` |
| SS-002 safe state | `kirra_actuation_consumer::MotorConsumer` (release gate, liveness deadline, decel ramp, silence) |

Harness glue, not product code: the per-period loop that calls the stations
in order, the direct call that stands in for the verifier → consumer hop (HTTP
and DDS on the R2, so transport latency is zero here), and, for the
stale-cache class, a refresher that writes a fresh cache entry every
`POSTURE_REFRESH_INTERVAL_MS` until it stops.

## How time is measured

Latencies are in the control loop's virtual millisecond domain. They are the
result of the fail-closed logic and its cadences (watchdog sweep, control
period, liveness deadline, ramp), with compute time taken as zero. Each trial
randomises the fault's phase against those cadences from a fixed seed, so the
histograms show the real spread and a rerun reproduces them. The host step
column is the wall-clock cost of the detecting step, for scale only.

Deployment numbers are the R2 consumer defaults (`robot/run_consumer_r2.sh`):
100 ms control period, 3-period liveness deadline, 0.5 m/s² stop decel, and a
0.5 m/s cruise speed.

## Result (500 trials per class, 100 for the stale sensor; seed `0xf7710020261218`)

| Fault class | Fault → detect ms (min / p50 / max) | Detect budget | Fault → zero ms (min / p50 / max) | Zero bound | Result |
|---|---|---|---|---|---|
| Stale sensor | 2001 / 2048 / 2098 | 2100 (SG-003) | 3317 / 3399 / 3493 | 3500 | PASS |
| Torn shared-memory frame | 1 / 53 / 99 | 100 (one cycle) | 1301 / 1353 / 1399 | 1500 | PASS |
| Stalled planner | 1 / 51 / 99 | 100 (one cycle) | 1301 / 1351 / 1399 | 1500 | PASS |
| Missed release | 301 / 347 / 399 | 400 (ADR-0033) | 1301 / 1347 / 1399 | 1400 | PASS |
| Stale posture cache | 5000 / 5048 / 5099 | 5100 (SG-005 + one period) | 6300 / 6348 / 6399 | 6500 | PASS |

SG-005 check: the oldest cache any admitted command saw was 4999 ms (must be
under 5000 ms).

## Findings

1. **No goal budgets fault → zero output.** SAFETY_GOALS.md gives FTTIs for
   detection only (SG-003 2100 ms, SG-005 5000 ms). The time to an actual zero
   twist is detection plus the consumer's liveness deadline (300 ms, first tick
   past it) plus the decel ramp (1000 ms at 0.5 m/s and 0.5 m/s²). A stale
   sensor therefore takes up to 3.5 s to reach zero output on the R2 numbers.
   The zero bound in the table is the consumer design's analytic bound, not an
   allocated FTTI. Allocating one per class is a safety-case decision.
2. **SG-005 is an age bound, not a time-to-deny bound.** The gate is
   evaluation-driven, so the denial lands on the first command at age ≥ TTL,
   up to one command period after the TTL. No command is ever admitted against
   a stale cache, which is what SG-005 states. A reader taking "FTTI 5000 ms"
   as time-to-deny would be off by one period.
3. **The ramp dominates for in-line channel faults.** The governor refuses
   within one cycle; the remaining ~1.3 s is the consumer starving and ramping.

## Not covered here

- Target timing (Orin, QNX). These are host numbers in virtual time.
- Saturated CPU partition, which needs a real scheduler (HV_FAULT_CAMPAIGN.md HV-S1).
- The verifier → consumer transport (HTTP + DDS) and the motor board.
