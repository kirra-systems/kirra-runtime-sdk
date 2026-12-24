#!/usr/bin/env python3
"""The Jetson's Python side against the real firmware code on a pty.

    cargo build -p kirra-consumer-ffi
    cargo test -p kirra-r2cp --test secure_board   # also builds the simulated board
    python3 robot/snapper_link_test.py

It drives through `kirra_r2cp.py`, passes reports on through `snapper_feed.py`, runs
the whole motor consumer on a stand-in for ROS, and reports through
`snapper_monitor.py`, all against firmware/rosmaster-r2/simulation/snapper_board.cpp. Paths can be set with
KIRRA_CONSUMER_LIB and R2_SNAPPER_BOARD.
"""
import ctypes
import hashlib
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import types
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "robot"))
import kirra_motor_consumer  # noqa: E402
import kirra_r2cp  # noqa: E402
import snapper_feed  # noqa: E402
import snapper_monitor  # noqa: E402

LIBRARY = os.environ.get("KIRRA_CONSUMER_LIB", ROOT / "target/debug/libkirra_consumer_ffi.so")
SIMULATOR = os.environ.get("R2_SNAPPER_BOARD", ROOT / "target/tmp/snapper_board")
KEY, IMAGE = bytes([0x41] * 32), "52" * 32
GOVERNOR = "58" + "66" * 31  # any valid Ed25519 key; no release is signed here
# calibrated_platform() of the simulated board.
M_PER_TICK, WHEELBASE_M = 2 * math.pi * 0.05 / 1000, 0.25
SUMMARIZE = """import { summarize } from './console/lib/controllers/status.mjs'
const row = JSON.parse(process.argv[1])
console.log(JSON.stringify(summarize(row, row.robot_id, row.heartbeat_ms ?? row.verified_ms)))"""


class Message:
    """A ROS message whose fields appear when used."""

    def __getattr__(self, name):
        if name.startswith("__"):
            raise AttributeError(name)
        value = [0.0] * 36 if name.endswith("covariance") else Message()
        setattr(self, name, value)
        return value


class RosStandIn:
    """Just enough rclpy to run the consumer's timers for a while."""

    def __init__(self, seconds):
        self.seconds, self.timers, self.sent, self.running = seconds, [], {}, True

    def create_node(self, _name):
        node = Message()
        log = types.SimpleNamespace(info=lambda *_: None, warn=lambda *_: None,
                                    error=lambda text: self.sent.setdefault("errors", []).append(text))
        node.get_logger = lambda: log
        node.get_clock = lambda: types.SimpleNamespace(
            now=lambda: types.SimpleNamespace(to_msg=lambda: time.monotonic()))
        node.create_subscription = lambda *_: None
        node.create_publisher = lambda _kind, topic, _qos: types.SimpleNamespace(
            publish=self.sent.setdefault(topic, []).append)
        node.create_timer = lambda period, call: self.timers.append([0.0, period, call])
        node.destroy_node = lambda: None
        return node

    def spin(self, _node):
        end = time.monotonic() + self.seconds
        while (now := time.monotonic()) < end:
            for timer in self.timers:
                if now >= timer[0]:
                    timer[0] = now + timer[1]
                    timer[2]()
            time.sleep(0.002)

    def modules(self):
        def module(name, **names):
            made = types.ModuleType(name)
            made.__dict__.update(names)
            return made
        return {
            "rclpy": module("rclpy", init=lambda: None, spin=self.spin, ok=lambda: False),
            "rclpy.node": module("rclpy.node", Node=self.create_node),
            "rclpy.executors": module("rclpy.executors", ExternalShutdownException=KeyboardInterrupt),
            "std_msgs": module("std_msgs"), "nav_msgs": module("nav_msgs"), "sensor_msgs": module("sensor_msgs"),
            "std_msgs.msg": module("std_msgs.msg", UInt8MultiArray=Message, UInt64=Message),
            "nav_msgs.msg": module("nav_msgs.msg", Odometry=Message),
            "sensor_msgs.msg": module("sensor_msgs.msg", Imu=Message),
        }


class SnapperLink(unittest.TestCase):
    def setUp(self):
        self.folder = tempfile.TemporaryDirectory()
        self.addCleanup(self.folder.cleanup)
        record = b"KR2KEY01" + KEY
        self.provision = Path(self.folder.name, "provision.bin")
        self.provision.write_bytes(record + hashlib.sha256(record).digest())
        self.lib = kirra_r2cp.bind(ctypes.CDLL(str(LIBRARY)))

    def board(self, *options):
        child = subprocess.Popen([SIMULATOR, KEY.hex(), IMAGE, *options],
                                 stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.addCleanup(child.communicate)
        self.addCleanup(child.kill)
        return child, child.stdout.readline().strip()

    def open(self, device, image=IMAGE):
        return kirra_r2cp.open_secure(self.lib, device, 2000, str(self.provision), image)

    def command(self, link, velocity, curvature=0.0):
        return link.command(velocity, curvature, 0.5, 0.0, 300_000, 1, time.monotonic_ns() // 1000, 500)

    def test_arms_drives_and_stops(self):
        _, device = self.board()
        with self.open(device) as link:
            self.assertTrue(link.peer_info().describe().startswith("mcu_id=SNPR"))
            link.activate(500)
            for _ in range(20):
                self.assertTrue(self.command(link, 0.2).accepted)
                time.sleep(0.02)
            self.assertTrue(self.command(link, 9.0).accepted, "clamped still counts as obeyed")
            report = link.board_report()
            self.assertEqual((report["state"], report["faults"]), ("active", []))
            self.assertTrue(link.send_stop(100_000, 0))
            time.sleep(0.6)
            self.assertEqual(link.board_report()["state"], "standby")
            self.assertFalse(self.command(link, 0.2).accepted)

    def drive(self, link, odometry, curvature, reached):
        """Do what a planner does: go until its own position says it has arrived."""
        link.activate(500)
        poses = []
        until = time.monotonic() + 10
        while not (poses and reached(poses[-1][0])):
            self.assertLess(time.monotonic(), until, "never saw the goal approach")
            self.assertTrue(self.command(link, 0.3, curvature).accepted)
            moved = odometry.update(link.board_report())
            if moved:
                poses.append(moved)
            time.sleep(0.02)
        link.send_stop(100_000, 0)
        for _ in range(20):
            time.sleep(0.05)
            poses.append(odometry.update(link.board_report()) or poses[-1])
        return poses

    def test_position_reaches_the_planner(self):
        _, device = self.board()
        with self.open(device) as link:
            poses = self.drive(link, snapper_feed.BoardOdometry(M_PER_TICK, WHEELBASE_M), 0.0,
                               lambda pose: pose.x_m >= 0.3)
        self.assertEqual((poses[0][0].x_m, poses[0][1]), (0.0, 0.0), "it starts at the origin")
        travelled = [pose.x_m for pose, _, _ in poses]
        self.assertEqual(travelled, sorted(travelled))
        self.assertGreater(max(speed for _, speed, _ in poses), 0.1)
        self.assertLess(travelled[-1], 0.8)
        self.assertLess(poses[-1][1], 0.02, "stopped")

    def test_a_curve_turns_the_position(self):
        _, device = self.board()
        with self.open(device) as link:
            pose, _, _ = self.drive(link, snapper_feed.BoardOdometry(M_PER_TICK, WHEELBASE_M), 1.0,
                                    lambda pose: pose.yaw_rad >= 0.3)[-1]
        # A left curve of 1 m radius: y = 1 - cos(yaw), less what it took to steer in.
        self.assertGreater(pose.y_m, 0.0)
        self.assertAlmostEqual(pose.x_m, math.sin(pose.yaw_rad), delta=0.12)

    def consumer(self, device, seconds, **extra):
        ros = RosStandIn(seconds)
        environment = {
            "KIRRA_DRIVE_MODE": "r2cp", "KIRRA_GOVERNOR_VK_HEX": GOVERNOR, "KIRRA_PROFILE_DIGEST": "ab" * 32,
            "KIRRA_FRESHNESS_WINDOW_MS": "500", "KIRRA_CONTROL_PERIOD_MS": "50", "KIRRA_MISSED_PERIODS": "3",
            "KIRRA_STOP_DECEL_MPS2": "1.0", "KIRRA_DEMO_VX_MAX": "0.3", "KIRRA_DEMO_VZ_MAX": "0.5",
            "KIRRA_MOTOR_PORT": device, "KIRRA_CONSUMER_LIB": str(LIBRARY),
            "KIRRA_R2CP_HANDSHAKE_TIMEOUT_MS": "2000", "KIRRA_R2CP_COMMAND_TIMEOUT_MS": "100",
            "KIRRA_R2CP_PROVISION": str(self.provision), "KIRRA_R2CP_IMAGE_SHA256": IMAGE,
            kirra_motor_consumer.ROOT_ACK_ENV: "1", **extra}
        with patch.dict(os.environ, environment), patch.dict(sys.modules, ros.modules()), \
                patch("serial_exclusivity.startup_verdict", return_value=("ok", "")), \
                patch("kirra_motor_consumer.signal.signal"), patch("sys.stderr"):
            self.assertEqual(kirra_motor_consumer.main(), 0)
        return ros.sent

    def test_the_consumer_passes_reports_on(self):
        _, device = self.board()
        folder = Path(self.folder.name, "live")
        rows = []

        def keep(path, row):
            rows.append(row)
            path.write_text(json.dumps(row))

        with patch.object(snapper_feed, "publish", keep):
            sent = self.consumer(
                device, 1.0, KIRRA_R2_ODOM_ENABLED="1", KIRRA_R2_M_PER_TICK=str(M_PER_TICK),
                KIRRA_R2_WHEELBASE_M=str(WHEELBASE_M), KIRRA_R2_IMU_ENABLED="1",
                KIRRA_CONTROLLER_REPORT_DIR=str(folder), KIRRA_ROBOT_ID="r2-bench")
        self.assertNotIn("errors", sent)
        self.assertGreater(len(sent["/odom"]), 5)
        self.assertEqual(sent["/odom"][-1].header.frame_id, "odom")
        self.assertGreater(len(sent["/imu/data"]), 25)
        self.assertAlmostEqual(sent["/imu/data"][-1].linear_acceleration.z, 9.81, places=3)
        self.assertTrue(rows[-2]["monitoring"])
        self.assertFalse(rows[-1]["monitoring"], "cleared when the consumer stops")
        shown = json.loads(subprocess.run(
            ["node", "--input-type=module", "-e", SUMMARIZE, json.dumps(rows[-2])],
            cwd=ROOT, capture_output=True, text=True, check=True).stdout)
        self.assertEqual((shown["firmware_version"], shown["health"]), ("1.2.3", "Receiving"))
        self.assertEqual(shown["readings"]["battery_v"], 12.0)
        self.assertEqual(shown["readings"]["faults"], [])

    def test_the_consumer_reports_nothing_unless_asked(self):
        _, device = self.board()
        self.assertEqual(set(self.consumer(device, 0.3)), {"/kirra/consumer_epoch"})

    def test_a_board_that_goes_quiet_is_not_shown_as_live(self):
        report = {"age_ms": 5, "time_us": 1, "boot": 7, "attempt": 1, "faults": [], "battery_v": 12.0,
                  "state": "active", "actuation_locked": False, "speed_mps": 0.1}
        folder = Path(self.folder.name, "live")
        reporter = snapper_feed.FleetReporter(folder, "r2-bench", "1.2.3", IMAGE)
        with self.assertRaises(OSError):
            snapper_feed.FleetReporter(folder, "r2-bench", "1.2.3", IMAGE)
        reporter.update(report)
        time.sleep(0.2)
        self.assertTrue(json.loads(reporter.path.read_text())["monitoring"])
        reporter.update(dict(report, age_ms=1500))
        time.sleep(0.2)
        self.assertFalse(json.loads(reporter.path.read_text())["monitoring"])
        reporter.close()

    def test_refusals_carry_the_right_class(self):
        child, device = self.board()
        with self.assertRaises(kirra_r2cp.R2cpError) as refused:
            self.open(device, "53" * 32)
        self.assertTrue(refused.exception.is_protocol)
        self.provision.write_bytes(b"damaged")
        with self.assertRaises(kirra_r2cp.R2cpError) as refused:
            self.open(device)
        self.assertTrue(refused.exception.is_config)
        self.assertNotIn(KEY.hex(), str(refused.exception))

    def test_locked_firmware_explains_itself(self):
        _, device = self.board("--uncalibrated")
        with self.open(device) as link:
            with self.assertRaises(kirra_r2cp.R2cpError):
                link.activate(500)
            report = link.board_report()
            self.assertEqual(report["faults"], ["configuration_invalid"])
            self.assertTrue(report["actuation_locked"])

    def test_monitor_reports_the_driving_firmware(self):
        child, device = self.board("--uncalibrated")
        port = snapper_monitor.bench.SerialPort(device)
        self.addCleanup(port.close)
        rows = []

        def emit(row):
            rows.append(row)
            if len(rows) == 5:
                child.stdin.write("stop\n")
                child.stdin.flush()
            if len(rows) == 12:
                child.kill()

        with patch.object(snapper_monitor, "SILENT_S", 0.5), patch("builtins.print"):
            try:
                snapper_monitor.watch(
                    snapper_monitor.bench.Board(port, KEY, bytes.fromhex(IMAGE)), emit)
            except OSError:
                pass  # a pty whose other end died; a real port just goes silent
        self.assertEqual(rows[0]["firmware_version"], "1.2.3")
        self.assertIn("safety state and faults", rows[0]["capabilities"])
        readings = rows[3]["readings"]
        self.assertEqual((readings["state"], readings["faults"], readings["stop_key"]),
                         ("fault_latched", ["configuration_invalid"], False))
        self.assertTrue(readings["actuation_locked"])
        self.assertTrue(rows[10]["readings"]["stop_key"])
        self.assertFalse(rows[-1]["monitoring"])


if __name__ == "__main__":
    unittest.main()
