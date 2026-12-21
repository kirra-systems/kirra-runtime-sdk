#!/usr/bin/env python3
"""Publish read-only backup observations for one robot to a console reporting directory."""
import argparse
from contextlib import contextmanager, nullcontext
import fcntl
from typing import NamedTuple, Optional
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import time
from threading import Timer

from storage_plan import inspect

BUNDLE = r"export-([0-9]{8}T[0-9]{6}Z)-[a-z0-9_]{8}"
ROBOT_ID = r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,127}"
SUMMARY = re.compile(r"Failed with result|Failed to start")
EXPORT_HISTORY_LIMIT = 8


class JournalEvent(NamedTuple):
    at: int
    message: str
    invocation: Optional[str]


def same_run(earlier, later):
    if earlier.invocation and later.invocation:
        return earlier.invocation == later.invocation
    # Older journal entries lack invocation IDs. A detail or result normally
    # immediately precedes the manager's failure summary for that run.
    return 0 <= later.at - earlier.at <= 10000


def journal_event(record):
    # Manager summaries refer to the target unit; service output carries
    # the invocation of the process that wrote the detail.
    invocation = record.get("USER_INVOCATION_ID") or record.get("INVOCATION_ID")
    if not invocation and record.get("_COMM") != "systemd":
        invocation = record.get("_SYSTEMD_INVOCATION_ID")
    return JournalEvent(int(record["__REALTIME_TIMESTAMP"]) // 1000, record["MESSAGE"], invocation)


def recent_user_events(unit, pattern, limit):
    cmd = ["journalctl", "--no-pager", "--quiet", "-o", "json", "-n", str(limit),
           "--grep", pattern, "--user", "-u", unit]
    row = subprocess.run(cmd, capture_output=True, text=True, timeout=15)
    # With --grep journalctl also exits 1 when a readable journal has no match.
    if row.returncode == 1 and not row.stdout and not row.stderr:
        return []
    row.check_returncode()
    events = [journal_event(json.loads(line)) for line in row.stdout.splitlines() if line.strip()]
    return sorted(events, key=lambda event: event.at, reverse=True)


def exporter_journal(unit, queue, grouped_summaries):
    # On the Jetson, --grep with -n can silently omit matches. Match in one
    # newest-first pass over this unit, including when its queue is empty.
    fields = "MESSAGE,_COMM,_SYSTEMD_INVOCATION_ID,INVOCATION_ID,USER_INVOCATION_ID"
    cmd = ["journalctl", "--no-pager", "--quiet", "--reverse", "-o", "json",
           "--output-fields=" + fields, "-u", unit]
    publication = re.compile(re.escape(str(queue) + "/") + BUNDLE)
    published, details, summaries = None, [], []
    with subprocess.Popen(cmd, stdout=subprocess.PIPE) as journal:
        timeout = Timer(15, journal.kill)
        timeout.start()
        try:
            for line in journal.stdout:
                record = json.loads(line)
                msg = record.get("MESSAGE")
                if not isinstance(msg, str):
                    continue
                if published is None and publication.fullmatch(msg):
                    published = journal_event(record)
                if len(details) < EXPORT_HISTORY_LIMIT and msg.startswith("backup: "):
                    details.append(journal_event(record))
                if len(summaries) < 2 * EXPORT_HISTORY_LIMIT and SUMMARY.search(msg):
                    summaries.append(journal_event(record))
                if published and len(details) == EXPORT_HISTORY_LIMIT and len(summaries) == 2 * EXPORT_HISTORY_LIMIT:
                    break
            else:
                if journal.wait():
                    raise subprocess.CalledProcessError(journal.returncode, cmd)
        finally:
            timeout.cancel()
            journal.kill()
            timeout.join()
    return published, failures(details, summaries, EXPORT_HISTORY_LIMIT, grouped_summaries)


def failures(details, summaries, limit, grouped_summaries=None):
    # Expose a short reason; exception text can contain paths, SSH arguments or secrets.
    results = [event for event in summaries if "Failed with result" in event.message]
    history = []
    for event in summaries:
        if (any(same_run(detail, event) for detail in details)
                or ("Failed to start" in event.message and any(same_run(result, event) for result in results))):
            if grouped_summaries is not None:
                grouped_summaries.add((event.at, event.invocation or ""))
            continue
        if grouped_summaries is not None and (event.at, event.invocation or "") in grouped_summaries:
            continue
        history.append({"at_ms": event.at, "reason": "Service failed"})
    reasons = (
        ("queue full", "Export queue full"), ("reserve", "Storage reserve reached"),
        ("headroom", "Insufficient space"), ("mount", "Storage mount unavailable or busy"),
        ("disk space", "Insufficient collector space"), ("checksum", "Checksum check failed"),
        ("integrity", "Integrity check failed"), ("audit head", "Audit head check failed"),
        ("ssh", "SSH collection failed"),
    )
    for detail in details:
        message = detail.message.lower()
        reason = next((label for term, label in reasons if term in message), "Backup operation failed")
        history.append({"at_ms": detail.at, "reason": reason})
    return sorted(history, key=lambda issue: issue["at_ms"], reverse=True)[:limit]


def capture_ms(name):
    match = re.fullmatch(BUNDLE, name)
    stamp = datetime.strptime(match[1], "%Y%m%dT%H%M%SZ").replace(tzinfo=timezone.utc)
    return int(stamp.timestamp() * 1000)


@contextmanager
def exporter_lock(directory):
    # Lock the stable directory inode: the JSON file itself is replaced on each run.
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        yield
        os.fsync(fd)
    finally:
        os.close(fd)


def retained_exporter(path, robot):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        return {}
    with os.fdopen(fd, "rb") as stream:
        if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
            raise ValueError("unexpected exporter report file type")
        raw = stream.read(8193)
    if len(raw) > 8192:
        raise ValueError("oversize exporter report")
    try:
        report = json.loads(raw)
    except ValueError:
        return {}
    if (not isinstance(report, dict) or report.get("version") != 1
            or report.get("source") != "exporter" or report.get("robot_id") != robot):
        return {}
    # A failed scan publishes data=null. Only historical evidence survives it.
    data = report.get("data") or report.get("retained")
    if not isinstance(data, dict):
        return {}
    observed = report.get("observed_at_ms")

    def valid_time(value):
        return type(value) is int and type(observed) is int and 0 < value <= observed

    history = data.get("error_history", [data.get("last_error")])
    retained = {key: data[key] for key in ("last_export_ms", "last_published_ms")
                if valid_time(data.get(key))}
    if isinstance(history, list):
        retained["error_history"] = [
            {"at_ms": e["at_ms"], "reason": e["reason"]} for e in history[:EXPORT_HISTORY_LIMIT]
            if isinstance(e, dict) and valid_time(e.get("at_ms")) and isinstance(e.get("reason"), str)
            and e["reason"].strip() and len(e["reason"]) <= 160]
    grouped = data.get("grouped_summaries")
    if isinstance(grouped, list):
        retained["grouped_summaries"] = [tuple(pair) for pair in grouped[:2 * EXPORT_HISTORY_LIMIT]
                                        if isinstance(pair, list) and len(pair) == 2 and valid_time(pair[0])
                                        and isinstance(pair[1], str) and len(pair[1]) <= 64]
    return retained


def export_report(profile, limit, unit, retained):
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
    grouped = set(retained.get("grouped_summaries", []))
    published, history = exporter_journal(unit, queue, grouped)
    # A generic systemd summary can remain in the journal after its corresponding
    # detail rotates away. Keep the original operator-facing failure only.
    events = {(e["at_ms"], e["reason"]) for e in history + retained.get("error_history", [])}
    history = [{"at_ms": at, "reason": reason} for at, reason in sorted(events, reverse=True)[:EXPORT_HISTORY_LIMIT]]
    captures.append(retained.get("last_export_ms", 0))
    last_publication = retained.get("last_published_ms")
    if published:
        captures.append(capture_ms(Path(published.message).name))
        last_publication = max(last_publication or 0, published.at)
    return dict(last_export_ms=max(captures) or None, queued=queued, capacity=limit,
                last_published_ms=last_publication,
                grouped_summaries=sorted(grouped, reverse=True)[:2 * EXPORT_HISTORY_LIMIT],
                last_error=history[0] if history else None, error_history=history)


def collector_report(robot, archive, unit):
    # The collector logs this exact line after verify() and fsync, before acknowledgement.
    # Merely finding a copied database or manifest on disk is insufficient evidence.
    prefix = "Verified HP copy: " + str(archive.resolve()) + "/"
    verified = recent_user_events(unit, "^" + re.escape(prefix) + BUNDLE + "$", 1)
    receipt = None
    if verified:
        event = verified[0]
        name = event.message.removeprefix(prefix)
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
            if ms // 1000 != capture_ms(name) // 1000 or ms > event.at:
                raise ValueError("receipt timestamps disagree")
            receipt = {"verified_at_ms": event.at, "captured_at_ms": ms}
        except FileNotFoundError:
            # A removed recovery point cannot substantiate a current recovery claim.
            pass
    details = recent_user_events(unit, r"^(ValueError:|OSError:|ConnectionError:|sqlite3\.|subprocess\.)", 1)
    summaries = recent_user_events(unit, SUMMARY.pattern, 2)
    history = failures(details, summaries, 1)
    return dict(receipt=receipt, last_error=history[0] if history else None)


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
    path = args.output_dir / (args.robot_id + ".json")
    with exporter_lock(args.output_dir) if args.source == "exporter" else nullcontext():
        return publish(args, path)


def publish(args, path):
    retained = retained_exporter(path, args.robot_id) if args.source == "exporter" else {}
    failed = False
    try:
        data = (export_report(args.profile, args.max_ready, args.unit, retained) if args.source == "exporter"
                else collector_report(args.robot_id, args.archive, args.unit))
        if args.source == "exporter" and data["queued"] is None:
            print("Cannot observe the configured export queue", file=sys.stderr)
            failed = True
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as exc:
        print(f"Cannot observe {args.source}: {exc}", file=sys.stderr)
        data, failed = None, True
    report = dict(version=1, robot_id=args.robot_id, source=args.source,
                  observed_at_ms=time.time_ns() // 1000000, data=data)
    if data is None and retained:
        report["retained"] = retained
    with tempfile.NamedTemporaryFile(mode="w", dir=args.output_dir, delete=False) as out:
        tmp = Path(out.name)
        try:
            json.dump(report, out)
            out.flush()
            os.fchmod(out.fileno(), 0o640)
            os.fsync(out.fileno())
            os.replace(tmp, path)
        finally:
            tmp.unlink(missing_ok=True)
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
