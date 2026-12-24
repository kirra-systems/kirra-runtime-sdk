"""What a Snapper board measures, for the planner and Live Fleet.

`kirra_motor_consumer.py` holds the only connection to the board while it drives,
so it passes the board's reports on. Reports are the dicts `R2cpLink.board_report()`
returns. Nothing here can reach the motors.
"""
from collections import deque
import fcntl
import json
import math
from pathlib import Path
import queue
import re
import sys
import threading
import time

from r2_drive import _wrap_angle, odom_step, odom_zero
from report_file import publish

SILENT_MS = 1000


class BoardOdometry:
    """Dead reckoning from wheel counts and the steering angle the board requests.

    The board stamps its own clock on each report, so speed does not depend on when
    this process got around to reading it.
    """

    def __init__(self, m_per_tick, wheelbase_m):
        for name, value in (("m_per_tick", m_per_tick), ("wheelbase_m", wheelbase_m)):
            if not (math.isfinite(value) and value > 0.0):
                raise ValueError(f"{name} must be above 0")
        self.m_per_tick, self.wheelbase_m = m_per_tick, wheelbase_m
        self.state = odom_zero()
        self.time_us = None

    def update(self, report):
        """(pose, speed in m/s, turn rate in rad/s) for a new report, else None."""
        if not report or report["steering_rad"] is None or report["time_us"] == self.time_us:
            return None
        before, last_us = self.state.pose, self.time_us
        self.state = odom_step(self.state, *report["counts"], report["steering_rad"],
                               self.m_per_tick, self.wheelbase_m)
        self.time_us = report["time_us"]
        if last_us is None or self.time_us < last_us:
            return self.state.pose, 0.0, 0.0
        seconds = (self.time_us - last_us) / 1e6
        pose = self.state.pose
        travel = ((pose.x_m - before.x_m) * math.cos(before.yaw_rad)
                  + (pose.y_m - before.y_m) * math.sin(before.yaw_rad))
        return pose, travel / seconds, _wrap_angle(pose.yaw_rad - before.yaw_rad) / seconds


class Observation:
    """Turns authenticated telemetry into the Live Fleet report."""

    def __init__(self, version, digest, boot, attempt):
        self.session = dict(digest=digest, boot=boot, attempt=attempt)
        self.version = version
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


class FleetReporter:
    """Writes the board's reports where the Live Fleet console reads them.

    A thread does the writing, and a report it has no time for is dropped, so a slow
    disk can never hold up the process that drives the robot.
    """

    def __init__(self, folder, robot_id, version, digest):
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}", robot_id):
            raise ValueError("invalid robot ID")
        folder = Path(folder)
        folder.mkdir(parents=True, exist_ok=True)
        self.path = folder / (robot_id + ".json")
        self.lock = (folder / (robot_id + ".lock")).open("a")
        try:
            fcntl.flock(self.lock, fcntl.LOCK_EX | fcntl.LOCK_NB)  # one reporter per robot
            previous = json.loads(self.path.read_text()) if self.path.exists() else {}
        except BaseException:
            self.lock.close()
            raise
        self.fixed = dict(version=1, robot_id=robot_id, mcu=previous.get("mcu"))
        self.version, self.digest = version, digest
        self.seen = self.time_us = self.last_ms = None
        self.live = False
        self.waiting = queue.Queue(maxsize=1)
        self.writer = threading.Thread(target=self._write, daemon=True)
        self.writer.start()

    def update(self, report):
        """Take in the board's latest report. Never waits."""
        if not report or report["age_ms"] >= SILENT_MS:
            self._silent()
        elif report["time_us"] != self.time_us:
            self.time_us = report["time_us"]
            if self.seen is None:
                self.seen = Observation(self.version, self.digest, report["boot"], report["attempt"])
            now_ms = time.time_ns() // 1_000_000
            self.last_ms = now_ms - report["age_ms"]
            self.seen.add(dict(report, imu="unknown" if "imu_invalid" in report["faults"] else "running",
                               stop_key="emergency_stop" in report["faults"]),
                          time.monotonic() - report["age_ms"] / 1000)
            self.live = True
            self._offer(self.seen.report(now_ms, self.last_ms))

    def close(self):
        """Clear live health and stop. Waits for a short time at most."""
        self._silent()
        try:
            self.waiting.put(None, timeout=0.5)
        except queue.Full:
            return
        self.writer.join(0.5)

    def _silent(self):
        if self.live:
            # Offered until it fits, so a stopped board never stays shown as live.
            self.live = not self._offer(self.seen.report(None, self.last_ms, live=False))

    def _offer(self, row):
        try:
            self.waiting.put_nowait(dict(row, **self.fixed))
            return True
        except queue.Full:
            return False

    def _write(self):
        failed = False
        while (row := self.waiting.get()) is not None:
            try:
                publish(self.path, row)
                failed = False
            except (OSError, ValueError) as error:
                if not failed:
                    print(f"Live Fleet report not written: {error}", file=sys.stderr)
                failed = True
        self.lock.close()
