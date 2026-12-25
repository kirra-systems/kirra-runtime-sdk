"""Run the linked drive bench image on an emulated Cortex-M3 against the host tool.

Needs `pip install unicorn` and R2_BENCH_IMAGE=path/to/snapper_bench_drive.bin.
The emulator models the peripherals the image touches and rejects any other
address. Time is counted in instructions at the core clock, so it is approximate.
"""
import hashlib
import os
import struct
import unittest

import drive_bench as tool

IMAGE = os.environ.get("R2_BENCH_IMAGE")
try:
    from unicorn import UC_ARCH_ARM, UC_HOOK_INTR, UC_MODE_MCLASS, UC_MODE_THUMB, Uc
    from unicorn import arm_const as arm
except ImportError:
    Uc = None

KEY = hashlib.sha256(b"public emulator fixture").digest()
FRAME_REGS = [getattr(arm, "UC_ARM_REG_" + r) for r in
              ("R0", "R1", "R2", "R3", "R12", "LR", "PC", "XPSR")] if Uc else []
SYSTICK, USART1, TIM7 = 15, 16 + 37, 16 + 55
TIM1, TIM8, TIM7_BASE = 0x40012C00, 0x40013400, 0x40001400
GPIOB, GPIOC = 0x40010C00, 0x40011000
STEP = 200  # instructions between peripheral updates


class Emulator:
    """The board, behind the read/write interface of drive_bench.SerialPort."""

    def __init__(self, image, slots_used=3):
        self.cpu = cpu = Uc(UC_ARCH_ARM, UC_MODE_THUMB | UC_MODE_MCLASS)
        cpu.mem_map(0x08000000, 0x40000)
        cpu.mem_map(0x20000000, 0xC000)
        record = b"KR2KEY01" + KEY
        cpu.mem_write(0x08000000, image.ljust(0x3F000, b"\xff"))
        cpu.mem_write(0x0803F000, (record + hashlib.sha256(record).digest()).ljust(2048, b"\xff"))
        cpu.mem_write(0x0803F800, bytes(2 * slots_used).ljust(2048, b"\xff"))
        self.regs = {0x40010800: 0x44444444, 0x40010804: 0x88844444, GPIOB: 0x44444444,
                     0x40010C04: 0x44444444, GPIOC: 0x44444444, 0x40022010: 0x80}
        cpu.mmio_map(0x40000000, 0x23000, self.read, 0x40000000, self.write, 0x40000000)
        cpu.mmio_map(0xE000E000, 0x1000, self.read, 0xE000E000, self.write, 0xE000E000)
        cpu.hook_add(UC_HOOK_INTR, self.exception)
        self.mhz, self.crystal = 8, True
        self.clock = 0
        self.now = 0.0
        self.incoming, self.outgoing = bytearray(), bytearray()
        self.rx_ready = self.returning = False
        self.next_rx = self.next_tx = self.next_tick = 0
        self.next_tim7 = None
        self.fed = self.flash_key = 0
        self.watchdog = False
        self.pulses, self.rise = [], None
        self.drive_log = set()
        self.imu, self.imu_bank, self.spi, self.spi_reply = {(0, 0): 0xEA}, 0, None, 0
        self.imu[0, 0x31] = 0x08  # 1 g on z
        self.adc, self.key_down = 3400, False
        sp, self.pc = struct.unpack("<II", image[:8])
        cpu.reg_write(arm.UC_ARM_REG_SP, sp)

    # Peripherals -----------------------------------------------------------
    def read(self, _cpu, offset, size, base):
        address = base + offset
        if address == 0x40021000:  # crystal and PLL are ready at once
            on = self.regs.get(address, 0)
            return on | (on & (1 << 24 | self.crystal << 16)) << 1
        if address == 0x40021024:  # LSI ready at once
            status = self.regs.get(address, 0)
            return status | (status & 1) << 1
        if address == 0x40013800:
            return 0x80 | (0x20 if self.rx_ready else 0)
        if address == 0x40013804:
            self.rx_ready = False
            return self.incoming.pop(0)
        if address == 0x4002200C:
            return 0x20 if self.regs.get(0x40022010) in (0, 1) else 0
        if address == 0x40003808:
            return 3
        if address == 0x4000380C:
            return self.spi_reply
        if address == 0x40012400:
            return 2
        if address == 0x40012408:
            return self.regs.get(address, 0) & ~0xC
        if address == 0x4001244C:
            assert self.regs[0x40012434] == 14, "battery is on ADC channel 14"
            return self.adc
        if address == 0x40011408:
            return 0 if self.key_down else 4
        return self.regs.get(address, 0)

    def spi_transfer(self, value):
        """ICM-20948 registers on SPI2, chip select PB12."""
        assert not self.regs.get(GPIOB + 0x0C, 0) & 0x1000, "SPI used without chip select"
        if self.spi is None:
            self.spi = value
            return
        at = self.imu_bank, self.spi & 0x7F
        if self.spi & 0x80:
            self.spi_reply = self.imu.get(at, 0)
            if at == (0, 0x2E):
                self.imu[at] = (self.spi_reply + 1) & 7  # sensor noise
        elif at[1] == 0x7F:
            self.imu_bank = value >> 4
        else:
            self.imu[at] = value
        self.spi += 1

    def write(self, _cpu, offset, size, value, base):
        address = base + offset
        if address == 0x40010414:  # EXTI flags: writing 1 clears
            value = self.regs.get(address, 0) & ~value
        elif address == 0x40021024 and value & 1 << 24:  # forget the reset causes
            value &= 0xFFFFFF
        self.regs[address] = value
        if address == 0x40013804:
            self.outgoing.append(value & 0xFF)
        elif address == 0x40021004 and value & 3 == 2:
            wanted = 0x190400 if self.crystal else 0x3C0400
            assert value & 0x3F3FF0 == wanted and self.regs[0x40022000] == 0x12, "64 MHz setup"
            self.regs[address] = value | 8
            self.mhz = 64
        elif address == 0x4000380C:
            self.spi_transfer(value & 0xFF)
        elif address == 0x40022004:
            if (self.flash_key, value) == (0x45670123, 0xCDEF89AB):
                self.regs[0x40022010] = 0
            self.flash_key = value
        elif address == 0x40003000:
            if value == 0xCCCC:
                self.watchdog, self.fed = True, self.clock
            elif value == 0xAAAA:
                self.fed = self.clock
        elif address in (GPIOB + 0x10, GPIOC + 0x10, GPIOB + 0x14, GPIOC + 0x14):
            port = GPIOB if address < GPIOC else GPIOC
            output = self.regs.get(port + 0x0C, 0)
            on = address - port == 0x10
            self.regs[port + 0x0C] = output | value if on else output & ~value
            if port == GPIOB and value & 0x1000:
                self.spi = None
            if port == GPIOC and value & 0xF:
                if on:
                    self.rise = (value, self.next_tim7_origin)
                elif self.rise:
                    self.pulses.append((self.rise[0], round((self.next_tim7_origin - self.rise[1]) / 8)))
                    self.rise = None
        elif address == TIM7_BASE and not value & 1:
            self.next_tim7 = None
        elif address == TIM7_BASE and value & 1:
            self.next_tim7_origin = self.clock
            self.next_tim7 = self.clock + 8 * (self.regs[TIM7_BASE + 0x2C] + 1)
        elif address == TIM7_BASE + 0x2C and self.next_tim7 is not None:
            self.next_tim7 = self.next_tim7_origin + 8 * (value + 1)

    def duties(self):
        """Compare values that reach the pins, as (M1 A, M1 B, M4 A, M4 B)."""
        get = lambda a: self.regs.get(a, 0)
        m1 = get(TIM8 + 0x44) == 0x8000 and get(GPIOC) >> 24 == 0xAA
        m4 = get(TIM1 + 0x44) == 0x8000 and get(GPIOB) & 0xFF == 0xAA
        return ((get(TIM8 + 0x34), get(TIM8 + 0x38)) if m1 else (0, 0)) + \
               ((get(TIM1 + 0x38), get(TIM1 + 0x3C)) if m4 else (0, 0))

    # Exceptions ------------------------------------------------------------
    def exception(self, cpu, number, _user):
        if number != 8:
            raise AssertionError(f"guest fault {number} at {cpu.reg_read(arm.UC_ARM_REG_PC):#x}")
        self.returning = True
        cpu.emu_stop()

    def interrupt(self, number):
        cpu = self.cpu
        saved = [cpu.reg_read(r) for r in FRAME_REGS]
        saved[6] = self.pc & ~1
        sp = cpu.reg_read(arm.UC_ARM_REG_SP)
        stack = (sp - 32) & ~7
        cpu.mem_write(stack, struct.pack("<8I", *saved))
        cpu.reg_write(arm.UC_ARM_REG_SP, stack)
        cpu.reg_write(arm.UC_ARM_REG_LR, 0xFFFFFFF9)
        cpu.reg_write(arm.UC_ARM_REG_IPSR, number)
        vector = struct.unpack("<I", cpu.mem_read(0x08000000 + 4 * number, 4))[0]
        self.returning = False
        cpu.emu_start(vector, 0xFFFFFFFF, count=20000)
        assert self.returning, "handler did not return"
        self.returning = False
        saved = struct.unpack("<8I", cpu.mem_read(stack, 32))
        for register, value in zip(FRAME_REGS, saved):
            if register != arm.UC_ARM_REG_PC:
                cpu.reg_write(register, value)
        cpu.reg_write(arm.UC_ARM_REG_IPSR, 0)
        cpu.reg_write(arm.UC_ARM_REG_SP, sp)
        self.clock += 60

    def advance(self, instructions):
        end = self.clock + instructions
        while self.clock < end:
            self.cpu.emu_start(self.pc | 1, 0xFFFFFFFF, count=STEP)
            self.pc = self.cpu.reg_read(arm.UC_ARM_REG_PC)
            self.clock += STEP
            if self.watchdog:
                assert self.clock - self.fed < 160_000 * self.mhz, "watchdog would reset the board"
            if self.cpu.reg_read(arm.UC_ARM_REG_PRIMASK):
                continue
            if self.regs.get(0xE000E010) == 7 and self.clock >= self.next_tick:
                self.next_tick = max(self.next_tick + 1000 * self.mhz, self.clock)
                self.interrupt(SYSTICK)
            if self.next_tim7 is not None and self.clock >= self.next_tim7:
                self.next_tim7_origin = self.next_tim7
                self.interrupt(TIM7)
            if self.incoming and not self.rx_ready and self.clock >= self.next_rx:
                self.rx_ready = True
                self.next_rx = self.clock + round(86.8 * self.mhz)
                if self.regs.get(0x4001380C, 0) & 0x20:
                    self.interrupt(USART1)
            if self.regs.get(0x4001380C, 0) & 0x80 and self.clock >= self.next_tx:
                self.next_tx = self.clock + round(86.8 * self.mhz)
                self.interrupt(USART1)
            self.drive_log.add(self.duties())

    # SerialPort interface --------------------------------------------------
    def write_bytes(self, data):
        self.incoming += data

    def read_bytes(self, _timeout):
        self.advance(2000 * self.mhz)  # 2 ms
        data, self.outgoing = bytes(self.outgoing), bytearray()
        return data


class Port:
    def __init__(self, board):
        self.board = board
        self.write = board.write_bytes
        self.read = board.read_bytes


@unittest.skipUnless(Uc and IMAGE, "needs unicorn and R2_BENCH_IMAGE")
class DriveBenchImage(unittest.TestCase):
    def setUp(self):
        with open(IMAGE, "rb") as source:
            self.image = source.read()
        self.emulator = Emulator(self.image)
        # The tool's deadlines follow emulated time.
        self.real, tool.time = tool.time, self
        self.board = tool.Board(Port(self.emulator), KEY, hashlib.sha256(self.image).digest())

    def tearDown(self):
        tool.time = self.real

    def monotonic(self):
        return self.emulator.clock / 8_000_000

    def connect(self):
        self.emulator.advance(4_000_000)
        return self.board.connect()

    def pulse(self, target, value, duration):
        self.emulator.drive_log.clear()
        self.emulator.pulses.clear()
        return tool.run(self.board, tool.TARGETS[target], value, duration)

    def test_connect_and_count_boot(self):
        self.assertEqual(self.connect(), (4, 1))
        self.assertEqual(self.emulator.cpu.mem_read(0x0803F800, 10), bytes(8) + b"\xff\xff")
        self.assertEqual(self.emulator.duties(), (0, 0, 0, 0))

    def test_motor_pulses(self):
        self.connect()
        off = (0, 0, 0, 0)
        for target, value, expected in (("M1", 100, (39, 0, 0, 0)), ("M1", -100, (0, 39, 0, 0)),
                                        ("M4", 100, (0, 0, 39, 0)), ("M4", -550, (0, 0, 0, 219))):
            self.assertEqual(self.pulse(target, value, 100), 0)
            self.assertEqual(self.emulator.drive_log, {off, expected})
            self.assertEqual(self.emulator.duties(), off)

    def test_limits(self):
        self.connect()
        self.assertEqual(self.pulse("M1", 551, 100), 2)
        self.assertEqual(self.pulse("S1", 1900, 100), 2)
        self.assertEqual(self.emulator.drive_log, {(0, 0, 0, 0)})
        self.assertEqual(self.emulator.pulses, [])

    def test_servo_pulses(self):
        self.connect()
        for target, pin in (("S1", 8), ("S4", 1)):
            self.assertEqual(self.pulse(target, 1500, 200), 0)
            self.assertGreaterEqual(len(self.emulator.pulses), 9)
            for got, width in self.emulator.pulses:
                self.assertEqual(got, pin)
                self.assertAlmostEqual(width, 1500, delta=2)

    def test_host_loss_stops_the_motor(self):
        self.connect()
        self.board.pulse(1, 100, 1000)
        self.emulator.advance(1_600_000)
        self.assertEqual(self.emulator.duties(), (39, 0, 0, 0))
        self.emulator.advance(8_000_000)
        self.assertEqual(self.emulator.duties(), (0, 0, 0, 0))

    def test_reconnect_stops_the_motor(self):
        self.connect()
        self.board.pulse(1, 100, 1000)
        self.emulator.advance(800_000)
        self.assertEqual(self.emulator.duties(), (39, 0, 0, 0))
        self.board.sequence = 2
        self.assertEqual(self.board.connect(), (4, 2))
        self.assertEqual(self.emulator.duties(), (0, 0, 0, 0))

    def test_reports_sensors_and_version(self):
        self.connect()
        self.assertRegex(self.board.version, r"^\d+\.\d+\.\d+$")
        self.board.watch(0.3)
        report = self.board.latest
        self.assertAlmostEqual(report["battery_v"], 3400 * 3.3 / 4096 * 4.03, delta=0.002)
        self.assertEqual((report["imu"], report["imu_who_am_i"]), ("running", 0xEA))
        self.assertAlmostEqual(report["acceleration"][2], 9.8, delta=0.02)
        self.assertFalse(report["stop_key"])

    def test_stop_key_ends_the_pulse_and_locks(self):
        self.connect()
        self.board.pulse(1, 100, 1000)
        self.emulator.advance(800_000)
        self.assertEqual(self.emulator.duties(), (39, 0, 0, 0))
        self.emulator.key_down = True
        self.emulator.advance(40_000)
        self.emulator.key_down = False
        self.assertEqual(self.emulator.duties(), (0, 0, 0, 0))
        self.assertEqual(self.pulse("M4", 100, 100), 4)
        self.assertEqual(self.emulator.drive_log, {(0, 0, 0, 0)})
        self.assertTrue(self.board.latest["stop_key"])

    def test_wrong_image_is_refused(self):
        self.board.digest = bytes(32)
        with self.assertRaisesRegex(tool.BenchError, "wrong image"):
            self.connect()


class HostCodec(unittest.TestCase):
    def test_round_trip_and_tamper(self):
        for size in (0, 1, 12, 84, 176):
            wire = tool.pack(16, 9, bytes(range(size)), KEY)
            self.assertEqual(wire.count(0), 1)
            self.assertEqual(tool.unpack(wire, KEY), (16, 9, bytes(range(size))))
            self.assertIsNone(tool.unpack(wire, bytes(32)))
        self.assertEqual(tool.crc32c(b"123456789"), 0xE3069283)


if __name__ == "__main__":
    unittest.main()
