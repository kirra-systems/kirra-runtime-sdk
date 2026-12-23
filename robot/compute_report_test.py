import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import compute_report
from compute_report import identity, metrics

MODEL = "NVIDIA Jetson Orin NX Engineering Reference Developer Kit Super"
LINE = ("RAM 3606/15655MB (lfb 18x4MB) SWAP 0/16384MB CPU [8%@1984] GR3D_FREQ 0% "
        "cpu@54.312C gpu@52.406C tj@54.312C VDD_IN 8720mW/8668mW VDD_SOC 2841mW/2841mW")


class ComputeTest(unittest.TestCase):
    def test_reporting_identity(self):
        boot = "Current version: 36.4.3\nCurrent bootloader slot: A\nActive bootloader slot: B"
        self.assertEqual(identity(MODEL, "# R36 (release), REVISION: 4.3, BOARD: generic", boot, ""),
                         dict(model=MODEL, bootloader="36.4.3", slot="A", l4t="36.4.3", jetpack=None))
        self.assertIsNone(identity(MODEL, "", "", "")["bootloader"])
        with self.assertRaises(ValueError):
            identity("generic PC", "", "", "")

    def test_watch_keeps_original_sample_time_on_read_failure(self):
        with tempfile.TemporaryDirectory() as tmp:
            args = ["compute_report.py", "--robot-id", "r2", "--output-dir", tmp, "--watch"]
            path = Path(tmp, "r2.json")
            snapshots = []

            def observe(_):
                snapshots.append(json.loads(path.read_text()))
                if len(snapshots) == 3:
                    raise KeyboardInterrupt()

            with patch("sys.argv", args), patch.object(compute_report, "text_file", return_value=MODEL), \
                    patch.object(compute_report, "command", return_value=""), \
                    patch.object(compute_report, "sample", side_effect=[{}, metrics(LINE), {}]), \
                    patch.object(compute_report.time, "sleep", side_effect=observe):
                with self.assertRaises(KeyboardInterrupt):
                    compute_report.main()
            self.assertEqual(snapshots[0]["model"], MODEL)
            self.assertIsNone(snapshots[0]["sampled_at_ms"])
            self.assertGreater(snapshots[1]["sampled_at_ms"], 0)
            self.assertEqual(snapshots[1], snapshots[2])

    def test_metrics(self):
        self.assertEqual(metrics(LINE), dict(ram_used_mb=3606, ram_total_mb=15655, gpu_pct=0,
                                            cpu_c=54.312, gpu_c=52.406, power_w=8.72))
        self.assertEqual(metrics("GR3D_FREQ 8%@[306,306]"), {"gpu_pct": 8})
        self.assertEqual(metrics("GPU unavailable"), {})


if __name__ == "__main__":
    unittest.main()
