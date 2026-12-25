"""Run the kit's update, verify, resume and restore code on a simulated chip.

All data is made up: no board key, image or backup is needed.
"""
import contextlib
import hashlib
import io
import pathlib
import tempfile
import unittest
import zipfile
from unittest import mock

import build_kit
import layout
import stage
import update


def made_up(size, label):
    blocks = (hashlib.sha256(f"{label}{i}".encode()).digest() for i in range(size // 32 + 1))
    return b"".join(blocks)[:size]


APP, DRIVE = made_up(layout.APP_LEN, "app"), made_up(layout.DRIVE_LEN, "drive")
STOCK, KEY_PAGE = made_up(layout.SIZE, "stock"), made_up(layout.PAGE, "key")
PINS = layout.Pins(*map(layout.sha, (APP, DRIVE, STOCK, KEY_PAGE)))


class Rom:
    def __init__(self, used=4):
        self.flash = bytearray(DRIVE + STOCK[len(DRIVE):layout.KEY] + KEY_PAGE + layout.journal_for(used))
        self.cut, self.writes = None, 0

    def read_all(self):
        return bytes(self.flash)

    def program_pages(self, pages):
        assert len(pages) == layout.LIMIT
        self.writes += 1
        done, self.cut = self.cut, None
        self.flash[:layout.LIMIT] = pages[:done] + b"\xff" * (layout.LIMIT - len(pages[:done]))
        if done is not None:
            raise RuntimeError("power lost")


class Kit(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.work, self.rom = pathlib.Path(folder.name), Rom()
        self.before = self.rom.read_all()
        quiet = contextlib.redirect_stdout(io.StringIO())
        quiet.__enter__()
        self.addCleanup(quiet.__exit__, None, None, None)

    def flash(self, mode="update", answer="FLASH"):
        update.transact(self.rom, self.work, mode, APP, STOCK, PINS, lambda _: answer)

    def restore(self):
        update.restore(self.rom, self.work, STOCK, PINS, lambda _: "RESTORE")

    def test_flash_changes_only_the_image(self):
        self.flash()
        self.assertEqual(self.rom.read_all(), APP + self.before[len(APP):])
        self.flash("verify")
        self.assertEqual(self.rom.writes, 1)

    def test_restore_after_test_boots(self):
        self.flash()
        self.rom.flash[layout.COUNTER:] = layout.journal_for(10)
        self.restore()
        self.assertEqual(self.rom.read_all(), self.before[:layout.COUNTER] + layout.journal_for(10))

    def test_interrupted_writes(self):
        self.rom.cut = 6000
        with self.assertRaises(RuntimeError):
            self.flash()
        self.flash("resume")
        self.assertEqual(self.rom.read_all(), APP + self.before[len(APP):])
        self.rom.cut = 3000
        with self.assertRaises(RuntimeError):
            self.restore()
        self.restore()
        self.assertEqual(self.rom.read_all(), self.before)

    def test_refuses_before_writing(self):
        for where in (0, layout.DRIVE_LEN + 9, layout.KEY, layout.COUNTER + 1):
            with self.subTest(where=where):
                self.rom = Rom()
                self.rom.flash[where] ^= 1
                with self.assertRaises(ValueError):
                    self.flash()
                self.assertEqual(self.rom.writes, 0)
        for used, answer in ((layout.PAGE // 2, "FLASH"), (4, "")):
            self.rom = Rom(used)
            with self.assertRaises(ValueError):
                self.flash(answer=answer)
            self.assertEqual(self.rom.writes, 0)

    def test_only_the_pinned_image_gets_anywhere(self):
        """APP has the right length but not the pinned SHA-256."""
        self.assertEqual(len(APP), layout.APP_LEN)
        self.assertNotEqual(layout.sha(APP), layout.WATCHDOG)
        self.assertEqual(layout.WATCHDOG, "daa91fd2c9ba994fe4f4ecf390365107cf597e8d70d1500c39d7b5420bd4941e")

        with self.assertRaisesRegex(ValueError, "not the image the kit is pinned to"):
            build_kit.build(APP, {}, self.work / "kit.zip")
        self.assertFalse((self.work / "kit.zip").exists())

        with zipfile.ZipFile(self.work / "forged.zip", "w") as forged:
            for name in ("drive_bench.py", "watchdog_bench.py"):
                forged.writestr(name, b"")
            forged.writestr("watchdog.bin", APP)
        with mock.patch.object(stage.subprocess, "run") as sent:
            with self.assertRaisesRegex(ValueError, "image in this kit is damaged"):
                stage.stage(self.work / "forged.zip", "nobody@invalid")
            sent.assert_not_called()

        pins = layout.pins_for({"stock_sha256": PINS.stock, "provision_sha256": PINS.provision})
        (self.work / "watchdog.bin").write_bytes(APP)
        board = {"provision_dir": "unused", "stock_dir": "unused"}
        with mock.patch.object(update, "WORK", self.work):
            with self.assertRaisesRegex(ValueError, "Staged watchdog image mismatch"):
                update.inputs(board, pins)

        # The last check before a write. Only the image is wrong here.
        pins = layout.Pins(pins.app, PINS.drive, PINS.stock, PINS.provision)
        with self.assertRaisesRegex(ValueError, "Watchdog image mismatch"):
            update.transact(self.rom, self.work, "update", APP, STOCK, pins, lambda _: "FLASH")
        self.assertEqual((self.rom.writes, self.rom.read_all()), (0, self.before))


if __name__ == "__main__":
    unittest.main()
