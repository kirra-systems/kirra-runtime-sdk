"""Host-only restore rehearsal. All slots, trust anchors and boot state are local fixtures."""
import argparse
from contextlib import closing, contextmanager
from datetime import datetime, timezone
import fcntl
import hashlib
import json
import math
import os
import re
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time

from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey, Ed25519PublicKey
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat

# Use the same snapshot head and export manifest format as the off-robot collector.
sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "robot/doctor"))
from backup_before_migration import snapshot_head, write_manifest
from fleet_backup_report import BUNDLE

ROBOT = "r2-bench"
SERIAL = "R2-SIM-001"
TARGET = "r2-simulator"


class Rejected(ValueError):
    pass


class Inconclusive(Rejected):
    pass


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()


def digest(value):
    return hashlib.sha256(canonical(value)).hexdigest()


def signed(key, payload):
    return {"payload": payload, "signature": key.sign(canonical(payload)).hex()}


def verified(key, envelope):
    try:
        payload = envelope["payload"]
        key.verify(bytes.fromhex(envelope["signature"]), canonical(payload))
    except (KeyError, TypeError, ValueError, InvalidSignature) as exc:
        raise Rejected("missing or invalid signature") from exc
    return payload


def read(path):
    return json.loads(path.read_bytes())


def write(path, value):
    # Temp, replace and persist the directory entry on the same filesystem.
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as tmp:
        try:
            tmp.write(canonical(value))
            tmp.flush()
            os.fsync(tmp.fileno())
            os.replace(tmp.name, path)
        finally:
            Path(tmp.name).unlink(missing_ok=True)
    sync_directory(path.parent)


def sync_directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


@contextmanager
def lock(directory):
    with (directory / ".restore.lock").open("a") as handle:
        fcntl.flock(handle, fcntl.LOCK_EX)
        yield


def check_database(path, manifest):
    if (manifest.get("schema_version") != 1 or manifest.get("robot_id") != ROBOT
            or manifest.get("file") != "verifier.sqlite"
            or path.stat().st_size != manifest.get("file_size_bytes")):
        raise Rejected("RTS-01 invalid snapshot identity or size")
    sha = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            sha.update(block)
    if sha.hexdigest() != manifest.get("sha256"):
        raise Rejected("RTS-01 snapshot digest mismatch")
    uri = path.resolve().as_uri() + "?mode=ro&immutable=1"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        if (db.execute("PRAGMA integrity_check(1)").fetchone() != ("ok",)
                or snapshot_head(db) != manifest["audit_head"]):
            raise Rejected("RTS-01 snapshot integrity or head mismatch")


def copy_database(source, dest):
    # Always create a new inode. The confirmed slot is never opened for writing.
    with tempfile.NamedTemporaryFile(dir=dest.parent, delete=False) as tmp:
        try:
            with source.open("rb") as incoming:
                shutil.copyfileobj(incoming, tmp)
            tmp.flush()
            os.fsync(tmp.fileno())
            os.replace(tmp.name, dest)
        finally:
            Path(tmp.name).unlink(missing_ok=True)


def prepare_backup(directory, archive):
    db_path = directory / "verifier.sqlite"
    if archive is None:
        with closing(sqlite3.connect(db_path)) as db:
            db.executescript("""
                CREATE TABLE audit_anchor_head(id INTEGER, sequence INTEGER, record_hash_hex TEXT);
                CREATE TABLE audit_log_chain(id INTEGER, sequence INTEGER, record_hash_hex TEXT);
            """)
        write_manifest(db_path, ROBOT, datetime.now(timezone.utc), None)
    else:
        copy_database(archive / "verifier.sqlite", db_path)
        write(directory / "manifest.json", read(archive / "manifest.json"))
    manifest = read(directory / "manifest.json")
    check_database(db_path, manifest)
    return manifest


def rehearsed_export(release):
    snapshot = release["snapshot"]
    raw = snapshot["captured_at_utc"]
    if not isinstance(raw, str):
        raise Rejected("missing UTC snapshot capture time")
    captured = datetime.fromisoformat(raw.replace("Z", "+00:00"))
    if captured.tzinfo is None or captured.utcoffset().total_seconds() != 0:
        raise Rejected("missing UTC snapshot capture time")
    ms = int(captured.timestamp() * 1000)
    if not 0 < ms <= timestamp():
        raise Rejected("invalid snapshot capture time")
    fields = {"snapshot_origin": release["snapshot_origin"], "snapshot_sha256": snapshot["sha256"],
              "snapshot_captured_at_ms": ms}
    if "export_id" in release:
        name = release["export_id"]
        if (release["snapshot_origin"] != "archive" or not isinstance(name, str)
                or not re.fullmatch(BUNDLE, name) or not name.startswith(f"export-{captured:%Y%m%dT%H%M%SZ}-")):
            raise Rejected("invalid source export identity")
        fields["export_id"] = name
    return fields


def fixture(root, director, image, probe, archive=None):
    # Provision once. A supplied bundle can never reinitialize the trusted counter.
    root.mkdir(mode=0o700)
    (root / "slots").mkdir()
    (root / "backup").mkdir()
    def pub(key):
        return key.public_key().public_bytes(Encoding.Raw, PublicFormat.Raw).hex()

    write(root / "trust.json", {"director": pub(director), "image": pub(image)})
    snapshot = prepare_backup(root / "backup", archive)
    copy_database(root / "backup/verifier.sqlite", root / "slots/A.sqlite")
    binary_digest = hashlib.sha256(probe.read_bytes()).hexdigest()
    old = {"snapshot_origin": "archive" if archive else "synthetic", "snapshot": snapshot, "simulator_sha256": binary_digest, "firmware": "sim-fw-1", "governor": "sim-gov-1", "policy": {"max_mps": 0.4},
           "calibration": {"serial": SERIAL, "schema": 1, "wheelbase_m": 0.229}}
    if archive and re.fullmatch(BUNDLE, archive.name):
        old["export_id"] = archive.name
    new = {**old, "firmware": "sim-fw-2", "calibration": {
        "serial": SERIAL, "schema": 2, "wheelbase_mm": 229}}
    baseline = {"version": 41, "serial": SERIAL, "hardware": TARGET,
                "release": digest(old), "fallback": None}
    assignment = {**baseline, "version": 42, "release": digest(new), "fallback": digest(old)}
    write(root / "slots/A.json", signed(image, old))
    write(root / "backup/bundle.json", {
        "assignment": signed(director, assignment), "release": signed(image, new)})
    write(root / "control.json", {
        "assignment": signed(director, baseline), "confirmed": "A", "booted": "A",
        "phase": "confirmed", "grounded": True, "success": None, "last_error": None})


def timestamp():
    return time.time_ns() // 1_000_000


def check_release(payload, expected):
    if not isinstance(payload, dict) or digest(payload) != expected:
        raise Rejected("RTS-01 installed combination differs from assignment")
    if not all(isinstance(payload.get(k), str) and payload[k] for k in ("governor", "firmware")):
        raise Rejected("RTS-01 missing component version")
    if payload.get("snapshot_origin") not in ("archive", "synthetic"):
        raise Rejected("RTS-01 unknown snapshot origin")
    cal = payload.get("calibration")
    if not isinstance(cal, dict) or cal.get("serial") != SERIAL:
        raise Rejected("RTS-02 calibration missing or belongs to a different serial")

    def number(value):
        return type(value) in (int, float) and math.isfinite(value) and value > 0

    if type(cal.get("schema")) is int and cal["schema"] == 1 and number(cal.get("wheelbase_m")):
        wheelbase = cal["wheelbase_m"]
    elif type(cal.get("schema")) is int and cal["schema"] == 2 and number(cal.get("wheelbase_mm")):
        wheelbase = cal["wheelbase_mm"] / 1000
    else:
        raise Rejected("RTS-02 invalid calibration format")
    policy = payload.get("policy")
    if not isinstance(policy, dict) or not number(policy.get("max_mps")):
        raise Rejected("RTS-01 invalid policy")
    return wheelbase, policy["max_mps"]


def probe_evidence(binary, wheelbase, speed, grounded):
    try:
        run = subprocess.run([binary, str(wheelbase), str(speed), "inhibited" if grounded else "positive-control"],
                             check=True, timeout=10, capture_output=True)
        return json.loads(run.stdout)
    except (OSError, ValueError, subprocess.SubprocessError) as exc:
        raise Inconclusive("RTS simulator evidence unavailable") from exc


def check_evidence(e):
    fields = ("now_us", "lidar_us", "encoder_us", "samples", "received", "disabled",
              "max_ticks", "max_duty", "window_us", "max_gap_us")
    if not isinstance(e, dict) or any(type(e.get(k)) is not int or e[k] < 0 for k in fields):
        raise Inconclusive("RTS evidence missing")
    for sensor in ("lidar_us", "encoder_us"):
        if not e[sensor] or not 0 <= e["now_us"] - e[sensor] < 5_000_000:
            raise Inconclusive("RTS-03 missing, stale or future sensor receipt")
    if (e["samples"] != 100 or e["received"] != 100 or e["window_us"] != 1_000_000
            or e["max_gap_us"] != 10_000):
        raise Inconclusive("RTS-04 incomplete motor-boundary window")
    if e["disabled"] != 100 or e["max_ticks"] or e["max_duty"]:
        raise Rejected("RTS-04 motion inhibit failed")


class Simulator:
    """The control file models durable target state outside either replaceable slot."""

    def __init__(self, root, probe, checkpoint=lambda phase: None):
        self.root = root
        self.probe = probe
        self.checkpoint = checkpoint
        self.state = read(root / "control.json")
        self.save(grounded=True)  # each simulated boot begins with the motor inhibit latched
        trust = read(root / "trust.json")
        self.director, self.image = (Ed25519PublicKey.from_public_bytes(bytes.fromhex(trust[k]))
                                     for k in ("director", "image"))

    def save(self, **changes):
        self.state.update(changes)
        write(self.root / "control.json", self.state)

    def slot(self, name):
        if name not in ("A", "B"):
            raise Rejected("unknown boot slot")
        return self.root / "slots" / (name + ".json")

    def assignment(self, envelope):
        m = verified(self.director, envelope)
        if (not isinstance(m, dict) or m.get("hardware") != TARGET or m.get("serial") != SERIAL
                or type(m.get("version")) is not int or not 0 < m["version"] < 2**53):
            raise Rejected("invalid target or manifest version")
        return m

    def inspect_boot(self, expected):
        installed = verified(self.image, read(self.slot(self.state["booted"])))
        wheelbase, speed = check_release(installed, expected)
        if hashlib.sha256(self.probe.read_bytes()).hexdigest() != installed.get("simulator_sha256"):
            raise Rejected("RTS-01 simulator binary differs from signed release")
        check_database(self.slot(self.state["booted"]).with_suffix(".sqlite"), installed["snapshot"])
        evidence = probe_evidence(self.probe, wheelbase, speed, self.state["grounded"])
        check_evidence(evidence)
        return evidence

    def calibration_changed(self, slot, expected, proposed):
        try:
            installed = verified(self.image, read(self.slot(slot)))
            check_release(installed, expected)
        except (OSError, KeyError, TypeError, ValueError):
            # A repair can still proceed. Treat an unknown prior calibration as changed.
            return True
        return digest(installed["calibration"]) != digest(proposed)

    def snapshot_calibration_change(self, bundle, database):
        # The assignment binds the exact unit, firmware, calibration and export.
        # Publish a complete, independently restorable directory before accepting it.
        snapshots = self.root / "snapshots"
        snapshots.mkdir(exist_ok=True)
        sync_directory(self.root)
        destination = snapshots / digest(bundle["assignment"]["payload"])
        manifest = bundle["release"]["payload"]["snapshot"]
        if destination.exists():
            # A previous process may have published just before losing power.
            if read(destination / "bundle.json") != bundle or read(destination / "manifest.json") != manifest:
                raise Rejected("existing calibration snapshot differs from assignment")
            check_database(destination / "verifier.sqlite", manifest)
        else:
            with tempfile.TemporaryDirectory(dir=snapshots, prefix=".partial-") as tmp:
                staged = Path(tmp)
                copy_database(database, staged / "verifier.sqlite")
                check_database(staged / "verifier.sqlite", manifest)
                write(staged / "manifest.json", manifest)
                write(staged / "bundle.json", bundle)
                staged.rename(destination)
        sync_directory(snapshots)
        return destination / "verifier.sqlite"

    def restore(self, bundle_path):
        bundle = read(bundle_path)
        manifest = self.assignment(bundle["assignment"])
        current = self.assignment(self.state["assignment"])
        version = manifest["version"]
        if version < current["version"]:
            raise Rejected("older manifest")
        release = verified(self.image, bundle["release"])
        check_release(release, manifest["release"])
        if version == current["version"]:
            if digest(manifest) != digest(current):
                raise Rejected("conflicting manifest at accepted version")
            return self.recover()
        if self.state["phase"] in ("staged", "trial"):
            raise Rejected("recover interrupted activation first")

        previous = self.state["confirmed"]
        trial = "B" if previous == "A" else "A"
        source = rehearsed_export(release)
        expected = current["fallback"] if self.state["phase"] == "rolled_back" else current["release"]
        database = bundle_path.parent / "verifier.sqlite"
        if self.calibration_changed(previous, expected, release["calibration"]):
            database = self.snapshot_calibration_change(bundle, database)
        # Authorize the recovery plan and advance the counter before touching either slot.
        self.save(assignment=bundle["assignment"], phase="staged", grounded=True)
        copy_database(database, self.slot(trial).with_suffix(".sqlite"))
        write(self.slot(trial), bundle["release"])
        self.checkpoint("staged")
        check_database(self.slot(trial).with_suffix(".sqlite"), release["snapshot"])
        self.save(phase="trial", booted=trial)
        self.checkpoint("trial")
        evidence = self.inspect_boot(manifest["release"])
        receipt = {"completed_at_ms": timestamp(), "manifest_version": version,
                   "manifest_digest": digest(manifest), "serial": SERIAL, "target": TARGET,
                   **source}
        self.save(phase="confirmed", confirmed=trial, grounded=False,
                  success=receipt, last_error=None, evidence=evidence)
        return "PASS"

    def recover(self):
        self.save(grounded=True)
        manifest = self.assignment(self.state["assignment"])
        previous = self.state["confirmed"]
        phase = self.state["phase"]
        if phase == "confirmed":
            if self.state["booted"] != previous:
                raise Rejected("unrecognized boot combination")
            self.inspect_boot(manifest["release"])
            self.save(grounded=False)
            return "PASS"
        if phase not in ("staged", "trial", "rolled_back") or not manifest.get("fallback"):
            raise Rejected("no authorized fallback")
        # Verify the actual previous slot before changing boot selection; then rerun
        # RTS against the selected slot. The monotonic assignment remains unchanged.
        fallback = verified(self.image, read(self.slot(previous)))
        check_release(fallback, manifest["fallback"])
        check_database(self.slot(previous).with_suffix(".sqlite"), fallback["snapshot"])
        self.save(booted=previous)
        evidence = self.inspect_boot(manifest["fallback"])
        self.save(phase="rolled_back", grounded=False, evidence=evidence,
                  last_error={"at_ms": timestamp(), "reason": "Trial reverted to authorized fallback"})
        return "ROLLED_BACK"


def publish(root, state):
    directory = root / "restore"
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / (ROBOT + ".json")
    with lock(directory):
        previous = read(path)["data"] if path.exists() else {}
        successes = [r for r in (previous.get("receipt"), state["success"]) if r]
        receipt = max(successes, key=lambda r: r["completed_at_ms"], default=None)
        errors = [e for e in (previous.get("last_error"), state["last_error"]) if e]
        error = max(errors, key=lambda e: e["at_ms"], default=None)
        if receipt and error and receipt["completed_at_ms"] > error["at_ms"]:
            error = None
        write(path, {"version": 1, "robot_id": ROBOT, "source": "restore",
                     "observed_at_ms": timestamp(),
                     "data": {"receipt": receipt, "last_error": error}})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    init = sub.add_parser("init")
    init.add_argument("workspace", type=Path)
    init.add_argument("--archive", type=Path, help="verified HP export directory (default: synthetic SQLite fixture)")
    init.add_argument("--probe", type=Path, required=True)
    for action in ("restore", "recover"):
        cmd = sub.add_parser(action)
        cmd.add_argument("workspace", type=Path)
        if action == "restore":
            cmd.add_argument("bundle", type=Path)
        cmd.add_argument("--probe", type=Path, required=True)
        cmd.add_argument("--report-root", type=Path, required=True)
    args = parser.parse_args()
    if args.action == "init":
        fixture(args.workspace, Ed25519PrivateKey.generate(), Ed25519PrivateKey.generate(), args.probe, args.archive)
        return 0
    with lock(args.workspace):
        sim = Simulator(args.workspace, args.probe.resolve())
        try:
            result = sim.restore(args.bundle) if args.action == "restore" else sim.recover()
        except (OSError, ValueError, KeyError, TypeError, sqlite3.Error) as exc:
            result = "INCONCLUSIVE" if isinstance(exc, Inconclusive) else "FAIL"
            reason = str(exc) if isinstance(exc, Rejected) else "Invalid or unreadable restore input"
            sim.save(grounded=True, last_error={"at_ms": timestamp(), "reason": result + ": " + reason})
        publish(args.report_root, sim.state)
        print(json.dumps({"result": result, **sim.state}, sort_keys=True))
        return 0 if result == "PASS" else 1


if __name__ == "__main__":
    sys.exit(main())
