# R2 floor run: refusals, Orin timing, evidence bundle

Runbook for Priority-1 steps 3 to 5 of the R2 floor plan: show refusals, measure
the verdict path on the Orin, and package the evidence in `docs/evidence/`. The
three tools were built and host-tested before robot time, so the session at the
robot is only running them.

> These tools **do not** change drive configuration, do not set
> `KIRRA_DRIVE_MODE`, and never publish a frame the motor consumer could
> accept. Step 1 (standing drive config) is a separate, prior step.

| Step | Tool | Proves |
|---|---|---|
| 3 | `robot/refusal_drill.py` | The checker or consumer refuses unsafe proposals, with verdict ids and audit entries |
| 4 | `robot/verdict_latency.py` | Verdict-path latency on the Orin, idle and under load, to CSV |
| 5 | `robot/evidence_bundle.py` | One run, packaged: video hash, audit chain export, timing CSVs, exact commit |

## 0. Before you start

```bash
cd ~/kirra-runtime-sdk && git pull
cargo build --release -p kirra-sidecars --bin checker_probe
set -a; source /etc/kirra/kirra.env; set +a      # KIRRA_ADMIN_TOKEN (verifier env)
curl -s localhost:8090/fleet/posture             # must be Nominal; if LockedOut:
python3 robot/attest_bench_node.py               # bench-attest one node (M-9)
```

A verifier with no Trusted node is `LockedOut`: every actuator request is then
refused by the posture gate before the kinematic gate sees it, and the drill
reports `NOT_EVALUATED` rather than counting that as a refusal.

`rabbit_watch` narrates the verifier's last verdict. If it is running, the
robot will speak the drill's denials, which is fine for a demo and noisy otherwise.

## 1. Refusals (step 3)

Start the recording first, and note the start time for the audit window:

```bash
date +%s%3N    # -> AUDIT_SINCE_MS for step 3
python3 robot/refusal_drill.py --out /tmp/refusals-$(date +%Y%m%d-%H%M%S)
```

| Scenario | Who refuses | Expected result |
|---|---|---|
| `overspeed` | Verifier kinematic gate (`POST /actuator/motion/command`) | **Bounded**: 5.0 m/s requested from standstill is clamped (`ClampLinear`, e.g. 0.025 m/s at dt 0.05). The envelope clamps overspeed rather than denying it, and the drill reports that honestly. The clamp is audited as an admitted event without a verdict id. |
| `invalid_dt` | Verifier kinematic gate | **Denied** `INVALID_TIME_DELTA`, with a `verdict_id`. The drill fetches `GET /verdicts/{id}` and records the chained audit entry (sequence and record hash). |
| `out_of_corridor` | Slow-loop checker (`validate_trajectory_slow_explained`) via the offline `checker_probe` | **Refused** `TRAJECTORY_CONTAINMENT_BREACH`. The same world's in-corridor control trajectory must be admitted, or the scenario fails. |
| `unsigned_token` | Motor consumer (ADR-0033) | `REFUSED (MALFORMED_FRAME_184B)` in the consumer journal |
| `corrupt_sig` | Motor consumer, Ed25519 gate | `REFUSED (SIGNATURE_INVALID)` in the consumer journal |

The default run covers the first three. The consumer scenarios need ROS sourced
on domain 28, the consumer running as `kirra-consumer`, and `KIRRA_PROFILE_DIGEST`
exported (the publisher requires it):

```bash
python3 robot/refusal_drill.py --out /tmp/refusals-consumer \
    --scenario unsigned_token --scenario corrupt_sig
```

Why `out_of_corridor` does not go through `/plan`: the Occy doer does not author
a departure. Given a goal outside the corridor it still proposes an in-corridor
path, which the checker admits. To show the checker refusing a departure, the
departing trajectory has to be given to it directly. `checker_probe` runs the
same world construction and checker call as `/plan` (`check_injected_trajectory`
in `crates/kirra-sidecars/src/planner.rs`). It is a stdin/stdout CLI with no
listener and no actuation path. Like `/plan`, its verdict is advisory and writes
no audit row. The recorded identity is the trajectory digest plus the reason code.

Exit status 0 means every selected scenario was refused or bounded as expected.
Output: `refusals.jsonl` (full request/response per scenario) and `summary.json`.

## 2. Orin timing (step 4)

Stop the ROS stack, so the interceptor's traffic doesn't land in the server
histogram, then take an idle run and a loaded run:

```bash
sudo systemctl stop kirra-ros-stack
python3 robot/verdict_latency.py --out /tmp/timing/idle.csv --samples 5000 --mix --label idle
python3 robot/verdict_latency.py --out /tmp/timing/load.csv --samples 5000 --mix \
    --load-workers 4 --cpu-stress 4 --label "4 clients + 4 busy cores"
```

Each CSV row is one request: scenario (allow / clamp / deny), HTTP status,
verdict action, and round-trip µs over a keep-alive connection. The
`.meta.json` next to it holds the device model, nvpmodel, L4T, commit,
p50/p90/p99/p99.9/max per scenario, and the delta of the verifier's own
`kirra_actuator_envelope_duration_seconds` histogram (server-side time, which
includes load-worker traffic).

**Evidence class:** a Jetson run is labelled `TARGET-INDICATIVE` and anything
else `HOST-INDICATIVE`. Neither is WCET. Per
`docs/safety/WCET_MEASUREMENT_METHODOLOGY.md` §4, only QNX-target-under-FIFO
numbers are WCET. Publish them next to the host-indicative numbers, never in
place of a WCET.

## 3. Bundle (step 5)

```bash
python3 robot/evidence_bundle.py --out docs/evidence/r2-floor-$(date +%Y%m%d) \
    --video ~/videos/r2-floor.mp4 \
    --refusals /tmp/refusals-<stamp> \
    --timing /tmp/timing/idle.csv --timing /tmp/timing/load.csv \
    --verifier-url http://localhost:8090 --audit-since-ms <AUDIT_SINCE_MS>
```

The bundler takes one `--refusals` directory. To bundle all five scenarios,
run them in one drill invocation (`--scenario overspeed --scenario invalid_dt
--scenario out_of_corridor --scenario unsigned_token --scenario corrupt_sig`).

The bundle contains `README.md` (a filled-in summary with an Observations
section for you to complete), `MANIFEST.json`, `GIT_COMMIT`, `ENVIRONMENT.txt`,
`RUN_PARAMETERS.txt`, `audit_chain.jsonl` (oldest first), `refusals/`,
`timing/`, and `SHA256SUMS` over everything.

Videos are **hashed, not copied** by default, because they don't belong in git.
Archive the file and keep the SHA-256 that the manifest records.
`--copy-video` copies it in anyway.

The bundler checks and reports, and exits 1 on any of these:
- chain linkage inside the exported window (each `prev_hash` equals the
  previous id's `entry_hash`, ids contiguous). This is a structural check;
  the verifier's `/system/audit/verify` result is recorded beside it.
- every refusal `verdict_id` is present in the exported chain.
- the drill passed every scenario.

It never overwrites an existing non-empty directory.

## Host rehearsal (no robot)

All three tools were exercised on an x86 host against a local debug verifier
(`KIRRA_VEHICLE_CLASS=r2`, one bench-attested node) and `checker_probe`.
`overspeed` bounded, `invalid_dt` denied with its verdict found in the chain,
`out_of_corridor` refused with the control admitted, and the chain linked
end to end. The consumer scenarios need ROS and the consumer, so their
log-matching logic is unit-tested only (`robot/refusal_drill_test.py`).

## SS-002 release-loss timing (T0–T3)

This drill measures the motor consumer's response to loss of valid releases.
The detection point is the consumer's first active stop-ramp output. It does
not observe a fleet posture transition. Use one trial per fresh output path.

### Host regression

```sh
cargo build --locked -p kirra-consumer-ffi
cargo build --locked -p kirra-release-token --bin kirra_ros_release_mint
python3 robot/ftti_drill_test.py
python3 robot/ftti_drill.py --host --deadline-ms 500 --out /tmp/host-loss.csv
```

The host uses the demo key, a fresh epoch-bound Rust consumer, the existing V3
minter and the FFI smoke-test envelope. After a positive control it withholds
the next and all subsequent releases. No ROS publication, motor write or
hardware configuration occurs. Time starts at the first withheld period.
T1 and T2 are sampled after the Rust tick returns. T2 is the **requested**
zero in this mode. Python scheduling contributes to these elapsed times.
The 20-tick watchdog catches a missing ramp or zero. Exit 0 means this
regression ran to zero. The physical result is always INCONCLUSIVE and the
bundle gate rejects host evidence. The example deadline is illustrative.

### Bench replay

Use an isolated, supervised bench with an independent stop and a qualified
acquisition system. Collect the following ordered events in one recorder
clock domain. Trigger loss at the release boundary and keep releases inhibited
through the observation window. The recorder must qualify the moving baseline,
reject intervening re-acceleration, and confirm sustained standstill using
the hazard plan's sensor resolution and dwell requirement before marking T3.
Preserve raw traces, device build and calibration alongside the capture.
The importer trusts the recorder's labels. It cannot authenticate a sensor,
establish clock synchronization or infer a chassis stop from wheel slip.

| Event | Source | Meaning |
|---|---|---|
| moving | encoder | Positive measured forward speed immediately before injection |
| T0 release_lost | injector | First scheduled release actually suppressed |
| T1 stop_ramp | consumer | First SS-002 active stop decision |
| T2 zero_command | bus | First observed zero linear and angular command |
| T3 stopped | encoder | Independently confirmed standstill after T2 |

Synthetic format example only, with integer nanoseconds and integer velocities.
Use a unique capture ID for each acquisition. Do not submit fixtures as field evidence.

```jsonl
{"run_id":"demo","clock":"monotonic_ns","fault":"release_loss","stage":"moving","source":"encoder","ns":1000000,"speed_mm_s":150}
{"run_id":"demo","clock":"monotonic_ns","fault":"release_loss","stage":"release_lost","source":"injector","ns":10000000}
{"run_id":"demo","clock":"monotonic_ns","fault":"release_loss","stage":"stop_ramp","source":"consumer","ns":210000000}
{"run_id":"demo","clock":"monotonic_ns","fault":"release_loss","stage":"zero_command","source":"bus","ns":310000000,"linear_mm_s":0,"angular_mrad_s":0}
{"run_id":"demo","clock":"monotonic_ns","fault":"release_loss","stage":"stopped","source":"encoder","ns":410000000,"speed_mm_s":0}
```

```sh
python3 robot/ftti_drill.py --capture trial.jsonl --run-id "$RUN_ID" \
  --deadline-ms "$HAZARD_LIMIT_MS" --uncertainty-ns "$INTERVAL_ERROR_NS" --out trial.csv
python3 robot/evidence_bundle.py --timing trial.csv --out trial-bundle
```

Supply the approved hazard limit and the total bounded interval error including
synchronization, marker delay and quantization. PASS (0) requires T3−T0 plus
error at or below the limit. FAIL (1) requires the lower bound above the limit.
Overlap, missing or inconsistent evidence is INCONCLUSIVE (2). CSV spans
are in ns. The adjacent metadata retains the events, capture and CSV hashes,
limit, error and decision. Hashes detect changes relative to trusted metadata.
A replay PASS applies only to this recording. It is not WCET or certification.
