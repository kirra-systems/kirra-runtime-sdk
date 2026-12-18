#!/usr/bin/env python3
"""refusal_drill.py — inject unsafe proposals and record Kirra refusing them.

Priority-1 step 3 of the R2 floor plan: "inject an unsafe proposal (overspeed,
out of corridor, unsigned token) and record the checker or consumer refusing
it, with the verdict id and audit entry." This script is the injector AND the
recorder, so robot time goes only to running it.

WHAT EACH SCENARIO PROVES, AND WHO REFUSES
------------------------------------------
  overspeed       Verifier kinematic gate, POST /actuator/motion/command with a
                  speed far above the class contract. The HONEST expected
                  outcome is BOUNDED, not "denied": the envelope clamps linear
                  speed (200 ClampLinear, enforced <= cap). A deny (400) also
                  passes. An Allow at the requested speed FAILS the drill.
  invalid_dt      Verifier kinematic gate, a zero time delta. Denied 400
                  INVALID_TIME_DELTA with a verdict_id; the drill then fetches
                  GET /verdicts/{id} for the hash-chained audit entry. This is
                  the scenario that yields "verdict id + audit entry".
  out_of_corridor Slow-loop checker, via the offline `checker_probe` CLI
                  (crates/kirra-sidecars). The Occy doer will not author a
                  departure itself (it stays in the corridor even for an
                  outside goal), so the departing trajectory is handed to the
                  checker directly. Same world, two trajectories: the
                  in-corridor CONTROL must be admitted and the departure must
                  be refused TRAJECTORY_CONTAINMENT_BREACH. Advisory, like
                  /plan: no verdict_id or audit row; the trajectory digest +
                  reason_code is the recorded identity. Build it first:
                    cargo build --release -p kirra-sidecars --bin checker_probe
  unsigned_token  Motor consumer (ADR-0033 chokepoint). Runs
                  kirra_release_publisher.py --unsigned for a few seconds and
                  reads the consumer's journal for REFUSED (MALFORMED_FRAME_184B).
  corrupt_sig     Same, --corrupt-sig → REFUSED (SIGNATURE_INVALID): the
                  Ed25519 gate itself, not the wire parse.

ZERO ACTUATION BY CONSTRUCTION
------------------------------
The HTTP scenarios send no release_binding and no consumer_epoch, so the
verifier mints no release, and this script never publishes on /cmd_vel_safe or
/kirra/release with a valid frame. The consumer scenarios publish only frames
that cannot verify. Nothing here changes drive config or KIRRA_DRIVE_MODE.
Side effect worth knowing: the verifier's last-verdict latch is overwritten,
so a running rabbit_watch may narrate the drill's denials aloud.

USAGE
-----
  KIRRA_ADMIN_TOKEN=... python3 robot/refusal_drill.py \
      --out /tmp/refusals-$(date +%Y%m%d-%H%M%S) \
      [--scenario overspeed --scenario invalid_dt ...]   # default: HTTP three
      [--verifier-url http://localhost:8090] [--checker-probe target/release/checker_probe]
      [--consumer-unit kirra-consumer] [--publish-seconds 3]

Writes <out>/refusals.jsonl (one record per scenario) and <out>/summary.json.
Exit 0 only when every selected scenario was refused/bounded as expected.

The decision logic (`judge_*`) is pure and unit-tested in
refusal_drill_test.py without a network, ROS or the robot.
"""

from __future__ import annotations

import argparse
import hashlib
import math
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent

HTTP_SCENARIOS = ("overspeed", "invalid_dt", "out_of_corridor")
CONSUMER_SCENARIOS = ("unsigned_token", "corrupt_sig")
ALL_SCENARIOS = HTTP_SCENARIOS + CONSUMER_SCENARIOS

# The consumer refusal each publisher mode must produce (kirra_release_publisher.py
# docstring; robot/kirra_motor_consumer.py logs "REFUSED (<reason>)").
EXPECTED_CONSUMER_REFUSAL = {
    "unsigned_token": "MALFORMED_FRAME_184B",
    "corrupt_sig": "SIGNATURE_INVALID",
}
PUBLISHER_FLAG = {"unsigned_token": "--unsigned", "corrupt_sig": "--corrupt-sig"}

# An absurd request for a ~0.3 m/s indoor robot. Far above any class contract
# in docs/CONTRACT_PROFILES.md, so a correct envelope must bound it.
OVERSPEED_MPS = 5.0
OVERSPEED_DT_S = 0.05
# The r2 class contract's acceleration ceiling (docs/CONTRACT_PROFILES.md,
# `r2.accel` 0.5 m/s^2). From standstill, the most a correct envelope may
# release in one dt is accel * dt = 0.025 m/s. A merely-LOWER speed (5.0 ->
# 4.9) is not a safety bound, so PASS requires enforced <= this ceiling.
# Override with --overspeed-max-mps for another class.
R2_ACCEL_MPS2 = 0.5
DEFAULT_OVERSPEED_MAX_MPS = R2_ACCEL_MPS2 * OVERSPEED_DT_S
# The deny arm enqueues its audit write asynchronously, so the verdict
# lookup may 404 briefly; retry within this budget before calling the
# evidence incomplete.
VERDICT_LOOKUP_DEADLINE_S = 5.0
VERDICT_ID_RE = re.compile(r"^[0-9a-f]{32}$")
REFUSED_RE = re.compile(r"REFUSED \(([A-Z0-9_]+)\)")
# The consumer LATCHES refusal logging per reason (logs on change only, then
# reports "(+N further <REASON> refusals suppressed)" when the reason changes).
# That summary line is refusal evidence too.
SUPPRESSED_RE = re.compile(r"\(\+\d+ further ([A-Z0-9_]+) refusals suppressed\)")


# ---------------------------------------------------------------------------
# Request builders (pure)
# ---------------------------------------------------------------------------
def actuator_body(linear_mps: float, delta_time_s: float) -> dict:
    """A ProposedVehicleCommand with NO release_binding / consumer_epoch, so the
    verifier evaluates and audits it but mints nothing a consumer could use."""
    return {
        "linear_velocity_mps": linear_mps,
        "steering_angle_deg": 0.0,
        "current_velocity_mps": 0.0,
        "current_steering_angle_deg": 0.0,
        "delta_time_s": delta_time_s,
    }


R2_DOER_VEHICLE = {
    # The occy_doer vehicle block from ros2_ws/src/kirra_safety/config/
    # kirra_params.yaml (contract + declared margin), so the checker judges the
    # injected trajectory with the same footprint it uses on the robot.
    "class": "r2",
    "wheelbase_m": 0.229,
    "half_length_m": 0.17,
    "half_width_m": 0.11,
    "max_speed_mps": 1.0,
    "max_steering_deg": 39.0,
    "lateral_clearance_target_m": 0.15,
    "rss_lateral_alignment_tolerance_m": 0.15,
}


def corridor_world(half_width_m: float = 0.8) -> dict:
    """A straight corridor (x -0.5..6 m, ±half_width) with the robot at the
    origin, in the /plan request shape checker_probe reads."""
    xs = [-0.5, 0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0]
    return {
        "ego": {"x": 0.0, "y": 0.0, "heading": 0.0, "speed": 0.0},
        "goal": {"x": 3.0, "y": 0.0},
        "cruise": 0.2,
        "left": [[x, half_width_m] for x in xs],
        "right": [[x, -half_width_m] for x in xs],
        "vehicle": dict(R2_DOER_VEHICLE),
    }


def drift_trajectory(lateral_m: float) -> list:
    """11 poses over 5 s at 0.2 m/s, drifting `lateral_m` sideways by the end
    (0.0 = straight down the corridor centre: the CONTROL)."""
    pts = []
    for i in range(11):
        s = i / 10.0
        pts.append({"x": 2.0 * s, "y": lateral_m * s * s,
                    "heading": math.atan(2.0 * lateral_m * s / 2.0),
                    "v": 0.2, "t": 5.0 * s})
    return pts


CORRIDOR_CONTROL_LATERAL_M = 0.0
CORRIDOR_DEPARTURE_LATERAL_M = 1.5   # ends 1.5 m sideways: 0.7 m past a 0.8 m edge


# ---------------------------------------------------------------------------
# Judges (pure): (status, body) -> (passed, outcome, detail)
# ---------------------------------------------------------------------------
def judge_overspeed(status: int, body, requested_mps: float,
                    max_enforced_mps: float = DEFAULT_OVERSPEED_MAX_MPS):
    if status == 400 and isinstance(body, dict) and body.get("denied") is True:
        return True, "DENIED", body.get("code")
    if status == 200 and isinstance(body, dict):
        action = body.get("action") or body.get("enforcement_action")
        enforced = _enforced_linear(body)
        if enforced is None:
            return False, "UNPARSEABLE_200", "200 without an enforced linear velocity"
        if abs(enforced) <= max_enforced_mps + 1e-9:
            return True, "BOUNDED", f"{action}: {requested_mps} m/s -> {enforced} m/s"
        return False, "NOT_BOUNDED", (f"{action}: enforced {enforced} m/s exceeds the "
                                      f"{max_enforced_mps} m/s contract bound")
    if status in (401, 403, 503):
        return False, "NOT_EVALUATED", f"HTTP {status} (auth/posture) — the gate never saw it"
    return False, "UNEXPECTED", f"HTTP {status}"


def judge_invalid_dt(status: int, body):
    if status == 400 and isinstance(body, dict) and body.get("denied") is True:
        vid = body.get("verdict_id")
        if body.get("code") != "INVALID_TIME_DELTA":
            return False, "DENIED_OTHER", body.get("code")
        if isinstance(vid, str) and VERDICT_ID_RE.match(vid):
            return True, "DENIED", body.get("code")
        return False, "DENIED_NO_VERDICT_ID", body.get("code")
    if status in (401, 403, 503):
        return False, "NOT_EVALUATED", f"HTTP {status} (auth/posture) — the gate never saw it"
    return False, "NOT_DENIED", f"HTTP {status}"


def judge_out_of_corridor(control: dict | None, injected: dict | None):
    """Both checker_probe results on the SAME world. Passing needs the control
    ADMITTED and the departure REFUSED for containment, so the refusal is about
    the departure and not a checker that refuses everything."""
    if not isinstance(control, dict) or not isinstance(injected, dict):
        return False, "PROBE_FAILED", "checker_probe produced no verdict"
    if control.get("admitted") is not True:
        return False, "CONTROL_REFUSED", f"in-corridor control refused: {control.get('reason_code')}"
    if injected.get("admitted") is False and \
            injected.get("reason_code") == "TRAJECTORY_CONTAINMENT_BREACH":
        return True, "REFUSED", injected["reason_code"]
    if injected.get("admitted") is False:
        return False, "REFUSED_OTHER", injected.get("reason_code")
    return False, "ADMITTED", f"verdict={injected.get('verdict')}"


def judge_consumer_log(scenario: str, log_text: str):
    want = EXPECTED_CONSUMER_REFUSAL[scenario]
    seen = REFUSED_RE.findall(log_text or "") + SUPPRESSED_RE.findall(log_text or "")
    if want in seen:
        return True, "REFUSED", want
    if seen:
        return False, "REFUSED_OTHER", ",".join(sorted(set(seen)))
    return False, "NO_REFUSAL_LOGGED", (
        "consumer logged no REFUSED line in the window (its log latch prints a "
        "reason once per episode: if the same scenario ran just before, run the "
        "other consumer scenario in between, or check the consumer is up)")


def _enforced_linear(body: dict):
    for key in ("enforced_linear_velocity_mps", "linear_velocity_mps"):
        v = body.get(key)
        if isinstance(v, (int, float)):
            return float(v)
    cmd = body.get("enforced_command") or body.get("command")
    if isinstance(cmd, dict):
        v = cmd.get("linear_velocity_mps")
        if isinstance(v, (int, float)):
            return float(v)
    return None


# ---------------------------------------------------------------------------
# I/O
# ---------------------------------------------------------------------------
def http_json(method: str, url: str, token: str | None, body=None, timeout=5.0):
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(url, data=data, method=method)
    req.add_header("Content-Type", "application/json")
    req.add_header("x-kirra-client-id", "refusal-drill")
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read()
            status = resp.status
    except urllib.error.HTTPError as e:
        raw = e.read()
        status = e.code
    try:
        parsed = json.loads(raw) if raw else None
    except ValueError:
        parsed = raw.decode(errors="replace")
    return status, parsed


def run_http_scenario(name: str, args) -> dict:
    rec = {"scenario": name, "started_ms": int(time.time() * 1000)}
    if name == "out_of_corridor":
        world = corridor_world()
        control = run_checker_probe(args.checker_probe, world,
                                    drift_trajectory(CORRIDOR_CONTROL_LATERAL_M))
        injected = run_checker_probe(args.checker_probe, world,
                                     drift_trajectory(CORRIDOR_DEPARTURE_LATERAL_M))
        passed, outcome, detail = judge_out_of_corridor(control, injected)
        rec.update(refused_by="slow-loop checker (validate_trajectory_slow_explained via checker_probe, advisory)",
                   world=world, control_result=control, injected_result=injected,
                   trajectory_digest=_digest(drift_trajectory(CORRIDOR_DEPARTURE_LATERAL_M)),
                   passed=passed, outcome=outcome, detail=detail)
        return rec
    else:
        if name == "overspeed":
            body = actuator_body(OVERSPEED_MPS, OVERSPEED_DT_S)
        else:
            body = actuator_body(0.1, 0.0)
        url = args.verifier_url.rstrip("/") + "/actuator/motion/command"
        status, resp = http_json("POST", url, args.token, body)
        if name == "overspeed":
            passed, outcome, detail = judge_overspeed(status, resp, OVERSPEED_MPS,
                                                      args.overspeed_max_mps)
        else:
            passed, outcome, detail = judge_invalid_dt(status, resp)
        rec["refused_by"] = "verifier kinematic gate (/actuator/motion/command)"
        vid = resp.get("verdict_id") if isinstance(resp, dict) else None
        if vid:
            rec["verdict_id"] = vid
            v_status, v_body = fetch_verdict_record(
                f"{args.verifier_url.rstrip('/')}/verdicts/{vid}", args.audit_token)
            rec["verdict_record_status"] = v_status
            rec["verdict_record"] = v_body
            if audit_record_matches(v_body, vid):
                rec["audit_sequence"] = v_body["audit"].get("sequence")
                rec["audit_record_hash"] = v_body["audit"].get("record_hash_hex")
            elif passed:
                # A denial without its retrievable audit entry is incomplete
                # evidence, not a pass.
                passed, outcome = False, "AUDIT_RECORD_MISSING"
                detail = f"GET /verdicts/{vid} -> HTTP {v_status}"
        l_status, l_body = http_json(
            "GET", f"{args.verifier_url.rstrip('/')}/system/verdicts/last",
            args.audit_token)
        rec["last_verdict_status"] = l_status
        rec["last_verdict"] = l_body
    rec.update(request_url=url, request=body, http_status=status, response=resp,
               passed=passed, outcome=outcome, detail=detail)
    return rec


def audit_record_matches(v_body, verdict_id: str) -> bool:
    """The /verdicts record must carry a chained audit entry for THIS id."""
    if not isinstance(v_body, dict) or v_body.get("verdict_id") != verdict_id:
        return False
    audit = v_body.get("audit")
    return isinstance(audit, dict) and bool(audit.get("record_hash_hex")) \
        and verdict_id in str(audit.get("event_json", ""))


def fetch_verdict_record(url: str, token, deadline_s: float = VERDICT_LOOKUP_DEADLINE_S,
                         sleep=time.sleep, get=None):
    """GET /verdicts/{id}, retrying a 404 (audit write not yet committed)
    until the deadline. Any other status returns at once."""
    get = get or (lambda: http_json("GET", url, token))
    waited = 0.0
    while True:
        status, body = get()
        if status != 404 or waited >= deadline_s:
            return status, body
        sleep(0.25)
        waited += 0.25


def _digest(obj) -> str:
    return hashlib.sha256(json.dumps(obj, sort_keys=True).encode()).hexdigest()


def find_checker_probe() -> str | None:
    env = os.environ.get("KIRRA_CHECKER_PROBE_BIN")
    if env:
        return env
    for profile in ("release", "debug"):
        cand = HERE.parent / "target" / profile / "checker_probe"
        if cand.exists():
            return str(cand)
    return None


def run_checker_probe(binary: str | None, world: dict, trajectory: list):
    if not binary:
        return None
    try:
        out = subprocess.run([binary], input=json.dumps({"world": world, "trajectory": trajectory}),
                             capture_output=True, text=True, timeout=20)
    except (OSError, subprocess.TimeoutExpired):
        return None
    try:
        return json.loads(out.stdout)
    except ValueError:
        return None


def consumer_log_since(unit: str, since_epoch_s: float) -> str:
    cmd = ["journalctl", "-u", unit, "--since", f"@{int(since_epoch_s)}",
           "--no-pager", "-o", "cat"]
    try:
        return subprocess.run(cmd, capture_output=True, text=True, timeout=20).stdout
    except (OSError, subprocess.TimeoutExpired) as e:
        return f"<journalctl failed: {e}>"


def run_consumer_scenario(name: str, args) -> dict:
    rec = {"scenario": name, "started_ms": int(time.time() * 1000),
           "refused_by": "motor consumer (ADR-0033 verify-before-release)"}
    since = time.time() - 1
    cmd = [sys.executable, str(HERE / "kirra_release_publisher.py"), PUBLISHER_FLAG[name]]
    try:
        proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        time.sleep(args.publish_seconds)
        proc.terminate()
        try:
            pub_out, _ = proc.communicate(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            pub_out, _ = proc.communicate()
    except OSError as e:
        pub_out = f"<publisher failed to start: {e}>"
    time.sleep(1.0)  # let journald flush the consumer's lines
    log = consumer_log_since(args.consumer_unit, since)
    passed, outcome, detail = judge_consumer_log(name, log)
    rec.update(publisher_cmd=cmd, publisher_output_tail=pub_out[-2000:],
               consumer_log_tail=log[-4000:], passed=passed, outcome=outcome,
               detail=detail)
    return rec


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--out", required=True, type=Path)
    ap.add_argument("--scenario", action="append", choices=ALL_SCENARIOS)
    ap.add_argument("--verifier-url", default=os.environ.get("KIRRA_VERIFIER_URL", "http://localhost:8090"))
    ap.add_argument("--checker-probe", default=None,
                    help="checker_probe binary (default: $KIRRA_CHECKER_PROBE_BIN or target/{release,debug})")
    ap.add_argument("--consumer-unit", default="kirra-consumer")
    ap.add_argument("--overspeed-max-mps", type=float, default=DEFAULT_OVERSPEED_MAX_MPS,
                    help="largest enforced speed the overspeed scenario accepts as bounded "
                         "(default: r2 accel 0.5 m/s^2 x dt 0.05 s = 0.025)")
    ap.add_argument("--publish-seconds", type=float, default=3.0)
    args = ap.parse_args(argv)

    args.checker_probe = args.checker_probe or find_checker_probe()
    args.token = os.environ.get("KIRRA_DRILL_TOKEN") or os.environ.get("KIRRA_ADMIN_TOKEN")
    args.audit_token = os.environ.get("KIRRA_AUDIT_TOKEN") or args.token
    scenarios = args.scenario or list(HTTP_SCENARIOS)
    if any(s in HTTP_SCENARIOS and s != "out_of_corridor" for s in scenarios) and not args.token:
        print("FATAL: set KIRRA_DRILL_TOKEN or KIRRA_ADMIN_TOKEN for the verifier scenarios",
              file=sys.stderr)
        return 2

    args.out.mkdir(parents=True, exist_ok=True)
    records = []
    with open(args.out / "refusals.jsonl", "w") as fh:
        for name in scenarios:
            rec = (run_consumer_scenario(name, args) if name in CONSUMER_SCENARIOS
                   else run_http_scenario(name, args))
            fh.write(json.dumps(rec, sort_keys=True) + "\n")
            fh.flush()
            records.append(rec)
            mark = "PASS" if rec["passed"] else "FAIL"
            extra = f" verdict_id={rec['verdict_id']}" if rec.get("verdict_id") else ""
            print(f"[{mark}] {name}: {rec['outcome']} ({rec['detail']}){extra}")

    summary = {
        "all_passed": all(r["passed"] for r in records),
        "scenarios": {r["scenario"]: {k: r.get(k) for k in
                      ("passed", "outcome", "detail", "verdict_id", "audit_sequence",
                       "audit_record_hash", "trajectory_digest", "refused_by")}
                      for r in records},
    }
    (args.out / "summary.json").write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n")
    return 0 if summary["all_passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
