"""Run the linked snapper_firmware image on the bench tests' emulated Cortex-M3.

Needs `pip install unicorn`, arm-none-eabi-nm and
R2_SNAPPER_IMAGE=path/to/snapper_firmware.bin with the .elf beside it.
"""
import os
import pathlib
import struct
import subprocess
import sys
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "bench/drive/host"))
from test_drive_bench import Emulator, GPIOB, GPIOC, TIM1, TIM8, Uc  # noqa: E402

IMAGE = os.environ.get("R2_SNAPPER_IMAGE")
MS = 8_000
FAULT_LATCHED = 6
STOP, UNDERVOLTAGE, IMU, CONFIGURATION = 1 << 0, 1 << 3, 1 << 10, 1 << 12


@unittest.skipUnless(Uc and IMAGE, "needs unicorn and R2_SNAPPER_IMAGE")
class SnapperImage(unittest.TestCase):
    def setUp(self):
        image = pathlib.Path(IMAGE)
        symbols = subprocess.check_output(
            ["arm-none-eabi-nm", image.with_suffix(".elf")], text=True)
        self.status_at = next(int(line.split()[0], 16) for line in symbols.splitlines()
                              if line.endswith(" g_snapper_status"))
        self.board = Emulator(image.read_bytes())

    def tearDown(self):
        """Whatever the test did, no motor or servo pin was ever handed over."""
        regs = self.board.regs
        self.assertEqual(self.board.drive_log, {(0, 0, 0, 0)})
        self.assertEqual(self.board.pulses, [])
        self.assertEqual((regs[GPIOC] >> 24, regs[GPIOB] & 0xFF), (0x22, 0x22))
        self.assertEqual((regs[GPIOC + 0x0C] & 0xCF, regs[GPIOB + 0x0C] & 3), (0, 0))
        self.assertEqual((regs[TIM1 + 0x44], regs[TIM8 + 0x44]), (0, 0))

    def status(self, milliseconds):
        """Run on, then return (cycles, state, active faults, latched faults)."""
        self.board.advance(milliseconds * MS)
        return struct.unpack("<4I", self.board.cpu.mem_read(self.status_at, 16))

    def test_healthy_sensors_leave_only_the_missing_calibration(self):
        first = self.status(400)
        self.assertEqual(first[1:], (FAULT_LATCHED, CONFIGURATION, CONFIGURATION))
        later = self.status(1000)
        self.assertEqual(later[1:], first[1:])
        self.assertAlmostEqual(later[0] - first[0], 100, delta=2)

    def test_stop_key_is_latched(self):
        self.status(400)
        self.board.key_down = True
        self.status(30)
        self.board.key_down = False
        self.assertEqual(self.status(100)[2:], (STOP | CONFIGURATION,) * 2)

    def test_low_battery(self):
        self.status(400)
        self.board.adc = 2900
        self.assertEqual(self.status(100)[2], UNDERVOLTAGE | CONFIGURATION)

    def test_missing_motion_sensor(self):
        self.board.imu[0, 0] = 0
        self.assertEqual(self.status(1200)[2:], (IMU | CONFIGURATION,) * 2)


if __name__ == "__main__":
    unittest.main()
