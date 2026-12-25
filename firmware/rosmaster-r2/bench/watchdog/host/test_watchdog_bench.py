"""Run the linked watchdog bench image on the emulated Cortex-M3, including its resets.

Needs `pip install unicorn` and R2_WATCHDOG_IMAGE=path/to/snapper_bench_watchdog.bin.
The emulated watchdog takes a fixed 250 ms, so this shows that the image and the tool
work together. Only the board can show that its watchdog does.
"""
import contextlib
import hashlib
import io
import os
import pathlib
import struct
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / "drive/host"))
import drive_bench as tool  # noqa: E402
import watchdog_bench as bench  # noqa: E402
from test_drive_bench import GPIOB, GPIOC, KEY, STEP, TIM1, TIM8, Emulator, Port, Uc, arm  # noqa: E402

IMAGE = os.environ.get("R2_WATCHDOG_IMAGE")


class ResettingEmulator(Emulator):
    """Adds the watchdog reset, and time that keeps running across it."""

    def __init__(self, image, works=True, timeout=0.25):
        super().__init__(image)
        self.image, self.works, self.timeout = image, works, timeout
        self.seconds = self.fed_at = 0.0
        self.resets, self.pins_moved = 0, False

    def reset(self):
        fresh = Emulator(self.image)
        keep = {"cpu", "incoming", "outgoing", "image", "works", "timeout", "seconds", "fed_at",
                "resets", "pins_moved", "clock"}
        for name, value in vars(fresh).items():
            if name not in keep:
                setattr(self, name, value)
        self.incoming.clear()
        self.fed = self.next_rx = self.next_tx = self.next_tick = self.clock
        self.regs[0x40021024] = 1 << 29  # the watchdog did it
        self.cpu.reg_write(arm.UC_ARM_REG_PRIMASK, 0)
        self.cpu.reg_write(arm.UC_ARM_REG_SP, struct.unpack("<I", self.image[:4])[0])
        self.resets += 1

    def advance(self, instructions):
        end = self.clock + instructions
        while self.clock < end:
            watching, fed, mhz = self.watchdog, self.fed, self.mhz
            if not self.regs.get(0x4001380C, 0) & 0x2000:
                self.incoming.clear()  # a port that is off receives nothing
            self.watchdog = False  # the parent would only assert
            before = self.clock
            super().advance(STEP)
            self.seconds += (self.clock - before) / mhz / 1e6
            started = self.watchdog
            self.watchdog = watching or started
            if self.fed != fed:
                self.fed_at = self.seconds
            regs = self.regs
            self.pins_moved |= bool(self.duties() != (0, 0, 0, 0) or self.pulses or
                                    regs.get(GPIOC + 0x0C, 0) & 0x3CF or regs.get(GPIOB + 0x0C, 0) & 3 or
                                    regs.get(TIM1 + 0x44, 0) or regs.get(TIM8 + 0x44, 0))
            if self.watchdog and self.works and self.seconds - self.fed_at > self.timeout:
                self.reset()


@unittest.skipUnless(Uc and IMAGE, "needs unicorn and R2_WATCHDOG_IMAGE")
class WatchdogImage(unittest.TestCase):
    def start(self, **options):
        image = pathlib.Path(IMAGE).read_bytes()
        self.emulator = ResettingEmulator(image, **options)
        self.real, tool.time = tool.time, self
        self.addCleanup(setattr, tool, "time", self.real)
        self.board = tool.Board(Port(self.emulator), KEY, hashlib.sha256(image).digest())
        self.emulator.advance(400_000 * 8)

    def tearDown(self):
        self.assertFalse(self.emulator.pins_moved, "no motor or servo output was ever on")

    def monotonic(self):
        return self.emulator.seconds

    def measure(self, tries):
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            return bench.measure(self.board, tries), output.getvalue()

    def test_hangs_and_comes_back_with_the_next_boot(self):
        self.start()
        result, text = self.measure(2)
        self.assertEqual(result, 0, text)
        self.assertEqual(self.emulator.resets, 2)
        self.assertIn("boot 4 -> 5", text)
        self.assertIn("boot 5 -> 6", text)

    def test_runs_without_a_reset_until_told(self):
        self.start()
        bench.connect(self.board)
        for wire in self.board.frames(1.0):
            got = bench.report(self.board, wire)
            self.assertTrue(got is None or not got[0])
        self.assertEqual(self.emulator.resets, 0)

    def test_a_watchdog_that_does_not_work_fails(self):
        self.start(works=False)
        with self.assertRaisesRegex(tool.BenchError, "FAILED: no answer within 5 s"):
            self.measure(1)

    def test_a_slow_watchdog_fails(self):
        self.start(timeout=0.8)
        result, text = self.measure(1)
        self.assertEqual(result, 1)
        self.assertIn("expected 0.15 to 0.45", text)

    def test_only_the_exact_command_under_the_session_key_hangs(self):
        self.start()
        bench.connect(self.board)
        good = b"BWD1HANG"
        for key, sequence, payload, kind in (
                (KEY, 3, good, tool.DIAGNOSTICS), (self.board.down, 3, good, tool.DIAGNOSTICS),
                (self.board.up, 2, good, tool.DIAGNOSTICS), (self.board.up, 3, good + b"\0", tool.DIAGNOSTICS),
                (self.board.up, 4, good[:-1], tool.DIAGNOSTICS), (self.board.up, 5, good, tool.MOTION),
                (self.board.up, 6, b"BPR1" + struct.pack("<BBhHH", 1, 0, 100, 200, 0), tool.MOTION)):
            self.board.port.write(tool.pack(kind, sequence, payload, key))
            for wire in self.board.frames(0.1):
                got = bench.report(self.board, wire)
                self.assertFalse(got and got[2], "nothing was accepted")
        for _ in self.board.frames(0.5):
            pass
        self.assertEqual(self.emulator.resets, 0)


if __name__ == "__main__":
    unittest.main()
