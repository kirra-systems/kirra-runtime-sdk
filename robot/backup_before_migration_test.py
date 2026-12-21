"""Host tests for pre-migration backups and local exports. No sudo or robot required."""
from contextlib import closing
from datetime import datetime, timezone
import fcntl
import hashlib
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

    def seed_audit(self):
        self.db.executescript("""
            CREATE TABLE audit_log_chain(id INTEGER PRIMARY KEY, sequence INTEGER, record_hash_hex TEXT);
            CREATE TABLE audit_anchor_head(id INTEGER PRIMARY KEY, sequence INTEGER, record_hash_hex TEXT);
            INSERT INTO audit_log_chain VALUES (1, 0, lower(hex(zeroblob(32))));
            INSERT INTO audit_anchor_head SELECT * FROM audit_log_chain;
        """)

    def test_export_manifest_matches_independent_restore(self):
        self.seed_audit()
        self.db.execute("UPDATE audit_anchor_head SET sequence = 99")  # uncommitted
        before = datetime.now(timezone.utc)
        result = self.run_cli("--export-robot-id", "r2-bench")
        after = datetime.now(timezone.utc)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.db.commit()
        bundle = Path(result.stdout.strip())
        self.assertEqual(bundle.parent, self.bulk / "exports")
        self.assertTrue(bundle.name.startswith("export-"))
        self.assertEqual({p.name for p in bundle.iterdir()}, {"manifest.json", "verifier.sqlite"})
        for path in bundle.iterdir():
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        manifest = json.loads((bundle / "manifest.json").read_text())
        self.assertEqual(manifest["schema_version"], 1)
        self.assertEqual(manifest["robot_id"], "r2-bench")
        self.assertTrue(manifest["captured_at_utc"].endswith("Z"))
        captured = datetime.fromisoformat(manifest["captured_at_utc"].replace("Z", "+00:00"))
        self.assertLessEqual(before, captured)
        self.assertLessEqual(captured, after)
        self.assertEqual(manifest["file"], "verifier.sqlite")
        restored = self.root / "restored.sqlite"
        shutil.copyfile(bundle / manifest["file"], restored)
        self.assertEqual(manifest["file_size_bytes"], restored.stat().st_size)
        self.assertEqual(manifest["sha256"], hashlib.sha256(restored.read_bytes()).hexdigest())
        with closing(sqlite3.connect(restored)) as db:
            self.assertEqual(db.execute("PRAGMA integrity_check").fetchone(), ("ok",))
            head = db.execute("SELECT sequence, record_hash_hex FROM audit_anchor_head").fetchone()
        self.assertEqual(manifest["audit_head"], dict(sequence=head[0], record_hash_hex=head[1]))
        self.assertEqual(head, (0, "0" * 64))

    def test_empty_ledger_exports_null_head(self):
        self.seed_audit()
        self.db.executescript("DELETE FROM audit_log_chain; DELETE FROM audit_anchor_head;")
        bundle = backup.make_backup(self.profile, 0, export_robot_id="r2")
        self.assertIsNone(json.loads((bundle / "manifest.json").read_text())["audit_head"])

    def test_missing_or_mismatched_head_leaves_no_export(self):
        self.seed_audit()
        for change in ("UPDATE audit_anchor_head SET sequence=3", "DELETE FROM audit_anchor_head"):
            self.db.executescript(change)
            result = self.run_cli("--export-robot-id", "r2")
            self.assertEqual(result.returncode, 2)
            self.assertIn("audit head differs", result.stderr)
            self.assertEqual(list((self.bulk / "exports").iterdir()), [])

    def test_export_queue_preserves_ready_bundle_and_resumes_after_collection(self):
        self.seed_audit()
        args = ("--export-robot-id", "r2", "--max-ready", "1")
        first = self.run_cli(*args)
        self.assertEqual(first.returncode, 0, first.stderr)
        bundle = Path(first.stdout.strip())
        original = (bundle / "manifest.json").read_bytes()
        full = self.run_cli(*args)
        self.assertEqual(full.returncode, 2)
        self.assertIn("queue full", full.stderr)
        self.assertEqual(list(bundle.parent.iterdir()), [bundle])
        self.assertEqual((bundle / "manifest.json").read_bytes(), original)
        self.assertEqual(self.run_cli().returncode, 0)  # pre-migration backups remain independent
        bundle.rename(self.root / "collected")
        again = self.run_cli(*args)
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertNotEqual(Path(again.stdout.strip()), bundle)

    def test_manifest_failure_does_not_publish_database(self):
        self.seed_audit()
        def fail_write(snapshot, *args):
            self.assertTrue(snapshot.is_file())
            self.assertEqual(list((self.bulk / "exports").glob("export-*")), [])
            raise OSError("manifest write failed")

        with patch.object(backup, "write_manifest", side_effect=fail_write):
            with self.assertRaisesRegex(OSError, "manifest write failed"):
                backup.make_backup(self.profile, 0, export_robot_id="r2")
        self.assertEqual(list((self.bulk / "exports").iterdir()), [])

    def test_export_refuses_invalid_settings_and_unavailable_storage(self):
        args = ("--export-robot-id", "r2")
        for flags in (("--export-robot-id", ""), (*args, "--max-ready", "0"),
                      (*args, "--request-bytes", str(2**62))):
            result = self.run_cli(*flags)
            self.assertEqual(result.returncode, 2)
            self.assertFalse(self.bulk.exists())
        self.bulk = self.root / "missing" / "bulk"
        self.configure(str(self.bulk.parent))
        result = self.run_cli(*args)
        self.assertEqual(result.returncode, 2)
        self.assertIn("expected mount", result.stderr)
        self.assertFalse(self.bulk.parent.exists())


if __name__ == "__main__":
    unittest.main()
