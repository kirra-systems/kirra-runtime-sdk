#!/usr/bin/env python3
"""Report a Snapper motor board to Live Fleet. Sends no motion commands.

    python3 robot/snapper_monitor.py --robot-id r2-bench --output-dir DIR \\
        --sha256 DIGEST --provision FILE --mcu STM32F103

This process holds the motor port, so stop kirra-consumer.service first. The
board proves its identity with its own key and names the image it runs; an image
other than DIGEST is refused. Reports come from the board's authenticated
telemetry: firmware version, battery voltage, motion sensor and wheel counts, and
from the driving firmware also its safety state, faults and speed.
"""
import argparse
from collections import deque
import fcntl
import json
from pathlib import Path
import re
import signal
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "firmware/rosmaster-r2/bench/drive/host"))
import drive_bench as bench  # noqa: E402
from report_file import publish  # noqa: E402

SILENT_S = 1.0
PUBLISH_S = 0.1


class Observation:
    """Turns authenticated telemetry into the Live Fleet report."""

    def __init__(self, board, session):
        self.session = dict(digest=board.digest.hex(), boot=session[0], attempt=session[1])
        self.version = board.version
        self.arrivals = deque(maxlen=100)
        self.latest = None

    def add(self, telemetry, at):
        self.arrivals.append(at)
        self.latest = telemetry

    def report(self, now_ms, last_ms, live=True):
        capabilities = ["authenticated identity", "authenticated wheel encoder reports"]
        if self.latest["battery_v"] is not None:
            capabilities.append("battery voltage")
        if self.latest["imu"] == "running":
            capabilities.append("motion sensor")
        readings = dict(battery_v=self.latest["battery_v"], imu=self.latest["imu"], stop_key=self.latest["stop_key"])
        if "state" in self.latest:
            capabilities.append("safety state and faults")
            readings.update({k: self.latest[k] for k in ("state", "faults", "actuation_locked", "speed_mps")})
        times = list(self.arrivals)
        gaps = [1000 * (b - a) for a, b in zip(times, times[1:])]
        window = dict(reports=len(times), mean_ms=sum(gaps) / len(gaps), max_ms=max(gaps)) if gaps else None
        return dict(firmware="Snapper", firmware_version=self.version, session=self.session,
                    capabilities=capabilities, source="live bridge", verified_ms=last_ms, window=window,
                    readings=readings,
                    monitoring=live, heartbeat_ms=now_ms if live else None,
                    last_report_ms=last_ms if live else None)


def watch(board, emit):
    """Publish until the board goes silent. Always ends by clearing live health."""
    seen = Observation(board, board.connect())
    print(f"Connected: Snapper {seen.version}, boot {seen.session['boot']}", flush=True)
    published = -PUBLISH_S
    last_ms = None
    heard = time.monotonic()
    try:
        while time.monotonic() - heard < SILENT_S:
            for wire in board.frames(0.05):
                telemetry = board.telemetry(wire)
                if telemetry:
                    heard = time.monotonic()
                    last_ms = time.time_ns() // 1_000_000
                    seen.add(telemetry, heard)
            if last_ms and time.monotonic() - published >= PUBLISH_S:
                published = time.monotonic()
                emit(seen.report(time.time_ns() // 1_000_000, last_ms))
    finally:
        if last_ms:
            emit(seen.report(None, last_ms, live=False))
    print("Board went silent", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--robot-id", required=True)
    parser.add_argument("--output-dir", required=True, type=Path)
    parser.add_argument("--sha256", required=True, help="SHA-256 of the image you flashed")
    parser.add_argument("--provision", required=True, help="this board's provision record")
    parser.add_argument("--mcu", help="MCU model from this robot's commissioning record")
    parser.add_argument("--port", default="/dev/myserial")
    args = parser.parse_args()
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}", args.robot_id):
        parser.error("invalid robot ID")
    if args.mcu and len(args.mcu) > 100:
        parser.error("MCU model exceeds 100 characters")
    if not re.fullmatch(r"[0-9a-f]{64}", args.sha256):
        parser.error("--sha256 must be 64 lowercase hex digits")
    bench.require_consumer_stopped()
    key = bench.load_key(args.provision)
    args.output_dir.mkdir(parents=True, exist_ok=True)
    path = args.output_dir / (args.robot_id + ".json")
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    with (args.output_dir / (args.robot_id + ".lock")).open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        previous = json.loads(path.read_text()) if path.exists() else {}
        mcu = args.mcu or previous.get("mcu")
        port = bench.SerialPort(args.port)
        try:
            while True:
                try:
                    watch(bench.Board(port, key, bytes.fromhex(args.sha256)),
                          lambda r: publish(path, dict(r, version=1, robot_id=args.robot_id, mcu=mcu)))
                except bench.BenchError as error:
                    print(f"Not connected: {error}", flush=True)
                time.sleep(2)
        finally:
            port.close()


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        pass
    except (bench.BenchError, OSError, ValueError) as error:
        sys.exit(f"STOP: {error}")
