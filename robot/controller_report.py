#!/usr/bin/env python3
"""Publish R2 controller observations for Live Fleet, without opening a UART."""
import argparse
from datetime import datetime
import fcntl
import json
import os
from pathlib import Path
import re
import tempfile
import time

from doctor.modules import controller


def publish(path, report):
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as f:
        try:
            json.dump(report, f, allow_nan=False)
            f.flush()
            os.chmod(f.name, 0o640)
            os.replace(f.name, path)
        finally:
            Path(f.name).unlink(missing_ok=True)


def window(data):
    session = controller.bridge_session(data)
    if not session or session["samples"] < 2:
        raise ValueError("Expected a pinned session and consecutive samples")
    times = [int(line.split()[2]) for line in data.splitlines() if line.startswith(b"SAMPLE ")]
    gaps = [b - a for a, b in zip(times, times[1:])]
    return session, dict(reports=len(times), mean_ms=sum(gaps) / len(gaps) / 1000,
                         max_ms=max(gaps) / 1000)


def recorded(path, log):
    raw = json.loads(controller.regular_bytes(path))
    module, = [m for m in raw["modules"] if m["name"] == "controller"]
    meta = module["metadata"]
    if module["status"] != "PASS" or meta["scope"] not in ("saved capture", "live"):
        raise ValueError("Expected a successful controller discovery report")
    at = datetime.fromisoformat(raw["timestamp"].replace("Z", "+00:00"))
    if at.utcoffset() is None:
        raise ValueError("Expected a timestamp with timezone")
    evidence = meta["evidence"]
    firmware = meta["firmware"]
    session = None
    cadence = None
    if firmware == "LAB3":
        session = {k: evidence[k] for k in ("digest", "boot", "attempt")}
        if session["digest"] not in controller.LAB3:
            raise ValueError("Unknown LAB3 pin")
    elif firmware not in ("stock V3.6.5", "stock-compatible (patch unknown)"):
        raise ValueError("Unknown controller")
    if log:
        bridge, cadence = window(controller.regular_bytes(log))
        if not session or any(bridge[k] != session[k] for k in session):
            raise ValueError("Bridge log belongs to another session")
    return dict(firmware=firmware, session=session, capabilities=meta["verified_capabilities"],
                source="Doctor: " + meta["scope"], verified_ms=round(at.timestamp()*1000),
                window=cadence, monitoring=False, heartbeat_ms=None, last_report_ms=None)


def follow(port, emit):
    """Accept a session only after Doctor independently observes an advancing log."""
    who = controller.owner(port)
    if not who or who[0] != "LAB3 bench bridge":
        return
    identity, caps, verified = controller.live(port)
    if identity != "LAB3" or controller.owner(port) != who:
        return
    fd = controller.active_log(who[2])
    if fd is None:
        return
    original = fd.stat()
    port_path = os.path.realpath(port)
    session = {k: verified[k] for k in ("digest", "boot", "attempt")}
    report = None
    previous_count = 0
    previous_stamp = 0
    try:
        while True:
            # The observer follows the harness's descriptor only while the same
            # bridge process and its parent are alive. A reused FD ends the session.
            proc = Path("/proc", str(who[1]), "stat").read_text().rsplit(")", 1)[1].split()
            if proc[0] == "Z" or (int(proc[1]), int(proc[19])) != (who[2], who[3]):
                break
            handles_port = False
            for handle in Path(f"/proc/{who[1]}/fd").iterdir():
                try:
                    if os.readlink(handle) == port_path:
                        handles_port = True
                        break
                except FileNotFoundError:
                    continue
            if not handles_port:
                break
            before = fd.stat()
            if not os.path.samestat(before, original):
                break
            data = controller.regular_bytes(fd)
            after = fd.stat()
            if os.path.samestat(before, after) and before.st_mtime_ns == after.st_mtime_ns and len(data) == after.st_size:
                current, cadence = window(data)
                count = current["samples"]
                if any(current[k] != session[k] for k in session) or count < max(previous_count, verified["samples"]):
                    break
                now = time.time_ns() // 1_000_000
                if count > previous_count:
                    # The bridge flushes each SAMPLE line. Timestamp when the
                    # harness wrote it; unrelated output cannot refresh its age.
                    if not data.rstrip().split(b"\n")[-1].startswith(b"SAMPLE "):
                        break
                    previous_stamp = after.st_mtime_ns // 1_000_000
                    previous_count = count
                last = previous_stamp
                if last > now:
                    break
                report = dict(firmware=identity, capabilities=caps, session=session,
                              verified_ms=last, source="live bridge", window=cadence,
                              monitoring=True, heartbeat_ms=now, last_report_ms=last)
                emit(report)
            time.sleep(0.1)
    finally:
        if report:
            emit(dict(report, monitoring=False, heartbeat_ms=None, last_report_ms=None))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--robot-id", required=True)
    parser.add_argument("--output-dir", required=True, type=Path)
    parser.add_argument("--mcu", help="MCU model from this robot's commissioning record")
    parser.add_argument("--port", default="/dev/myserial")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--doctor-report", type=Path)
    mode.add_argument("--watch", action="store_true")
    parser.add_argument("--bridge-log", type=Path, help="matching archived session for interval statistics")
    args = parser.parse_args()
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}", args.robot_id):
        parser.error("invalid robot ID")
    if args.mcu and len(args.mcu) > 100:
        parser.error("MCU model exceeds 100 characters")
    if args.bridge_log and not args.doctor_report:
        parser.error("--bridge-log requires --doctor-report")
    args.output_dir.mkdir(parents=True, exist_ok=True)
    path = args.output_dir / (args.robot_id + ".json")
    with (args.output_dir / (args.robot_id + ".lock")).open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        previous = json.loads(path.read_text()) if path.exists() else {}
        mcu = args.mcu or previous.get("mcu")
        def emit(report):
            try:
                publish(path, dict(report, version=1, robot_id=args.robot_id, mcu=mcu))
            except OSError as exc:
                raise SystemExit(f"Cannot publish controller observation: {exc}") from exc
        if args.doctor_report:
            report = recorded(args.doctor_report, args.bridge_log)
            if previous.get("source") in ("live bridge", "Doctor: live") and report["source"] == "Doctor: saved capture":
                raise ValueError("A saved capture cannot replace an identity verified live")
            if previous.get("verified_ms", 0) > report["verified_ms"]:
                raise ValueError("An identity with a newer observation already exists")
            emit(report)
            return
        while True:
            try:
                follow(args.port, emit)
            except (OSError, ValueError, RuntimeError):
                # A closed log, partial line or disappearing process can end any capture.
                pass
            time.sleep(0.5)


if __name__ == "__main__":
    main()
