"""Exercise the real diagnostic callback without a ROS graph."""

from pathlib import Path
import runpy
import unittest
from types import SimpleNamespace
from unittest.mock import MagicMock, patch


def load_monitor():
    path = Path(__file__).resolve().parents[1] / "kirra_safety" / "sensor_monitor.py"
    modules = {
        name: MagicMock() for name in (
            "rclpy", "rclpy.qos", "sensor_msgs.msg", "nav_msgs.msg",
            "diagnostic_msgs.msg", "std_msgs.msg",
        )
    }
    modules["rclpy.node"] = SimpleNamespace(Node=object)
    with patch.dict("sys.modules", modules):
        return runpy.run_path(str(path))


class SensorDiagnosticsTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.module = load_monitor()

    def setUp(self):
        self.monitor = object.__new__(self.module["SensorMonitor"])
        self.lidar = self.module["SensorState"]("scanner", "lidar")
        self.camera = self.module["SensorState"]("rgb", "camera")
        self.monitor._states = {"scanner": self.lidar, "rgb": self.camera}

    def report(self, *entries):
        statuses = [SimpleNamespace(name=name, level=level) for name, level in entries]
        self.monitor._on_diagnostics(SimpleNamespace(status=statuses))

    def test_humble_bytes_and_integer_severities(self):
        for code in range(4):
            for level in (bytes([code]), bytearray([code]), code):
                with self.subTest(level=level):
                    self.lidar.hardware_fault = False
                    self.report(("LIDAR status", level))
                    self.assertEqual(self.lidar.hardware_fault, code >= 2)
                    self.assertFalse(self.camera.hardware_fault)

    def test_malformed_level_faults_only_matching_sensor(self):
        for level in (None, True, b"", b"00", -1, 255, "0"):
            with self.subTest(level=level):
                self.lidar.hardware_fault = False
                self.report(("scanner", level))
                self.assertTrue(self.lidar.hardware_fault)
                self.assertFalse(self.camera.hardware_fault)

    def test_batch_continues_and_ok_does_not_clear_a_latched_fault(self):
        self.report(("unrelated", b"\x02"), ("scanner", b"\x01"))
        self.assertFalse(self.lidar.hardware_fault)
        self.assertFalse(self.camera.hardware_fault)
        self.report(("scanner", b""), ("rgb", b"\x03"))
        self.report(("scanner", b"\x00"), ("rgb", 0))
        self.assertTrue(self.lidar.hardware_fault)
        self.assertTrue(self.camera.hardware_fault)
