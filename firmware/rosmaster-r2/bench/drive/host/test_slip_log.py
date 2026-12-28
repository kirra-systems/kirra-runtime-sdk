"""Tests for slip_log.py. The last class needs unicorn and R2_BENCH_IMAGE."""
import hashlib
import json
import math
import random
import struct
import unittest
from types import SimpleNamespace
from unittest.mock import patch

import drive_bench as tool
import slip_log as slip
import test_drive_bench as emulated


def made_up_run(kind="straight", speed=0.3, radius=math.inf, slip_right=0.0, offset=0.02, seconds=6.0,
                up=(0.0, 0.0, 1.0), drift=0.0):
    """Reports of a hand push. slip_right: share the right wheel's counts read too high."""
    noise, rows, number, now = random.Random(1), [], 7, 100.0
    left = right = was = 0.0
    rest = round(slip.REST_S / 0.05)
    push = round(seconds / 0.05)
    for i in range(2 * rest + push):
        # Half a second to get going and to stop, as a hand does.
        now_speed = speed * max(0.0, min(1.0, (i - rest) / 10, (rest + push - 1 - i) / 10))
        turn = now_speed / radius
        middle, was = (now_speed + was) / 2, now_speed
        left += middle * (1 - slip.TRACK_M / 2 / radius) * 0.05
        right += middle * (1 + slip.TRACK_M / 2 / radius) * 0.05 * (1 + slip_right)
        level = offset + (drift if i >= rest + push else 0.0)
        gyro = [(turn + level) * u + noise.uniform(-0.002, 0.002) for u in up]
        rows.append([now + noise.uniform(0, 0.004), number, round(left / slip.METRES_PER_COUNT),
                     round(right / slip.METRES_PER_COUNT), *gyro, *(9.81 * u for u in up)])
        number, now = number + 1, now + 0.05
    return dict(kind=kind, moving=[rest, rest + push], samples=rows)


class Analysis(unittest.TestCase):
    def test_no_slip_gives_no_mismatch(self):
        for radius in (math.inf, 1.0, -1.0, 0.29, -0.29):
            for up in ((0, 0, 1), (0, 0, -1), (0.6, 0, 0.8)):
                with self.subTest(radius=radius, up=up):
                    result = slip.analyse(made_up_run(radius=radius, up=up))
                    self.assertLess(max(result["windows"]), 0.03)
                    self.assertAlmostEqual(result["offset"], 0.02, delta=0.001)
                    if not math.isinf(radius):
                        self.assertAlmostEqual(result["turn"], result["distance"] / radius, delta=0.02)
                        self.assertAlmostEqual(result["radius"], abs(radius), delta=0.02)

    def test_slip_is_measured(self):
        # The check divides by the slower wheel's travel, so in a tight left turn the
        # right wheel's slip counts about double.
        for radius, factor in ((math.inf, 1.0), (0.29, 1.98), (-0.29, 1.0)):
            for share in (0.05, 0.12):
                result = slip.analyse(made_up_run(radius=radius, slip_right=share))
                self.assertAlmostEqual(result["whole"], factor * share / (1 + factor * share if factor > 1 else 1),
                                       delta=0.02)

    def test_the_offset_matters(self):
        run = made_up_run(speed=0.1, seconds=15, offset=0.05)
        self.assertLess(slip.analyse(run)["whole"], 0.02)
        for row in run["samples"][:run["moving"][0]]:
            row[4:7] = [0.0, 0.0, 0.0]
        with self.assertRaisesRegex(ValueError, "offset changed"):
            slip.analyse(run)

    def test_unusable_runs(self):
        lost = made_up_run()
        del lost["samples"][80:83]
        moved = made_up_run()
        moved["samples"][10][2] += 40
        turning = made_up_run()
        turning["samples"][10][6] += 0.2
        slow = made_up_run()
        for i, row in enumerate(slow["samples"]):
            row[0] = 100 + 0.08 * i
        for run, why in ((lost, "reports were lost"), (moved, "a wheel moved"), (turning, "robot moved"),
                         (slow, "reports came every 80 ms"), (made_up_run(drift=0.03), "offset changed"),
                         (made_up_run(seconds=0.5), "too short")):
            with self.subTest(why=why), self.assertRaisesRegex(ValueError, why):
                slip.analyse(run)

    def test_warnings(self):
        for run, expected in ((made_up_run("tight left", radius=0.3), []),
                              (made_up_run("tight right", radius=-0.3), []),
                              (made_up_run("gentle right", radius=-1.0), []),
                              (made_up_run("tight left", radius=-0.3), ["turned the other way"]),
                              (made_up_run("tight left", radius=1.0), ["not tight"]),
                              (made_up_run("gentle left", radius=0.3), ["not gentle"]),
                              (made_up_run("straight", radius=1.0), ["not straight"])):
            self.assertEqual(slip.warnings(slip.analyse(run)), expected)
        swapped = made_up_run("tight left", radius=0.3)
        for row in swapped["samples"]:
            row[2], row[3] = row[3], row[2]
        self.assertIn("WHEELS AND GYRO TURN OPPOSITE WAYS", slip.warnings(slip.analyse(swapped))[-1])

    def test_report(self):
        lines = []
        runs = [made_up_run(), made_up_run("tight left", radius=0.29, slip_right=0.25),
                made_up_run("tight right", radius=0.29), made_up_run(seconds=0.5)]
        self.assertFalse(slip.report(runs, lines.append))
        text = "\n".join(lines)
        self.assertRegex(text, r"straight +1 +5 .* 0 of 5")
        self.assertRegex(text, r"tight left +1 +\d+ .* (\d+) of \1")
        self.assertRegex(text, r"tight right +0 .*no usable run")
        self.assertIn("NOT USED", text)

    def test_report_fails_when_only_run_turned_the_wrong_way(self):
        lines = []
        self.assertFalse(slip.report([made_up_run("tight right", radius=0.29)], lines.append))
        self.assertIn("[turned the other way]", "\n".join(lines))

    def test_report_averages_middle_windows_for_even_median(self):
        run = made_up_run()
        result = slip.analyse(run)
        result["windows"] = [0.02, 0.18]
        lines = []
        with patch.object(slip, "analyse", return_value=result):
            self.assertTrue(slip.report([run], lines.append))
        self.assertRegex("\n".join(lines), r"(?m)^straight +1 +2 +10\.0% +18\.0% +1 of 2$")


def message(stamp, ranges=(1.0, math.inf, math.nan, 0.0, 2.3456)):
    return SimpleNamespace(header=SimpleNamespace(frame_id="laser", stamp=SimpleNamespace(
        sec=int(stamp), nanosec=round((stamp - int(stamp)) * 1e9))), angle_min=-3.14, angle_increment=0.01,
        time_increment=0.0001, scan_time=0.1, range_min=0.05, range_max=30.0, ranges=ranges)


class Scans(unittest.TestCase):
    """Stamps are on the wall clock, wheel reports on the monotonic one."""

    WALL = 1_766_000_000.0

    def run_with(self, change=lambda scans: None):
        run = made_up_run()
        start, end = run["samples"][0][0], run["samples"][-1][0]
        run["scans"] = [slip.scan_record(message(self.WALL + t), t + 0.11, self.WALL + t + 0.11)
                        for t in (start + 0.1 * i for i in range(int((end - start) / 0.1) + 1))]
        change(run["scans"])
        return run

    def test_scan_times_land_on_the_wheel_clock(self):
        scan = slip.scan_record(message(self.WALL + 50.25), 50.36, self.WALL + 50.36)
        self.assertAlmostEqual(scan["at"], 50.25, places=5)
        self.assertEqual(scan["ranges_mm"], [1000, 0, 0, 0, 2346])
        run = json.loads(json.dumps(self.run_with()))
        self.assertIsNone(slip.lidar_problem(run))

    def test_unusable_scans(self):
        def clock_step(scans):
            for scan in scans[20:]:
                scan["wall"] += 0.05

        def other_clock(scans):
            for scan in scans:
                scan["at"] -= 3.0

        def empty(scans):
            for scan in scans:
                scan["ranges_mm"] = [0] * 5

        for change, why in ((lambda s: s.clear(), "no scans"), (lambda s: s.__delitem__(slice(20, 24)), "no scan for"),
                            (lambda s: s.__delitem__(slice(0, 9)), "no scan for"), (clock_step, "clock was adjusted"),
                            (other_clock, "do not match"), (lambda s: s.insert(5, s[4]), "repeated"),
                            (empty, "empty")):
            self.assertIn(why, slip.lidar_problem(self.run_with(change)))
        self.assertEqual(slip.lidar_problem(made_up_run()), "not recorded")

    def test_a_lidar_problem_does_not_hide_the_wheel_result(self):
        lines = []
        self.assertTrue(slip.report([self.run_with(lambda s: s.clear()), self.run_with()], lines.append))
        self.assertIn("lidar: no scans", lines[0])
        self.assertRegex(lines[1], r"\d+ scans")


class Listener:
    def __init__(self):
        self.sent = []
        self.write = self.sent.append
        self.read = lambda timeout: b""
        self.close = lambda: None


class ListenOnly(unittest.TestCase):
    def test_only_the_handshake_can_be_sent(self):
        inner = Listener()
        port = slip.ListenOnlyPort(inner)
        key = bytes(32)
        hello = tool.pack(tool.HELLO, 1, bytes(28), key)
        pulse = b"BPR1" + struct.pack("<BBhHH", 1, 0, 100, 200, 0)
        for kind in set(range(256)) - {tool.HELLO}:
            with self.assertRaises(tool.BenchError):
                port.write(tool.pack(kind, 3, pulse, key))
        for data in (hello + tool.pack(tool.MOTION, 3, pulse, key), b"", b"\0", b"\x01\0"):
            with self.assertRaises(tool.BenchError):
                port.write(data)
        board = tool.Board(port, key, bytes(32))
        board.up = key
        with self.assertRaises(tool.BenchError):
            board.pulse(1, 100, 200)
        self.assertEqual(inner.sent, [])
        port.write(b"\0" + hello)
        self.assertEqual(inner.sent, [b"\0" + hello])


@unittest.skipUnless(emulated.Uc and emulated.IMAGE, "needs unicorn and R2_BENCH_IMAGE")
class WithTheImage(unittest.TestCase):
    """A push on the emulated board: encoder timers and gyro registers move, motors never do."""

    def setUp(self):
        with open(emulated.IMAGE, "rb") as source:
            image = source.read()
        self.emulator = emulated.Emulator(image)
        self.real, tool.time = tool.time, self
        self.addCleanup(setattr, tool, "time", self.real)
        self.speed = self.turn = self.left = self.right = self.moved_at = 0.0
        inner = emulated.Port(self.emulator)
        inner.read, inner.close = self.read, lambda: None
        self.board = tool.Board(slip.ListenOnlyPort(inner), emulated.KEY, hashlib.sha256(image).digest())

    def monotonic(self):
        return self.emulator.clock / 8_000_000

    def read(self, timeout):
        data = self.emulator.read_bytes(timeout)
        step, self.moved_at = self.monotonic() - self.moved_at, self.monotonic()
        self.left += (self.speed - self.turn * slip.TRACK_M / 2) * step
        self.right += (self.speed + self.turn * slip.TRACK_M / 2) * step
        for register, metres in ((0x40000024, self.left), (0x40000424, self.right)):
            self.emulator.regs[register] = -int(metres / slip.METRES_PER_COUNT) & 0xFFFF
        raw = round((self.turn + 0.03) / (math.radians(1) / 16.4)) & 0xFFFF  # with an offset
        self.emulator.imu[0, 0x37], self.emulator.imu[0, 0x38] = raw >> 8, raw & 0xFF
        return data

    def test_a_tight_left_push(self):
        self.emulator.advance(4_000_000)
        self.board.connect()
        for _ in self.board.frames(0.5):
            pass

        def say(text):
            if "PUSH" in text:
                self.speed, self.turn = 0.3, 0.3 / 0.29
                self.stop_at = self.monotonic() + 4

        def finished():
            if self.monotonic() >= self.stop_at:
                self.speed = self.turn = 0.0
                return True
            return False

        clock = self

        class FakeLidar:
            since = 0.0

            def take(self):
                since, self.since = self.since, clock.monotonic()
                times = [since + 0.1 * i for i in range(1, int((self.since - since) / 0.1) + 1)]
                return [slip.scan_record(message(1e9 + t), t + 0.05, 1e9 + t + 0.05) for t in times]

        run = slip.record_run(self.board, "tight left", say, finished, FakeLidar())
        self.assertIsNone(slip.lidar_problem(run))
        result = slip.analyse(run)
        self.assertEqual(slip.warnings(result), [])
        self.assertAlmostEqual(result["distance"], 1.2, delta=0.05)
        self.assertAlmostEqual(result["radius"], 0.29, delta=0.01)
        self.assertLess(max(result["windows"]), 0.04)
        self.assertAlmostEqual(result["offset"], 0.03, delta=0.002)
        self.assertEqual((self.emulator.drive_log, self.emulator.pulses), ({(0, 0, 0, 0)}, []))


if __name__ == "__main__":
    unittest.main()
