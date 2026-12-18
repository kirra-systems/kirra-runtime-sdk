#!/usr/bin/env python3
"""verdict_latency.py — measure the verifier's verdict path on the Orin, to CSV.

Priority-1 step 4 of the R2 floor plan: "collect verdict-path latency under
load on the target and publish it next to the host-indicative numbers."

WHAT IS MEASURED
----------------
1. CLIENT round trip, per request: POST /actuator/motion/command over one
   keep-alive connection (so TCP setup is not in the number), timed with
   perf_counter_ns from just before the send to the last response byte. This
   is the latency the cmd_vel_interceptor actually experiences.
2. SERVER envelope time: the verifier's own
   `kirra_actuator_envelope_duration_seconds` Prometheus histogram, scraped
   before and after the run. The bucket DELTA is the in-process distribution
   of every request that hit the route during the run: the measured ones AND
   the `--load-workers` traffic (and the interceptor, if the ROS stack is up
   — stop it for a clean number).

"Under load" = `--load-workers K` concurrent clients hammering the same route
in background threads (their samples are not recorded) and/or
`--cpu-stress P` busy-loop processes competing for the cores.

EVIDENCE CLASS — READ BEFORE CITING
-----------------------------------
These numbers are INDICATIVE. Per docs/safety/WCET_MEASUREMENT_METHODOLOGY.md
§4 (the host-indicative rule), only QNX-target-under-FIFO measurements are
WCET. An Orin running Linux is the real deployment hardware, so the meta file
labels a Jetson run `TARGET-INDICATIVE` and anything else `HOST-INDICATIVE`;
neither is ever WCET.

ZERO ACTUATION
--------------
Requests carry no release_binding and no consumer_epoch, so the verifier mints
nothing a consumer could execute, and nothing is published on ROS. The default
command (0.02 m/s straight from standstill) is an in-envelope Allow; `--mix`
interleaves an overspeed clamp and an invalid-dt deny so all three verdict arms
are timed. Deny samples write audit rows (that is part of the path).

USAGE
-----
  KIRRA_ADMIN_TOKEN=... python3 robot/verdict_latency.py \
      --out /tmp/timing/verdict_latency.csv --samples 5000 \
      --load-workers 4 --cpu-stress 2 --mix

Warm-up requests (`--warmup`, default 100) are sent and NOT recorded.
Writes <out> (CSV) and <out>.meta.json (environment + summary + server
histogram delta). Pure helpers (`percentile`, `summarize`, `parse_histogram`,
`histogram_delta`, `evidence_class`) are tested in verdict_latency_test.py.
"""

from __future__ import annotations

import argparse
import csv
import http.client
import json
import multiprocessing
import os
import platform
import re
import subprocess
import sys
import threading
import time
import urllib.parse
from pathlib import Path

HERE = Path(__file__).resolve().parent
HISTOGRAM = "kirra_actuator_envelope_duration_seconds"
CSV_FIELDS = ["seq", "scenario", "load_workers", "cpu_stress",
              "http_status", "action", "rtt_us", "t_wall_ms"]

# scenario -> (linear m/s, dt s). No binding, no epoch (see ZERO ACTUATION).
SCENARIOS = {
    "allow": (0.02, 0.05),
    "clamp": (5.0, 0.05),
    "deny": (0.1, 0.0),
}


# ---------------------------------------------------------------------------
# Pure helpers
# ---------------------------------------------------------------------------
def percentile(sorted_vals: list, p: float):
    """Nearest-rank percentile on an ascending list (no interpolation, so the
    reported value is always one that was actually observed)."""
    if not sorted_vals:
        return None
    k = max(1, -(-len(sorted_vals) * p // 100))  # ceil(n*p/100), at least 1
    return sorted_vals[int(min(k, len(sorted_vals))) - 1]


def summarize(values: list) -> dict:
    v = sorted(values)
    if not v:
        return {"n": 0}
    return {"n": len(v), "min": v[0], "p50": percentile(v, 50), "p90": percentile(v, 90),
            "p99": percentile(v, 99), "p99_9": percentile(v, 99.9), "max": v[-1],
            "mean": round(sum(v) / len(v), 1)}


_BUCKET_RE = re.compile(
    r'^' + HISTOGRAM + r'_bucket\{[^}]*le="([^"]+)"[^}]*\}\s+([0-9.eE+-]+)\s*$')
_COUNT_RE = re.compile(r'^' + HISTOGRAM + r'_(count|sum)\{[^}]*\}\s+([0-9.eE+-]+)\s*$')


def parse_histogram(text: str) -> dict:
    """{'buckets': {le_str: cumulative_count}, 'count': n, 'sum': seconds}."""
    out = {"buckets": {}, "count": None, "sum": None}
    for line in (text or "").splitlines():
        m = _BUCKET_RE.match(line)
        if m:
            out["buckets"][m.group(1)] = float(m.group(2))
            continue
        m = _COUNT_RE.match(line)
        if m:
            out[m.group(1)] = float(m.group(2))
    return out


def histogram_delta(before: dict, after: dict) -> dict:
    """Bucket-wise after-minus-before. Missing `before` (first scrape failed)
    → None rather than a guess."""
    if not before or not after or before.get("count") is None or after.get("count") is None:
        return None
    return {
        "buckets": {le: after["buckets"][le] - before["buckets"].get(le, 0.0)
                    for le in after["buckets"]},
        "count": after["count"] - before["count"],
        "sum_seconds": (after["sum"] or 0.0) - (before["sum"] or 0.0),
    }


def evidence_class(device_model: str | None) -> str:
    if device_model and ("jetson" in device_model.lower() or "orin" in device_model.lower()):
        return "TARGET-INDICATIVE"
    return "HOST-INDICATIVE"


# What a sample must come back as to count as a timing of THAT verdict arm. A
# 401/403/503 (auth, posture gate) never ran the kinematic evaluator, so it is
# kept in the raw CSV but never enters the verdict-latency distribution.
EXPECTED_ACTIONS = {
    "allow": {"Allow"},
    "clamp": {"ClampLinear", "ClampBoth"},
    "deny": {"DenyBreach:INVALID_TIME_DELTA"},
}


def is_valid_sample(scenario: str, action: str) -> bool:
    return action in EXPECTED_ACTIONS.get(scenario, set())


def connection_target(base_url: str):
    """(connection class, host, port) honouring the scheme: an https URL must
    never send the bearer token over plaintext."""
    u = urllib.parse.urlsplit(base_url)
    if u.scheme == "https":
        return http.client.HTTPSConnection, u.hostname, u.port or 443
    if u.scheme == "http":
        return http.client.HTTPConnection, u.hostname, u.port or 80
    raise ValueError(f"unsupported verifier URL scheme {u.scheme!r} (use http or https)")


def schedule(samples: int, mix: bool) -> list:
    if not mix:
        return ["allow"] * samples
    cycle = ["allow", "allow", "clamp", "deny"]
    return [cycle[i % len(cycle)] for i in range(samples)]


# ---------------------------------------------------------------------------
# I/O
# ---------------------------------------------------------------------------
class Client:
    """One keep-alive connection; reconnects once on a dropped socket."""

    def __init__(self, base_url: str, token: str, client_id: str):
        self.conn_cls, self.host, self.port = connection_target(base_url)
        self.headers = {"Content-Type": "application/json",
                        "Authorization": f"Bearer {token}",
                        "x-kirra-client-id": client_id}
        self.conn = self.conn_cls(self.host, self.port, timeout=5)

    def post(self, body: bytes):
        for attempt in (0, 1):
            try:
                t0 = time.perf_counter_ns()
                self.conn.request("POST", "/actuator/motion/command", body, self.headers)
                resp = self.conn.getresponse()
                raw = resp.read()
                t1 = time.perf_counter_ns()
                return resp.status, raw, (t1 - t0) // 1000
            except (http.client.HTTPException, OSError):
                self.conn.close()
                self.conn = self.conn_cls(self.host, self.port, timeout=5)
                if attempt:
                    return 0, b"", None
        return 0, b"", None


def body_for(scenario: str) -> bytes:
    linear, dt = SCENARIOS[scenario]
    return json.dumps({"linear_velocity_mps": linear, "steering_angle_deg": 0.0,
                       "current_velocity_mps": 0.0, "current_steering_angle_deg": 0.0,
                       "delta_time_s": dt}).encode()


def action_of(status: int, raw: bytes) -> str:
    try:
        parsed = json.loads(raw)
    except ValueError:
        return "UNPARSEABLE"
    if status == 200 and isinstance(parsed, dict):
        return str(parsed.get("action"))
    if status == 400 and isinstance(parsed, dict) and parsed.get("denied"):
        return f"DenyBreach:{parsed.get('code')}"
    return f"HTTP_{status}"


def _burn(stop_at: float):
    while time.time() < stop_at:
        pass


def _load_worker(url, token, stop: threading.Event):
    c = Client(url, token, "verdict-latency-load")
    body = body_for("allow")
    while not stop.is_set():
        c.post(body)


def _read(path: str) -> str | None:
    try:
        return Path(path).read_text(errors="replace").strip("\x00\n ")
    except OSError:
        return None


def _cmd(args: list) -> str | None:
    try:
        return subprocess.run(args, capture_output=True, text=True, timeout=10).stdout.strip() or None
    except (OSError, subprocess.TimeoutExpired):
        return None


def environment() -> dict:
    model = _read("/proc/device-tree/model")
    cpu = None
    for line in (_read("/proc/cpuinfo") or "").splitlines():
        if line.lower().startswith(("model name", "hardware")):
            cpu = line.split(":", 1)[1].strip()
            break
    return {
        "hostname": platform.node(), "uname": " ".join(platform.uname()),
        "device_model": model, "cpu": cpu, "nproc": os.cpu_count(),
        "nvpmodel": _cmd(["nvpmodel", "-q"]), "l4t_release": _read("/etc/nv_tegra_release"),
        "python": sys.version.split()[0],
        "git_commit": _cmd(["git", "-C", str(HERE.parent), "rev-parse", "HEAD"]),
        "git_dirty": bool(_cmd(["git", "-C", str(HERE.parent), "status", "--porcelain"])),
    }


def scrape(metrics_url: str, token: str | None):
    import urllib.request
    req = urllib.request.Request(metrics_url)
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(req, timeout=5) as r:
            return parse_histogram(r.read().decode(errors="replace"))
    except OSError:
        return None


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--out", required=True, type=Path)
    ap.add_argument("--samples", type=int, default=2000)
    ap.add_argument("--warmup", type=int, default=100)
    ap.add_argument("--rate-hz", type=float, default=0.0,
                    help="pace measured requests (0 = back-to-back)")
    ap.add_argument("--load-workers", type=int, default=0)
    ap.add_argument("--cpu-stress", type=int, default=0)
    ap.add_argument("--mix", action="store_true", help="interleave allow/clamp/deny")
    ap.add_argument("--label", default="")
    ap.add_argument("--verifier-url", default=os.environ.get("KIRRA_VERIFIER_URL", "http://localhost:8090"))
    ap.add_argument("--metrics-url", default=os.environ.get("KIRRA_METRICS_URL"))
    args = ap.parse_args(argv)

    token = os.environ.get("KIRRA_DRILL_TOKEN") or os.environ.get("KIRRA_ADMIN_TOKEN")
    if not token:
        print("FATAL: set KIRRA_DRILL_TOKEN or KIRRA_ADMIN_TOKEN", file=sys.stderr)
        return 2
    metrics_url = args.metrics_url or args.verifier_url.rstrip("/") + "/metrics"
    args.out.parent.mkdir(parents=True, exist_ok=True)

    env = environment()
    try:
        client = Client(args.verifier_url, token, "verdict-latency")
    except ValueError as e:
        print(f"FATAL: {e}", file=sys.stderr)
        return 2
    for _ in range(args.warmup):
        client.post(body_for("allow"))

    stop = threading.Event()
    loaders = [threading.Thread(target=_load_worker, args=(args.verifier_url, token, stop), daemon=True)
               for _ in range(args.load_workers)]
    for t in loaders:
        t.start()
    burners = [multiprocessing.Process(target=_burn, args=(time.time() + 24 * 3600,), daemon=True)
               for _ in range(args.cpu_stress)]
    for p in burners:
        p.start()

    before = scrape(metrics_url, token)
    period = 1.0 / args.rate_hz if args.rate_hz > 0 else 0.0
    by_scenario: dict = {}
    statuses: dict = {}
    invalid = 0
    try:
        with open(args.out, "w", newline="") as fh:
            w = csv.DictWriter(fh, fieldnames=CSV_FIELDS)
            w.writeheader()
            next_t = time.perf_counter()
            for seq, scenario in enumerate(schedule(args.samples, args.mix)):
                status, raw, rtt_us = client.post(body_for(scenario))
                action = action_of(status, raw) if status else "CONNECTION_FAILED"
                w.writerow({"seq": seq, "scenario": scenario,
                            "load_workers": args.load_workers, "cpu_stress": args.cpu_stress,
                            "http_status": status, "action": action,
                            "rtt_us": "" if rtt_us is None else rtt_us,
                            "t_wall_ms": int(time.time() * 1000)})
                statuses[action] = statuses.get(action, 0) + 1
                if rtt_us is not None and is_valid_sample(scenario, action):
                    by_scenario.setdefault(scenario, []).append(rtt_us)
                else:
                    invalid += 1
                if period:
                    next_t += period
                    time.sleep(max(0.0, next_t - time.perf_counter()))
    finally:
        after = scrape(metrics_url, token)
        stop.set()
        for p in burners:
            p.terminate()
        for t in loaders:
            t.join(timeout=5)

    all_rtt = [v for vals in by_scenario.values() for v in vals]
    meta = {
        "label": args.label,
        "evidence_class": evidence_class(env.get("device_model")),
        "evidence_note": ("INDICATIVE, never WCET: WCET requires QNX-target-under-FIFO "
                          "(docs/safety/WCET_MEASUREMENT_METHODOLOGY.md §4)."),
        "what": "client round trip POST /actuator/motion/command over keep-alive HTTP, microseconds",
        "run_parameters": {k: (str(v) if isinstance(v, Path) else v) for k, v in vars(args).items()},
        "environment": env,
        "client_rtt_us": {"all": summarize(all_rtt),
                          **{s: summarize(v) for s, v in sorted(by_scenario.items())}},
        "actions": statuses,
        # Only samples that came back as their scenario's expected verdict are
        # in client_rtt_us. Any other response (auth failure, posture 503,
        # connection error) invalidates the run as timing evidence.
        "invalid_samples": invalid,
        "valid": invalid == 0 and bool(all_rtt),
        "server_envelope_histogram_delta": histogram_delta(before, after),
    }
    Path(str(args.out) + ".meta.json").write_text(json.dumps(meta, indent=2, sort_keys=True) + "\n")
    s = meta["client_rtt_us"]["all"]
    print(f"{meta['evidence_class']}: n={s.get('n')} p50={s.get('p50')}us p99={s.get('p99')}us "
          f"p99.9={s.get('p99_9')}us max={s.get('max')}us  actions={statuses}")
    print(f"wrote {args.out} and {args.out}.meta.json")
    if not meta["valid"]:
        print(f"INVALID RUN: {invalid} sample(s) did not return their expected verdict "
              f"(see 'actions'); not citable as verdict-path timing", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
