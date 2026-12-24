#!/usr/bin/env python3
"""The Jetson's Python side against the real firmware code on a pty.

    cargo build -p kirra-consumer-ffi
    cargo test -p kirra-r2cp --test secure_board   # also builds the simulated board
    python3 robot/snapper_link_test.py

It drives through `kirra_r2cp.py`, then reports through `snapper_monitor.py`, both
against firmware/rosmaster-r2/simulation/snapper_board.cpp. Paths can be set with
KIRRA_CONSUMER_LIB and R2_SNAPPER_BOARD.
"""
import ctypes
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "robot"))
import kirra_r2cp  # noqa: E402
import snapper_monitor  # noqa: E402

LIBRARY = os.environ.get("KIRRA_CONSUMER_LIB", ROOT / "target/debug/libkirra_consumer_ffi.so")
SIMULATOR = os.environ.get("R2_SNAPPER_BOARD", ROOT / "target/tmp/snapper_board")
KEY, IMAGE = bytes([0x41] * 32), "52" * 32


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

    def command(self, link, velocity):
        return link.command(velocity, 0.0, 0.5, 0.0, 300_000, 1, time.monotonic_ns() // 1000, 500)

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
