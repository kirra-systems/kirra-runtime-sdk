"""Run the linked snapper_firmware image on the bench tests' emulated Cortex-M3.

Needs `pip install unicorn` and R2_SNAPPER_IMAGE=path/to/snapper_firmware.bin.
"""
import hashlib
import os
import pathlib
import struct
import sys
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "bench/drive/host"))
import drive_bench as tool  # noqa: E402
from test_drive_bench import KEY, Emulator, GPIOB, GPIOC, Port, TIM1, TIM8, Uc  # noqa: E402

IMAGE = os.environ.get("R2_SNAPPER_IMAGE")
FAULTED, REPLAY, STALE = 7, 3, 2


@unittest.skipUnless(Uc and IMAGE, "needs unicorn and R2_SNAPPER_IMAGE")
class SnapperImage(unittest.TestCase):
    def setUp(self):
        image = pathlib.Path(IMAGE).read_bytes()
        self.emulator = Emulator(image)
        self.real, tool.time = tool.time, self
        self.board = tool.Board(Port(self.emulator), KEY, hashlib.sha256(image).digest())

    def tearDown(self):
        """Whatever the test did, no motor or servo pin was ever handed over."""
        tool.time = self.real
        regs = self.emulator.regs
        self.assertEqual(self.emulator.drive_log, {(0, 0, 0, 0)})
        self.assertEqual(self.emulator.pulses, [])
        self.assertEqual((regs[GPIOC] >> 24, regs[GPIOB] & 0xFF), (0x22, 0x22))
        self.assertEqual((regs[GPIOC + 0x0C] & 0xCF, regs[GPIOB + 0x0C] & 3), (0, 0))
        self.assertEqual((regs[TIM1 + 0x44], regs[TIM8 + 0x44]), (0, 0))

    def monotonic(self):
        return self.emulator.clock / self.emulator.mhz / 1_000_000

    def connect(self):
        self.emulator.advance(400_000 * 8)  # the core speeds up on the way
        return self.board.connect()

    def report(self, seconds=0.25):
        self.board.watch(seconds)
        return self.board.latest

    def send(self, kind, sequence, payload=b""):
        """The acknowledged result of one command."""
        body = struct.pack("<HBBBBHIQ", 0x3252, 1, 0, kind, tool.AUTH, len(payload) + 16, sequence, 0) + payload
        body += tool.mac(self.board.up, body)[:16]
        self.board.port.write(tool.cobs_encode(body + struct.pack("<I", tool.crc32c(body))) + b"\0")
        for wire in self.board.frames(0.1):
            got = tool.unpack(wire, self.board.down)
            if got and got[0] == tool.ACK and struct.unpack("<I", got[2][4:8])[0] == sequence:
                return struct.unpack("<H", got[2][16:18])[0]
        return None

    def test_connects_and_reports(self):
        self.assertEqual(self.connect(), (4, 1))
        self.assertFalse(self.board.bench)
        report = self.report()
        self.assertEqual(report["state"], "fault_latched")
        self.assertEqual(report["faults"], ["configuration_invalid"])
        self.assertTrue(report["actuation_locked"])
        self.assertAlmostEqual(report["battery_v"], 3400 * 3.3 / 4096 * 4.03, delta=0.002)
        self.assertIsNone(report["speed_mps"])

    def test_reconnecting_does_not_miss_a_deadline(self):
        for attempt in range(1, 4):
            self.assertEqual(self.connect(), (4, attempt))
            self.assertEqual(self.report()["faults"], ["configuration_invalid"])

    def test_refuses_to_arm(self):
        self.connect()
        self.assertEqual(self.send(18, 3), FAULTED)
        self.assertEqual(self.send(18, 3), REPLAY)
        self.emulator.advance(1_100_000 * 64)
        self.assertEqual(self.send(18, 4), STALE)  # stamped at board time zero
        self.assertEqual(self.report()["faults"], ["configuration_invalid"])

    def test_sensor_faults_are_reported(self):
        self.connect()
        self.emulator.adc = 2900
        # The board acts on a 0.3 s average.
        self.assertIn("battery_undervoltage", self.report(0.6)["faults"])
        self.emulator.key_down = True
        self.emulator.advance(30_000 * 64)
        self.emulator.key_down = False
        report = self.report()
        self.assertTrue(report["stop_key"])
        self.assertIn("emergency_stop", report["faults"])

    def test_missing_motion_sensor(self):
        self.emulator.imu[0, 0] = 0
        self.connect()
        report = self.report(0.8)
        self.assertEqual(report["imu"], "unknown")
        self.assertIn("imu_invalid", report["faults"])

    def test_unprovisioned_board_stays_silent(self):
        self.emulator.cpu.mem_write(0x0803F000, b"\xff" * 72)
        with self.assertRaisesRegex(tool.BenchError, "no answer"):
            self.connect()


if __name__ == "__main__":
    unittest.main()
