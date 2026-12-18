"""Host-only regression tests. All bench inputs here are synthetic."""
import csv
import json
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

import evidence_bundle
import ftti_drill as drill


def capture():
    events = [dict(stage=stage, source=source, ns=ms * drill.MS,
                   run_id="fixture", clock="monotonic_ns", fault="release_loss")
              for stage, source, ms in zip(drill.STAGES, drill.SOURCES, [1, 10, 210, 310, 410])]
    events[0]["speed_mm_s"] = 150
    events[3].update(linear_mm_s=0, angular_mrad_s=0)
    events[4]["speed_mm_s"] = 0
    return events


class TimingTest(unittest.TestCase):
    def test_release_loss(self):
        consumer = Mock()
        consumer.on_frame_v3.return_value = SimpleNamespace(write=1, linear=0.15, angular=0)
        consumer.on_tick.side_effect = [
            SimpleNamespace(write=0), SimpleNamespace(write=1, linear=0.05, angular=0),
            SimpleNamespace(write=1, linear=0, angular=0)]
        times = iter(i * drill.MS for i in (0, 100, 101, 102, 200, 201, 202, 300, 301, 302))
        stamps, writes = drill.inject(consumer, bytes(280), times.__next__, lambda _: None)
        self.assertEqual(stamps, [100000000, 202000000, 302000000])
        self.assertEqual(len(writes), 2)
        consumer.on_frame_v3.assert_called_once()
        self.assertEqual(drill.evaluate(stamps, 500 * drill.MS, None)[0], "INCONCLUSIVE")

    def test_oversleep_counts_from_first_missed_boundary(self):
        consumer = Mock()
        consumer.on_frame_v3.return_value = SimpleNamespace(write=1, linear=0.15, angular=0)
        consumer.on_tick.return_value = SimpleNamespace(write=1, linear=0, angular=0)
        times = iter(i * drill.MS for i in (0, 0, 450, 452))
        stamps, _ = drill.inject(consumer, bytes(280), times.__next__, lambda _: None)
        consumer.on_tick.assert_called_once_with(10_450)
        self.assertEqual(stamps[2] - stamps[0], 352 * drill.MS)

    def test_no_positive_control(self):
        consumer = Mock()
        consumer.on_frame_v3.return_value = SimpleNamespace(write=0)
        with self.assertRaises(RuntimeError):
            drill.inject(consumer, bytes(280))

    def test_deadline_and_uncertainty(self):
        times = drill.bench(capture(), "fixture")
        for limit, error, result in [(400, 0, "PASS"), (399, 0, "FAIL"),
                                     (400, 1, "INCONCLUSIVE"), (401, 1, "PASS")]:
            self.assertEqual(drill.evaluate(times, limit * drill.MS, error * drill.MS)[0],
                             result)
        for length in range(5):
            stamps = drill.bench(capture()[:length], "fixture")
            self.assertEqual(drill.evaluate(stamps, 500 * drill.MS, 0)[0], "INCONCLUSIVE")

    def test_bad_witnesses(self):
        for index, change in [(0, dict(speed_mm_s=0)), (1, dict(run_id="other")),
                              (2, dict(clock="wall")), (2, dict(ns=True)),
                              (3, dict(linear_mm_s=1)), (4, dict(source="consumer")),
                              (4, dict(ns=0)), (4, dict(speed_mm_s=2))]:
            events = capture()
            events[index].update(change)
            with self.subTest(change=change), self.assertRaises(ValueError):
                drill.bench(events, "fixture")
        with self.assertRaises(ValueError):
            drill.bench(capture() * 2, "fixture")

    def test_bundle_and_tamper(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "bench.jsonl"
            source.write_text("".join(json.dumps(row) + "\n" for row in capture()))
            out = root / "run.csv"
            args = ["--capture", str(source), "--run-id", "fixture", "--deadline-ms", "400",
                    "--uncertainty-ns", "0", "--out", str(out)]
            self.assertEqual(drill.main(args), 0)
            with out.open() as stream:
                row = next(csv.DictReader(stream))
            self.assertEqual(row["t03_ns"], "400000000")
            self.assertEqual(row["t23_ns"], "100000000")
            self.assertEqual(evidence_bundle.main(["--timing", str(out), "--out",
                                                   str(root / "bundle")]), 0)
            sidecar = Path(str(out) + ".meta.json")
            original = json.loads(sidecar.read_text())
            for key, value in [("deadline_ms", 399), ("fault", None), ("uncertainty_ns", -1),
                               ("events", capture()[:-1]), ("run_id", "other")]:
                with self.subTest(key=key):
                    sidecar.write_text(json.dumps({**original, key: value}))
                    self.assertEqual(evidence_bundle.main(["--timing", str(out), "--out",
                                                           str(root / key)]), 1)
            sidecar.write_text(json.dumps(original))
            out.write_text("tampered")
            self.assertEqual(evidence_bundle.main(["--timing", str(out), "--out",
                                                   str(root / "bad")]), 1)

    def test_host_never_passes_physical_gate(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(drill, "host",
                                                               return_value=([1, 2, 3], [])):
            path = Path(tmp) / "host.csv"
            self.assertEqual(drill.main(["--host", "--deadline-ms", "500", "--out", str(path)]), 0)
            meta = json.loads(Path(str(path) + ".meta.json").read_text())
            self.assertFalse(meta["valid"])
            self.assertEqual(meta["result"], "INCONCLUSIVE")


if __name__ == "__main__":
    unittest.main()
