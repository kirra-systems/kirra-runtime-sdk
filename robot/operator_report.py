#!/usr/bin/env python3
"""Read-only R2 operator snapshot. Defaults to printing a single report."""
import argparse
import concurrent.futures
import datetime
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time

SERVICES = (
    ("Kirra verifier", "kirra-verifier", 8090, "/ready", "ready"),
    ("Occy planner", "kirra-planner", 8100, "/health", "ok"),
    ("TAJ perception", "kirra-taj", 8101, "/health", "ok"),
    ("Mick commands", "kirra-mick", 8102, "/health", "ok"),
    ("R2 controller consumer", "kirra-consumer", None, None, None),
)
NODES = (
    ("Occy doer", "/occy_doer"),
    ("TAJ perception governor", "/perception_governor"),
    ("Kirra command interceptor", "/cmd_vel_interceptor"),
    ("Parko detector", "/parko/parko_detector"),
    ("Parko governor", "/parko/parko_governor"),
)


def get(port, path):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
    try:
        conn.request("GET", path)
        response = conn.getresponse()
        error = "" if response.status == 200 else f"HTTP {response.status}"
        try:
            data = json.loads(response.read(16385))
        except (OSError, ValueError, http.client.HTTPException):
            return {}, error or "Unexpected response"
        return (data, error) if isinstance(data, dict) else ({}, error or "Unexpected response")
    except (OSError, ValueError, http.client.HTTPException):
        return {}, "No response"
    finally:
        conn.close()


def command(args):
    try:
        result = subprocess.run(args, capture_output=True, text=True, timeout=4, check=False)
        if result.returncode == 0:
            return result.stdout
    except (OSError, subprocess.TimeoutExpired, UnicodeError):
        pass
    return None


def label(value):
    return value if isinstance(value, str) and re.fullmatch(r"[A-Za-z0-9_.+:-]{1,90}", value) else None


IDENTITY = {"Kirra verifier": "kirra-verifier", "Occy planner": "occy", "Mick commands": "mick"}


def service(spec):
    name, unit, port, path, expected = spec
    detail = []
    if unit:
        out = command(["systemctl", "show", unit + ".service", "-p", "LoadState,ActiveState,SubState"])
        props = dict(s.split("=", 1) for s in (out or "").splitlines() if "=" in s)
        state = props.get("LoadState", "unknown")
        if state == "loaded":
            state = props.get("ActiveState", "?") + "/" + props.get("SubState", "?")
        detail.append("Unit " + state)
    build_id = None
    version = None
    if port:
        data, error = get(port, path)
        status = label(data.get("status"))
        detail.append(error or ("Responding" if status == expected else "Readiness " + (status or "unknown")))
        if name in IDENTITY and data.get("service") == IDENTITY[name] and (
            not error or (path == "/ready" and error == "HTTP 503" and status == "db_unavailable")
        ):
            version = label(data.get("pkg_version"))
            candidate = data.get("build_id")
            if isinstance(candidate, str) and re.fullmatch(r"sha256:[0-9a-f]{64}", candidate):
                build_id = candidate
        elif name in IDENTITY and data.get("service") not in (None, IDENTITY[name]):
            detail[-1] = "Unexpected service identity"
        if name == "TAJ perception":
            caps, _ = get(port, "/capabilities")
            if caps.get("service") == "taj":
                version = label(caps.get("pkg_version"))
            watchdog = label(data.get("scan_liveness_watchdog"))
            terminal = data.get("scan_liveness_terminal")
            detail.append("Scan watchdog " + (watchdog or "unknown"))
            if terminal is True:
                detail.append("Terminal fault latched")
    return {"name": name, "status": " · ".join(detail), "version": version, "build_id": build_id}


def ros_rows():
    output = command(["ros2", "node", "list"]) if shutil.which("ros2") else None
    names = set((output or "").splitlines())
    rows = []
    for label_, node in NODES:
        status = "ROS graph unavailable" if output is None else (
            "Seen on ROS graph" if node in names else "Unobserved on ROS graph")
        rows.append({"name": label_, "status": status, "version": None})
    return rows


def motion(data, error):
    if error:
        return "Unavailable · " + error
    if not data:
        return "No accepted request recorded"
    intent = data.get("intent")
    kind = label(intent.get("intent")) if isinstance(intent, dict) else None
    if isinstance(data.get("destination"), dict):
        kind = "destination"
    if not kind:
        return "Unrecognized request format"
    stamp = data.get("at_ms")
    when = "time unknown"
    if type(stamp) is int and 0 < stamp < 253402300800000:
        when = datetime.datetime.fromtimestamp(stamp / 1000, datetime.timezone.utc).strftime("%Y-%m-%d %H:%M:%S UTC")
    seq = data.get("seq")
    sequence = f" · #{seq}" if type(seq) is int and 0 <= seq < 2**64 else ""
    return f"{kind.replace('_', ' ').capitalize()} accepted · {when}{sequence}"


def latest_request():
    data, error = get(8102, "/motion/last")
    if error != "HTTP 404":
        return motion(data, error)
    data, error = get(8102, "/intent/last")
    if not error and "intent" in data and data["intent"] is None:
        return "Intent feed · No accepted intent recorded"
    if not error and not isinstance(data.get("intent"), dict):
        return "Intent feed · Unrecognized response"
    return "Intent feed · " + motion(data, error)


def verdict(data, error):
    if error == "HTTP 503" and data.get("error") == "NARRATOR_NOT_CONFIGURED":
        return "Verdict reporting is not configured in Mick"
    if error:
        return "Unavailable · " + error
    if "last" in data and data["last"] is None:
        return "No verdict recorded"
    last = data.get("last")
    if not isinstance(last, dict) or not label(last.get("action")):
        return "Unknown"
    code = label(last.get("deny_code"))
    reason = last.get("explanation")
    explanation = ""
    if isinstance(reason, str):
        explanation = " ".join("".join(c if c.isprintable() else " " for c in reason).split())[:160]
    return " · ".join(str(part) for part in (last["action"], code, explanation) if part)


def snapshot(robot_id):
    stamp = time.time_ns() // 1000000
    with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
        graph = pool.submit(ros_rows)
        request = pool.submit(latest_request)
        decision = pool.submit(get, 8102, "/narration/last")
        rows = list(pool.map(service, SERVICES)) + graph.result()
    return {"version": 1, "robot_id": robot_id, "sampled_at_ms": stamp, "components": rows,
            "last_request": request.result(), "last_verdict": verdict(*decision.result())}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--robot-id", default="r2-bench")
    parser.add_argument("--output-dir", type=Path)
    parser.add_argument("--watch", action="store_true")
    args = parser.parse_args()
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}", args.robot_id):
        parser.error("invalid robot ID")
    while True:
        report = snapshot(args.robot_id)
        if args.output_dir:
            args.output_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
            with tempfile.NamedTemporaryFile(dir=args.output_dir, mode="w", delete=False) as f:
                try:
                    json.dump(report, f, allow_nan=False)
                    f.flush()
                    os.replace(f.name, args.output_dir / (args.robot_id + ".json"))
                finally:
                    Path(f.name).unlink(missing_ok=True)
        else:
            for row in report["components"]:
                print(f"{row['name']}  |  {row['status']}  |  version {row['version'] or 'unknown'}"
                      + (f"  |  build {row.get('build_id') or 'unknown'}" if row["name"] in IDENTITY else ""))
            print("Mick command feed:", report["last_request"])
            print("Latest verifier verdict (independent):", report["last_verdict"])
            print("Stop delivery and physical stop: unconfirmed by these feeds", flush=True)
        if not args.watch:
            break
        time.sleep(3)


if __name__ == "__main__":
    main()
