"""Host tests for the pre-migration backup command. No sudo or robot is required."""
from contextlib import closing
import fcntl
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROBOT = Path(__file__).resolve().parent
sys.path.insert(0, str(ROBOT / "doctor"))
import backup_before_migration as backup
from storage_plan import filesystem


class BackupTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.bulk = self.root / "bulk"
        self.source = self.root / "verifier #1.sqlite"
        self.profile = self.root / "storage.json"
        self.mount = filesystem(self.root)["mount"]
        self.configure(self.mount)
        self.db = sqlite3.connect(self.source)
        self.addCleanup(self.db.close)
        self.db.execute("PRAGMA journal_mode=WAL")
        self.db.execute("PRAGMA wal_autocheckpoint=0")
        self.db.execute("CREATE TABLE events(seq INTEGER PRIMARY KEY, payload BLOB)")
        self.db.executemany("INSERT INTO events VALUES (?, ?)",
                            [(n, bytes([n]) * 4096) for n in range(200)])
        self.db.commit()
        env = patch.dict(os.environ, KIRRA_DB_PATH=str(self.source))
        env.start()
        self.addCleanup(env.stop)

    def configure(self, mount):
        self.profile.write_text(json.dumps(dict(bulk_mount=mount,
                                                bulk_path=str(self.bulk), reserve_percent=0)))

    def run_cli(self, *args):
        return subprocess.run([sys.executable, "-B", str(ROBOT / "doctor/backup_before_migration.py"),
                               "--profile", str(self.profile), *args], cwd=self.root,
                              text=True, capture_output=True, timeout=20)

    def test_restores_committed_wal_snapshot_as_standalone_file(self):
        self.assertGreater(Path(str(self.source) + "-wal").stat().st_size, 0)
        expected = self.db.execute("SELECT * FROM events ORDER BY seq").fetchall()
        self.db.execute("INSERT INTO events VALUES (300, X'AB')")  # still uncommitted
        result = self.run_cli()
        self.assertEqual(result.returncode, 0, result.stderr)
        saved = Path(result.stdout.strip())
        self.assertEqual(saved.parent, self.bulk / "backups")
        self.assertEqual(saved.stat().st_mode & 0o777, 0o600)
        self.assertEqual(list(saved.parent.iterdir()), [saved])
        self.db.commit()  # later writes to the source cannot affect the snapshot
        restored = self.root / "restore" / self.source.name
        restored.parent.mkdir()
        shutil.copy2(saved, restored)
        with closing(sqlite3.connect(restored)) as db:
            self.assertEqual(db.execute("PRAGMA integrity_check").fetchall(), [("ok",)])
            self.assertEqual(db.execute("SELECT * FROM events ORDER BY seq").fetchall(), expected)
            db.execute("INSERT INTO events VALUES (900, X'00')")
            db.commit()
        second = self.run_cli()
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertNotEqual(Path(second.stdout.strip()), saved)
        self.assertEqual(self.db.execute("SELECT COUNT(*) FROM events").fetchone()[0], 201)

    def test_oversized_estimate_refuses_before_creating_destination(self):
        result = self.run_cli("--request-bytes", str(2**62))
        self.assertEqual(result.returncode, 2)
        self.assertIn("exceeds reserve-adjusted budget", result.stderr)
        self.assertFalse(self.bulk.exists())

    def test_page_estimate_enforced_even_when_requested_bytes_are_small(self):
        actual = backup.inspect
        requests = []

        def exhausted(profile, request_bytes):
            rows = actual(profile, request_bytes)
            requests.append(request_bytes)
            if request_bytes > 1:
                rows[-1].update(status="FAIL", reason="insufficient simulated space")
            return rows

        with patch.object(backup, "inspect", side_effect=exhausted):
            with self.assertRaisesRegex(ValueError, "insufficient simulated space"):
                backup.make_backup(self.profile, 1)
        pages = self.db.execute("PRAGMA page_count").fetchone()[0]
        page_size = self.db.execute("PRAGMA page_size").fetchone()[0]
        self.assertGreaterEqual(requests[-1], pages * page_size)
        self.assertFalse(self.bulk.exists())

    def test_missing_mount_refuses_before_creating_destination(self):
        missing = self.root / "absent"
        self.bulk = missing / "kirra"
        self.configure(str(missing))
        result = self.run_cli()
        self.assertEqual(result.returncode, 2)
        self.assertIn("expected mount", result.stderr)
        self.assertFalse(missing.exists())

    def test_concurrent_backup_refused(self):
        fd = os.open(self.mount, os.O_RDONLY | os.O_DIRECTORY)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            result = self.run_cli()
        finally:
            os.close(fd)
        self.assertEqual(result.returncode, 2)
        self.assertIn("mount lock", result.stderr)
        self.assertFalse(self.bulk.exists())

    def test_mid_copy_pressure_leaves_no_artifact(self):
        with patch.object(backup, "available", return_value=-1):
            with self.assertRaisesRegex(ValueError, "headroom during backup"):
                backup.make_backup(self.profile, 0)
        self.assertEqual(list((self.bulk / "backups").iterdir()), [])

    def test_missing_source_is_not_initialized(self):
        missing = self.root / "absent.sqlite"
        with patch.dict(os.environ, KIRRA_DB_PATH=str(missing)):
            result = self.run_cli()
        self.assertEqual(result.returncode, 2)
        self.assertFalse(missing.exists())
        self.assertFalse(self.bulk.exists())

    def test_refuses_symlinked_archive_directory(self):
        other = self.root / "elsewhere"
        other.mkdir()
        self.bulk.mkdir()
        (self.bulk / "backups").symlink_to(other, target_is_directory=True)
        self.assertEqual(self.run_cli().returncode, 2)
        self.assertEqual(list(other.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
