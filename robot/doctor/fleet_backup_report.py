#!/usr/bin/env python3
"""Publish read-only backup observations for one robot to a console reporting directory."""
import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
from threading import Timer

from storage_plan import inspect

BUNDLE = r"export-([0-9]{8}T[0-9]{6}Z)-[a-z0-9_]{8}"
ROBOT_ID = r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,127}"


def journal_observations(unit, published_pattern, user):
    # Read the selected unit newest first. On the R2 Jetson, a --grep/-n 1
    # lookup missed a published path followed by systemd lifecycle messages.
    prefix = r"^(ValueError:|OSError:|ConnectionError:|sqlite3\.|subprocess\.)" if user else "^backup: "
    patterns = [re.compile(p) for p in (published_pattern, prefix, "Failed with result|Failed to start")]
    hits = [None] * len(patterns)
    cmd = ["journalctl", "--no-pager", "--quiet", "--reverse", "-o", "json", "--output-fields=MESSAGE"]
    if user:
        cmd.append("--user")
    with subprocess.Popen([*cmd, "-u", unit], stdout=subprocess.PIPE) as journal:
        timeout = Timer(15, journal.kill)
        timeout.start()
        try:
            for line in journal.stdout:
                event = json.loads(line)
                message = event.get("MESSAGE")
                if not isinstance(message, str):
                    continue
                for index, pattern in enumerate(patterns):
                    if hits[index] is None and pattern.search(message):
                        hits[index] = int(event["__REALTIME_TIMESTAMP"]) // 1000, message
                if all(hits):
                    break
            else:
                # Empty history is valid. A failed or timed-out scan is unknown.
                if journal.wait() != 0:
                    raise subprocess.CalledProcessError(journal.returncode, journal.args)
        finally:
            timeout.cancel()
            journal.kill()
            timeout.join()
    published, detail, failed = hits
    return published, last_failure(detail, failed)


def last_failure(detail, failed):
    # Expose a short reason; exception text can contain paths, SSH arguments or secrets.
    if failed and (not detail or failed[0] > detail[0] + 10000):
        return {"at_ms": failed[0], "reason": "Service failed"}
    if detail:
        reasons = (
            ("queue full", "Export queue full"), ("reserve", "Storage reserve reached"),
            ("headroom", "Insufficient space"), ("mount", "Storage mount unavailable or busy"),
            ("disk space", "Insufficient collector space"), ("checksum", "Checksum check failed"),
            ("integrity", "Integrity check failed"), ("audit head", "Audit head check failed"),
            ("ssh", "SSH collection failed"),
        )
        message = detail[1].lower()
        reason = next((label for term, label in reasons if term in message), "Backup operation failed")
        return {"at_ms": detail[0], "reason": reason}
    return None


def capture_ms(name):
    match = re.fullmatch(BUNDLE, name)
    stamp = datetime.strptime(match[1], "%Y%m%dT%H%M%SZ").replace(tzinfo=timezone.utc)
    return int(stamp.timestamp() * 1000)


def export_report(profile, limit, unit):
    if limit < 1:
        raise ValueError("queue capacity must be positive")
    bulk = next(r for r in inspect(profile, 0) if r["role"] == "bulk")
    queue = Path(bulk["path"]) / "exports"
    queued = None
    captures = []
    if bulk["expected_mount"] and bulk["status"] in ("PASS", "WARN"):
        try:
            if queue.resolve() == queue and queue.stat().st_dev == Path(bulk["expected_mount"]).stat().st_dev:
                # The exporter counts every entry with this prefix against its limit.
                entries = [p for p in queue.iterdir() if p.name.startswith("export-")]
                captures = [capture_ms(p.name) for p in entries
                            if re.fullmatch(BUNDLE, p.name) and not p.is_symlink() and p.is_dir()]
                queued = len(entries)
        except OSError:
            pass  # Preserve journal evidence even if the queue cannot be observed.
    # A successful service invocation prints the published path. It survives collection.
    published, error = journal_observations(unit, "^" + re.escape(str(queue) + "/") + BUNDLE + "$", False)
    if published:
        captures.append(capture_ms(Path(published[1]).name))
    return dict(last_export_ms=max(captures, default=None), queued=queued, capacity=limit,
                last_error=error)


def collector_report(robot, archive, unit):
    # The collector logs this exact line after verify() and fsync, before acknowledgement.
    # Merely finding a copied database or manifest on disk is insufficient evidence.
    prefix = "Verified HP copy: " + str(archive.resolve()) + "/"
    event, error = journal_observations(unit, "^" + re.escape(prefix) + BUNDLE + "$", True)
    receipt = None
    if event:
        at, message = event
        name = message.removeprefix(prefix)
        if not re.fullmatch(BUNDLE, name):
            raise ValueError("invalid collector journal entry")
        bundle = archive.resolve() / name
        try:
            manifest = json.loads((bundle / "manifest.json").read_text())
            db = bundle / "verifier.sqlite"
            if (manifest["schema_version"] != 1 or manifest["robot_id"] != robot
                    or manifest["file"] != db.name or db.is_symlink() or not db.is_file()
                    or db.stat().st_size != manifest["file_size_bytes"]):
                raise ValueError("receipt differs from archived bundle")
            captured = datetime.fromisoformat(manifest["captured_at_utc"].replace("Z", "+00:00"))
            if captured.tzinfo is None or captured.utcoffset().total_seconds() != 0:
                raise ValueError("missing UTC capture time")
            ms = int(captured.timestamp() * 1000)
            if ms // 1000 != capture_ms(name) // 1000 or ms > at:
                raise ValueError("receipt timestamps disagree")
            receipt = {"verified_at_ms": at, "captured_at_ms": ms}
        except FileNotFoundError:
            # A removed recovery point cannot substantiate a current recovery claim.
            pass
    return dict(receipt=receipt, last_error=error)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--robot-id", required=True)
    parser.add_argument("--output-dir", required=True, type=Path)
    sources = parser.add_subparsers(dest="source", required=True)
    export = sources.add_parser("exporter")
    export.add_argument("--profile", type=Path)
    export.add_argument("--max-ready", type=int, required=True)
    export.add_argument("--unit", default="kirra-verifier-export.service")
    collection = sources.add_parser("collector")
    collection.add_argument("--archive", required=True, type=Path)
    collection.add_argument("--unit", default="kirra-hp-collector.service")
    args = parser.parse_args()
    if not re.fullmatch(ROBOT_ID, args.robot_id):
        parser.error("invalid robot ID for report filename")
    failed = False
    try:
        data = (export_report(args.profile, args.max_ready, args.unit) if args.source == "exporter"
                else collector_report(args.robot_id, args.archive, args.unit))
        if args.source == "exporter" and data["queued"] is None:
            print("Cannot observe the configured export queue", file=sys.stderr)
            failed = True
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as exc:
        print(f"Cannot observe {args.source}: {exc}", file=sys.stderr)
        data, failed = None, True
    report = dict(version=1, robot_id=args.robot_id, source=args.source,
                  observed_at_ms=time.time_ns() // 1000000, data=data)
    with tempfile.NamedTemporaryFile(mode="w", dir=args.output_dir, delete=False) as out:
        tmp = Path(out.name)
        try:
            json.dump(report, out)
            out.flush()
            os.fchmod(out.fileno(), 0o640)
            os.replace(tmp, args.output_dir / (args.robot_id + ".json"))
        finally:
            tmp.unlink(missing_ok=True)
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
