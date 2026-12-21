#!/usr/bin/env python3
"""Publish one verified, standalone SQLite snapshot under the configured bulk path."""
import argparse
from contextlib import closing, ExitStack
from datetime import datetime, timezone
import fcntl
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import sys
import tempfile

from storage_plan import inspect


def admitted(profile, request_bytes):
    rows = {row["role"]: row for row in inspect(profile, request_bytes)}
    for role in ("state", "bulk"):
        row = rows[role]
        if row["status"] in ("FAIL", "UNKNOWN"):
            raise ValueError(f"{role}: {row['reason']}")
    bulk = rows["bulk"]
    if not bulk["expected_mount"]:
        raise ValueError("set bulk_mount in the storage profile (use / for an intentional root backup)")
    return Path(rows["state"]["database"]), bulk


def open_dir(stack, path, **kwargs):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, **kwargs)
    stack.callback(os.close, fd)
    return fd


def available(fd):
    fs = os.fstatvfs(fd)
    return fs.f_bavail * fs.f_frsize


def snapshot_head(db):
    fields = "sequence, record_hash_hex"
    head = db.execute(f"SELECT {fields} FROM audit_anchor_head WHERE id = 1").fetchone()
    tail = db.execute(f"SELECT {fields} FROM audit_log_chain ORDER BY id DESC LIMIT 1").fetchone()
    if head != tail:
        raise ValueError("snapshot audit head differs from the ledger tail")
    if head is None:
        return None
    sequence, digest = head
    if (type(sequence) is not int or sequence < 0 or not isinstance(digest, str)
            or len(digest) != 64 or any(c not in "0123456789abcdef" for c in digest)):
        raise ValueError("invalid snapshot audit head")
    return {"sequence": sequence, "record_hash_hex": digest}


def write_manifest(snapshot, robot_id, captured, head):
    checksum = hashlib.sha256()
    with snapshot.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            checksum.update(block)
        size = os.fstat(stream.fileno()).st_size
    manifest = {
        "schema_version": 1,
        "robot_id": robot_id,
        "captured_at_utc": captured.isoformat().replace("+00:00", "Z"),
        "file": snapshot.name,
        "file_size_bytes": size,
        "sha256": checksum.hexdigest(),
        "audit_head": head,
    }
    path = snapshot.with_name("manifest.json")
    path.touch(mode=0o600, exist_ok=False)
    with path.open("w", encoding="utf-8") as stream:
        json.dump(manifest, stream, indent=2)
        stream.write("\n")
        stream.flush()
        os.fsync(stream.fileno())


def make_backup(profile, request_bytes, *, export_robot_id=None, max_ready=7):
    if request_bytes < 0:
        raise ValueError("request bytes must be nonnegative")
    exporting = export_robot_id is not None
    if exporting and (not export_robot_id.strip() or not export_robot_id.isprintable()):
        raise ValueError("a nonempty printable robot ID is required for export")
    if max_ready < 1:
        raise ValueError("max-ready must be positive")
    source, bulk = admitted(profile, request_bytes)
    mount = Path(bulk["expected_mount"])
    archive = Path(bulk["path"]) / ("exports" if exporting else "backups")
    if not source.is_file():
        raise ValueError("source database is missing or is not a regular file")

    with ExitStack() as stack:
        # Lock the existing mount before allocating anything. This also serializes
        # different backup profiles targeting different folders on the same mount.
        mount_fd = open_dir(stack, mount)
        try:
            fcntl.flock(mount_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise ValueError("another backup holds the destination mount lock") from None
        dev = os.fstat(mount_fd).st_dev
        if bulk["device"] != f"{os.major(dev)}:{os.minor(dev)}":
            raise ValueError("destination mount changed before backup")

        with closing(sqlite3.connect(source.as_uri() + "?mode=ro", uri=True)) as reader:
            # One read transaction fixes both the page estimate and the snapshot,
            # including committed pages that are still in the source WAL.
            reader.execute("BEGIN")
            pages = reader.execute("PRAGMA page_count").fetchone()[0]
            captured = datetime.now(timezone.utc)
            page_size = reader.execute("PRAGMA page_size").fetchone()[0]
            if pages == 0:
                raise ValueError("source is empty")
            # Allow metadata, filesystem rounding and SQLite journal/header work.
            allocation = max(request_bytes, pages * page_size + 1024**2)
            checked_source, checked_bulk = admitted(profile, allocation)
            for key in ("path", "mount", "device", "uuid", "expected_mount", "expected_uuid"):
                if checked_bulk[key] != bulk[key]:
                    raise ValueError("destination changed during preflight")
            if checked_source != source:
                raise ValueError("source changed during preflight")
            floor = checked_bulk["reserve_bytes"]

            # Walk from the admitted mount descriptor. Missing mounts and symlinks
            # must never redirect a backup to an unrelated filesystem.
            parent = mount_fd
            for name in archive.relative_to(mount).parts:
                try:
                    os.mkdir(name, mode=0o700, dir_fd=parent)
                    os.fsync(parent)
                except FileExistsError:
                    pass
                parent = open_dir(stack, name, dir_fd=parent)
                if os.fstat(parent).st_dev != dev:
                    raise ValueError("unexpected nested filesystem in backup destination")
            pinned = Path(f"/proc/self/fd/{parent}")
            if exporting:
                with os.scandir(parent) as entries:
                    ready = sum(e.name.startswith("export-") for e in entries)
                if ready >= max_ready:
                    raise ValueError("export queue full; collect completed bundles first")
            staged = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix=".partial-", dir=pinned)))
            if exporting:
                bundle = staged / "bundle"
                bundle.mkdir(mode=0o700)
                snapshot = bundle / "verifier.sqlite"
            else:
                snapshot = staged / "before-migration.sqlite"
            snapshot.touch(mode=0o600)

            def check_space(status, remaining, total):
                if available(parent) < floor + remaining * page_size:
                    raise ValueError("insufficient headroom during backup")

            with closing(sqlite3.connect(snapshot)) as writer:
                reader.backup(writer, pages=128, progress=check_space, sleep=0.05)
                if writer.execute("PRAGMA journal_mode=DELETE").fetchone()[0] != "delete":
                    raise ValueError("could not finalize a standalone snapshot")

        # Reopen the isolated file without WAL/shared memory and verify it before
        # a recovery operator can see a final filename.
        with closing(sqlite3.connect(snapshot.as_uri() + "?immutable=1", uri=True)) as verify:
            if verify.execute("PRAGMA integrity_check(1)").fetchone() != ("ok",):
                raise ValueError("snapshot failed SQLite integrity_check")
            if exporting:
                head = snapshot_head(verify)
        with snapshot.open("rb") as file:
            os.fsync(file.fileno())
        if exporting:
            write_manifest(snapshot, export_robot_id, captured, head)
            os.fsync(open_dir(stack, bundle))
        if available(parent) < floor:
            raise ValueError("bulk reserve exhausted before publication")
        if not os.path.samestat(os.stat(archive, follow_symlinks=False), os.fstat(parent)):
            raise ValueError("archive directory changed before publication")
        suffix = staged.name[len(".partial-"):]
        if exporting:
            final = f"export-{captured:%Y%m%dT%H%M%SZ}-{suffix}"
            os.rename(bundle, final, dst_dir_fd=parent)
        else:
            stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
            final = f"before-migration-{stamp}-{suffix}.sqlite"
            os.link(snapshot, final, dst_dir_fd=parent)
        os.fsync(parent)
        return archive / final


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", type=Path, help="default: /etc/kirra/storage.json")
    parser.add_argument("--export-robot-id", metavar="ID",
                        help="publish a database and manifest under <bulk_path>/exports for collection")
    parser.add_argument("--max-ready", type=int, default=7,
                        help="maximum number of uncollected local exports (default: 7)")
    parser.add_argument("--request-bytes", type=int, default=0,
                        help="optional minimum space requirement, in addition to the protected reserve")
    args = parser.parse_args(argv)
    try:
        print(make_backup(args.profile, args.request_bytes,
                          export_robot_id=args.export_robot_id, max_ready=args.max_ready))
    except (OSError, ValueError, sqlite3.Error) as exc:
        print(f"backup: {exc}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
