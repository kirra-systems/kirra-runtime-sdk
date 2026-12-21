"""Storage preflight regressions. Run with python3 -m unittest discover -s robot -p storage_plan_test.py."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from doctor import storage_plan as plan
from doctor.modules import storage

GIB = 1024 ** 3


def volume(mount="/", total=147, free=31):
    return dict(mount=mount, source="/dev/test", uuid="test-uuid", device="1:2",
                parent_disk="nvme0n1", total_bytes=total*GIB, available_bytes=free*GIB,
                available_inodes=1000, read_only=False)


class StorageTest(unittest.TestCase):
    def setUp(self):
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        self.path = Path(td.name) / "profile.json"
        self.path.write_text("{}")
        env = patch.dict(os.environ, KIRRA_DB_PATH=str(self.path.parent / "state.sqlite"))
        env.start()
        self.addCleanup(env.stop)

    def test_one_volume(self):
        with patch.object(plan, "filesystem", return_value=volume()):
            rows = plan.inspect(self.path, 100)
        self.assertEqual([r["status"] for r in rows], ["PASS"] * 3)
        self.assertEqual(len({r["device"] for r in rows}), 1)

    def test_r2_budget_and_correct_destination(self):
        self.path.write_text(json.dumps({"bulk_path": "/mnt/ai/kirra", "bulk_mount": "/mnt/ai",
                                         "bulk_uuid": "test-uuid"}))
        with patch.object(plan, "filesystem", side_effect=[volume(), volume(), volume("/mnt/ai", 86, 17)]):
            bulk = plan.inspect(self.path, int(7.3*GIB))[-1]
        self.assertEqual(bulk["status"], "FAIL")
        self.assertLess(4*GIB, bulk["budget_bytes"])
        self.assertLess(bulk["budget_bytes"], 5*GIB)
        self.assertIn("exceeds", bulk["reason"])

    def test_absent_mount_and_wrong_identity(self):
        self.path.write_text(json.dumps({"bulk_path": "/mnt/ai/kirra", "bulk_mount": "/mnt/ai",
                                         "bulk_uuid": "other"}))
        for bulk_volume in (volume(), volume("/mnt/ai")):
            with patch.object(plan, "filesystem", side_effect=[volume(), volume(), bulk_volume]):
                self.assertEqual(plan.inspect(self.path)[-1]["status"], "FAIL")

    def test_readonly_and_no_inodes(self):
        for changes in ({"read_only": True}, {"available_inodes": 0}):
            with patch.object(plan, "filesystem", return_value={**volume(), **changes}):
                self.assertEqual(plan.inspect(self.path)[-1]["status"], "FAIL")

    def test_explicit_and_historical_database(self):
        state = self.path.parent
        config = state / "env"
        with patch.dict(os.environ, KIRRA_DB_PATH=""):
            self.assertEqual(plan.database_path("kirra.db", config, state)[1], "fresh-install default")
            (state / "kirra.db").touch()
            self.assertEqual(plan.database_path("kirra.db", config, state)[1], "sole existing candidate")
            (state / "kirra_verifier.sqlite").touch()
            with self.assertRaisesRegex(ValueError, "both historical"):
                plan.database_path("kirra.db", config, state)
            config.write_text('KIRRA_DB_PATH="/data/unusual name.db"\n')
            self.assertEqual(plan.database_path("kirra.db", config, state)[0], Path("/data/unusual name.db"))

    def test_invalid_profile_and_unreadable_destination(self):
        self.path.write_text('{"bulk_path":"/mnt/ai"}')
        with self.assertRaisesRegex(ValueError, "bulk_mount"):
            plan.inspect(self.path)
        self.path.write_text("{}")
        with patch.object(plan, "filesystem", side_effect=PermissionError("unreadable")):
            self.assertEqual(plan.inspect(self.path)[-1]["status"], "UNKNOWN")

    def test_installer_entry_points_read_only(self):
        root = Path(__file__).resolve().parents[1]
        destination = self.path.parent / "new-bulk"
        self.path.write_text(json.dumps({"bulk_mount": str(destination), "bulk_path": str(destination)}))
        with patch.object(plan, "PROFILE", self.path):
            doctor_rows = storage.run({})["metadata"]["storage_volumes"]
        self.assertEqual(doctor_rows[-1]["status"], "FAIL")
        for entry in ("install.sh", "deploy/systemd/install.sh", "robot/install/install_kirra.sh"):
            run = subprocess.run(["bash", str(root / entry), "--storage-preflight", "--profile", str(self.path)],
                                 cwd="/", capture_output=True, text=True)
            self.assertEqual(run.returncode, 2, run.stderr)
            bulk = json.loads(run.stdout)[-1]
            for key in ("status", "path", "mount", "source", "reason"):
                self.assertEqual(bulk[key], doctor_rows[-1][key])
            misplaced = subprocess.run(["bash", str(root / entry), "--no-start", "--storage-preflight"],
                                       capture_output=True, text=True)
            self.assertEqual(misplaced.returncode, 2)
            self.assertIn("first argument", misplaced.stderr)
        self.assertFalse(destination.exists())


if __name__ == "__main__":
    unittest.main()
