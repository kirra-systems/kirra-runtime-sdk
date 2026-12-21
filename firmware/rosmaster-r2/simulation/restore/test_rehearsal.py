import json
import os
import shutil
import sqlite3
from contextlib import closing
from datetime import datetime, timezone
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import rehearsal as r


class RestoreTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name) / "sim"
        self.reports = Path(tmp.name) / "reports"
        self.probe = Path(os.environ["R2_RESTORE_PROBE"]).resolve()
        self.director = r.Ed25519PrivateKey.generate()
        self.image = r.Ed25519PrivateKey.generate()
        r.fixture(self.root, self.director, self.image, self.probe)
        self.bundle = self.root / "backup/bundle.json"

    def run_cli(self, action="restore", expected="PASS", bundle=None):
        args = [sys.executable, r.__file__, action, self.root]
        if action == "restore":
            args.append(bundle or self.bundle)
        run = subprocess.run(args + ["--probe", self.probe, "--report-root", self.reports],
                             capture_output=True, text=True)
        self.assertEqual(run.returncode, 0 if expected == "PASS" else 1, run.stderr + run.stdout)
        state = json.loads(run.stdout)
        self.assertEqual(state["result"], expected)
        return state

    def change(self, *, version=42, fallback=True, edit_release=None, edit_manifest=None):
        b = r.read(self.bundle)
        m = b["assignment"]["payload"]
        if edit_release:
            p = b["release"]["payload"]
            edit_release(p)
            b["release"] = r.signed(self.image, p)
            m["release"] = r.digest(p)
        m["version"] = version
        if not fallback:
            m["fallback"] = None
        if edit_manifest:
            edit_manifest(m)
        b["assignment"] = r.signed(self.director, m)
        r.write(self.bundle, b)

    def cut(self, phase):
        # Exit without finally blocks, then recover using a separate CLI process.
        child = os.fork()
        if child == 0:
            def checkpoint(completed):
                if completed == phase:
                    os._exit(75)
            r.Simulator(self.root, self.probe, checkpoint).restore(self.bundle)
            os._exit(1)
        self.assertEqual(os.waitstatus_to_exitcode(os.waitpid(child, 0)[1]), 75)
        return r.read(self.root / "control.json")

    def test_pass_retry_rejection_and_receipt(self):
        state = self.run_cli()
        receipt = state["success"]
        self.assertEqual((state["confirmed"], receipt["manifest_version"]), ("B", 42))
        self.assertFalse(state["grounded"])
        self.assertEqual(self.run_cli()["success"], receipt)
        self.change(version=41)
        denied = self.run_cli(expected="FAIL")
        self.assertIn("older manifest", denied["last_error"]["reason"])
        self.assertTrue(denied["grounded"])
        self.change(version=42, fallback=False)
        denied = self.run_cli(expected="FAIL")
        self.assertIn("conflicting manifest", denied["last_error"]["reason"])
        report = r.read(self.reports / "restore/r2-bench.json")["data"]
        self.assertEqual(report["receipt"], receipt)
        self.assertEqual(report["last_error"], denied["last_error"])

    def test_tampered_unsigned_and_wrong_signer(self):
        original = self.bundle.read_bytes()
        for mutate in (lambda b: b["assignment"]["payload"].update(version=100),
                       lambda b: b["assignment"].pop("signature"),
                       lambda b: b.update(assignment=r.signed(self.image, b["assignment"]["payload"])),
                       lambda b: b.update(release=r.signed(self.director, b["release"]["payload"]))):
            b = json.loads(original)
            mutate(b)
            r.write(self.bundle, b)
            state = self.run_cli(expected="FAIL")
            self.assertTrue(state["grounded"])
            self.assertIsNone(state["success"])
            self.assertEqual(state["assignment"]["payload"]["version"], 41)

    def test_completed_manifest_still_requires_valid_release_on_retry(self):
        receipt = self.run_cli()["success"]
        b = r.read(self.bundle)
        b["release"].pop("signature")
        r.write(self.bundle, b)
        state = self.run_cli(expected="FAIL")
        self.assertTrue(state["grounded"])
        self.assertEqual(state["success"], receipt)

    def test_wrong_calibration_and_target(self):
        self.change(edit_release=lambda p: p["calibration"].update(serial="different-robot"))
        self.assertIn("RTS-02", self.run_cli(expected="FAIL")["last_error"]["reason"])
        self.change(edit_release=lambda p: p.pop("calibration"))
        self.assertTrue(self.run_cli(expected="FAIL")["grounded"])
        self.change(edit_manifest=lambda m: m.update(serial="different-robot"))
        self.assertIn("target", self.run_cli(expected="FAIL")["last_error"]["reason"])

    def check_cut(self, phase, booted):
        slot_a = self.root / "slots/A.json"
        before = slot_a.read_bytes()
        state = self.cut(phase)
        self.assertTrue(state["grounded"])
        self.assertEqual(state["booted"], booted)
        self.assertEqual(state["assignment"]["payload"]["version"], 42)
        self.assertEqual(r.read(self.root / "slots/B.json")["payload"]["calibration"]["schema"], 2)
        state = self.run_cli("recover", "ROLLED_BACK")
        self.assertEqual(state["booted"], "A")
        self.assertEqual(slot_a.read_bytes(), before)
        self.assertEqual(r.read(slot_a)["payload"]["calibration"]["schema"], 1)
        self.assertEqual(state["assignment"]["payload"]["version"], 42)
        self.assertIsNone(state["success"])
        self.assertFalse(state["grounded"])
        self.assertEqual(state["evidence"]["disabled"], 100)
        self.change(version=41)
        self.assertTrue(self.run_cli(expected="FAIL")["grounded"])

    def test_calibration_change_snapshots_before_trial_and_survives_rollback(self):
        first = self.run_cli()["success"]
        confirmed = self.root / "slots/B.json"
        previous = confirmed.read_bytes()
        old_release = r.read(confirmed)["payload"]
        self.assertEqual(old_release["calibration"]["wheelbase_mm"], 229)
        replica = self.root.parent / "second-simulator"
        shutil.copytree(self.root, replica)  # independent target at confirmed B/42

        # Supply a distinct export and change only the calibration measurement.
        database = self.bundle.parent / "verifier.sqlite"
        with closing(sqlite3.connect(database)) as db:
            db.execute("CREATE TABLE rehearsal_sample(id INTEGER)")
            db.commit()
        captured = datetime(2026, 1, 1, tzinfo=timezone.utc)
        (self.bundle.parent / "manifest.json").unlink()
        r.write_manifest(database, r.ROBOT, captured, None)
        manifest = r.read(self.bundle.parent / "manifest.json")
        export_id = "export-20260101T000000Z-r2sample"

        def recalibrate(release):
            release["calibration"]["wheelbase_mm"] = 231
            release.update(snapshot=manifest, snapshot_origin="archive", export_id=export_id)

        self.change(version=43, edit_release=recalibrate,
                    edit_manifest=lambda m: m.update(fallback=r.digest(old_release)))

        trial = self.cut("trial")
        self.assertEqual((trial["booted"], trial["confirmed"], trial["grounded"]), ("A", "B", True))
        saved = self.root / "snapshots" / r.digest(trial["assignment"]["payload"])
        self.assertEqual(r.read(saved / "bundle.json"), r.read(self.bundle))
        self.assertEqual(r.read(saved / "manifest.json"), manifest)
        self.assertEqual(r.read(self.root / "slots/A.json")["payload"]["calibration"]["wheelbase_mm"], 231)
        shutil.rmtree(self.bundle.parent)  # recovery and replay must stand alone
        recovered = self.run_cli("recover", "ROLLED_BACK")
        self.assertEqual((recovered["booted"], recovered["confirmed"], recovered["grounded"]), ("B", "B", False))
        self.assertEqual(confirmed.read_bytes(), previous)
        self.assertEqual(recovered["assignment"]["payload"]["version"], 43)
        r.check_evidence(recovered["evidence"])
        self.assertEqual(r.read(self.reports / "restore/r2-bench.json")["data"]["receipt"], first)
        older = replica / "backup/bundle.json"
        self.assertIn("older manifest", self.run_cli(expected="FAIL", bundle=older)["last_error"]["reason"])

        self.root = replica
        replay = self.run_cli(bundle=saved / "bundle.json")["success"]
        self.assertEqual(replay["manifest_version"], 43)
        self.assertEqual(replay["export_id"], export_id)
        self.assertEqual(replay["snapshot_captured_at_ms"], int(captured.timestamp() * 1000))
        self.assertEqual(replay["snapshot_sha256"], manifest["sha256"])
        self.assertNotEqual(replay["snapshot_sha256"], first["snapshot_sha256"])

    def test_snapshot_trigger_ignores_unchanged_and_rejected_calibration(self):
        original = self.bundle.read_bytes()
        self.change(edit_release=lambda p: p["calibration"].update(serial="different-robot"))
        self.run_cli(expected="FAIL")
        self.assertFalse((self.root / "snapshots").exists())
        self.bundle.write_bytes(original)
        old = r.read(self.root / "slots/A.json")["payload"]["calibration"]
        self.change(edit_release=lambda p: p.update(calibration=old))
        self.run_cli()
        self.assertFalse((self.root / "snapshots").exists())

    def test_incomplete_snapshot_does_not_accept_change(self):
        (self.bundle.parent / "verifier.sqlite").write_bytes(b"incomplete")
        state = self.run_cli(expected="FAIL")
        self.assertEqual(state["assignment"]["payload"]["version"], 41)
        self.assertTrue(state["grounded"])
        self.assertFalse((self.root / "slots/B.json").exists())
        self.assertEqual(list((self.root / "snapshots").iterdir()), [])

    def test_cut_after_staging(self):
        self.check_cut("staged", "A")

    def test_cut_after_slot_switch(self):
        self.check_cut("trial", "B")

    def test_withdrawn_fallback(self):
        self.change(fallback=False)
        self.cut("trial")
        state = self.run_cli("recover", "FAIL")
        self.assertTrue(state["grounded"])
        self.assertIsNone(state["success"])

    def test_modified_fallback_cannot_release(self):
        self.cut("trial")
        (self.root / "slots/A.sqlite").write_bytes(b"damaged fallback")
        state = self.run_cli("recover", "FAIL")
        self.assertTrue(state["grounded"])
        self.assertEqual(state["assignment"]["payload"]["version"], 42)
        self.assertEqual(state["booted"], "B")
        self.assertIsNone(state["success"])

    def test_different_installed_firmware(self):
        self.run_cli()
        slot = self.root / "slots/B.json"
        b = r.read(slot)
        b["payload"]["firmware"] = "different"
        r.write(slot, r.signed(self.image, b["payload"]))
        self.assertIn("RTS-01", self.run_cli("recover", "FAIL")["last_error"]["reason"])

    def test_archive_import_and_corrupt_sqlite(self):
        other = self.root.parent / "imported"
        manifest = r.read(self.bundle.parent / "manifest.json")
        captured = datetime.fromisoformat(manifest["captured_at_utc"].replace("Z", "+00:00"))
        archive = self.root.parent / f"export-{captured:%Y%m%dT%H%M%SZ}-test1234"
        shutil.copytree(self.bundle.parent, archive)
        r.fixture(other, self.director, self.image, self.probe, archive)
        imported = r.Simulator(other, self.probe)
        self.assertEqual(imported.restore(other / "backup/bundle.json"), "PASS")
        self.assertEqual(imported.state["success"]["snapshot_origin"], "archive")
        self.assertEqual(imported.state["success"]["export_id"], archive.name)
        self.assertEqual((other / "slots/B.sqlite").read_bytes(),
                         (self.root / "slots/A.sqlite").read_bytes())
        (self.root / "backup/verifier.sqlite").write_bytes(b"truncated")
        state = self.run_cli(expected="FAIL")
        self.assertTrue(state["grounded"])
        self.assertIsNone(state["success"])

    def test_one_missing_command_is_inconclusive_at_the_motor_boundary(self):
        evidence = json.loads(subprocess.check_output([self.probe, "0.229", "0.4", "missing-command"]))
        self.assertEqual(evidence["samples"], 100)
        self.assertEqual(evidence["disabled"], 100)
        self.assertEqual(evidence["received"], 99)
        with self.assertRaises(r.Inconclusive):
            r.check_evidence(evidence)

    def test_independent_motor_and_sensor_evidence(self):
        control = json.loads(subprocess.check_output([self.probe, "0.229", "0.4", "positive-control"]))
        self.assertGreater(control["max_ticks"], 0)
        self.assertGreater(control["max_duty"], 0)
        good = r.probe_evidence(self.probe, 0.229, 0.4, True)
        r.check_evidence(good)
        for change, outcome in (({"lidar_us": 0}, r.Inconclusive),
                                ({"encoder_us": good["now_us"] + 1}, r.Inconclusive),
                                ({"now_us": good["now_us"] + 6_000_000}, r.Inconclusive),
                                ({"received": 99}, r.Inconclusive),
                                ({"max_gap_us": 20_000}, r.Inconclusive),
                                ({"samples": 99}, r.Inconclusive),
                                ({"max_duty": 1}, r.Rejected), ({"max_ticks": 1}, r.Rejected)):
            with self.subTest(change=change), self.assertRaises(outcome):
                r.check_evidence({**good, **change})
        with patch.object(r, "probe_evidence", return_value={}):
            with self.assertRaises(r.Inconclusive):
                r.Simulator(self.root, self.probe).restore(self.bundle)
        state = r.read(self.root / "control.json")
        self.assertTrue(state["grounded"])
        self.assertIsNone(state["success"])


if __name__ == "__main__":
    unittest.main()
