"""Linux storage inventory shared by Kirra Doctor and installer plan mode."""
import argparse
import json
import os
from pathlib import Path
import stat
import subprocess

PROFILE = Path("/etc/kirra/storage.json")
ENV_FILE = Path("/etc/kirra/kirra.env")
STATE = Path("/var/lib/kirra")


def absolute(value, field):
    if not isinstance(value, str) or not Path(value).is_absolute() or ".." in Path(value).parts:
        raise ValueError(f"{field} requires an absolute path without '..'")
    return Path(value)


def read_profile(path):
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        if path != PROFILE or path.is_symlink():
            raise
        data = {}
    fields = {"bulk_path", "bulk_mount", "bulk_uuid", "state_mount", "state_uuid", "reserve_percent"}
    if not isinstance(data, dict) or data.keys() - fields:
        raise ValueError("invalid storage profile fields")
    reserve = data.get("reserve_percent", 15)
    if type(reserve) is not int or not 0 <= reserve < 100:
        raise ValueError("reserve_percent must be an integer from 0 to 99")
    for role in ("state", "bulk"):
        mount = data.get(role + "_mount")
        if mount is not None:
            absolute(mount, role + "_mount")
        uuid = data.get(role + "_uuid")
        if uuid is not None and (not mount or not isinstance(uuid, str) or not uuid):
            raise ValueError(f"{role}_uuid requires a UUID and an expected mount")
    bulk = absolute(data.get("bulk_path", str(STATE / "bulk")), "bulk_path")
    # A custom data path must declare its intended mount, even on a one-volume robot.
    if "bulk_path" in data and not data.get("bulk_mount"):
        raise ValueError("set bulk_mount for bulk_path (use / for root-backed storage)")
    if data.get("bulk_mount") and Path(data["bulk_mount"]) not in (bulk, *bulk.parents):
        raise ValueError("bulk_path must be under bulk_mount")
    return data, bulk, reserve


def database_path(default_name, env_file=ENV_FILE, state=STATE):
    configured = os.environ.get("KIRRA_DB_PATH")
    if not configured:
        try:
            with env_file.open(encoding="utf-8") as stream:
                for line in stream:
                    key, sep, value = line.strip().partition("=")
                    if sep and key == "KIRRA_DB_PATH":
                        configured = value.strip()
                        if configured[:1] in ('"', "'") and configured[-1:] == configured[:1]:
                            configured = configured[1:-1]
        except FileNotFoundError:
            pass
    if configured:
        return absolute(configured, "KIRRA_DB_PATH"), "configured"
    candidates = []
    for name in ("kirra.db", "kirra_verifier.sqlite"):
        candidate = state / name
        try:
            candidate.stat()
        except FileNotFoundError:
            if candidate.is_symlink():
                raise ValueError("dangling verifier database symlink")
        else:
            candidates.append(candidate)
    if len(candidates) > 1:
        raise ValueError("both historical verifier databases exist; specify KIRRA_DB_PATH")
    if candidates:
        return candidates[0], "sole existing candidate"
    return state / default_name, "fresh-install default"


def filesystem(directory):
    existing = directory.resolve()
    while True:
        try:
            mode = existing.stat().st_mode
            break
        except FileNotFoundError:
            existing = existing.parent
    if not stat.S_ISDIR(mode):
        raise ValueError("storage parent is not a directory")
    raw = subprocess.run(
        ["findmnt", "--json", "--target", str(existing), "--output", "TARGET,SOURCE,UUID,MAJ:MIN"],
        check=True, capture_output=True, text=True, timeout=2,
    )
    mount = json.loads(raw.stdout)["filesystems"][0]
    fs = os.statvfs(existing)
    dev = existing.stat().st_dev
    device_id = f"{os.major(dev)}:{os.minor(dev)}"
    if device_id != mount["maj:min"]:
        raise OSError("mount changed during inspection")
    device = Path("/sys/dev/block") / device_id
    disk = device.resolve().parent.name if (device / "partition").exists() else None
    return dict(mount=mount["target"], source=mount["source"], uuid=mount["uuid"],
                device=device_id, parent_disk=disk, total_bytes=fs.f_blocks * fs.f_frsize,
                available_bytes=fs.f_bavail * fs.f_frsize,
                available_inodes=fs.f_favail if fs.f_files else None,
                read_only=bool(fs.f_flag & os.ST_RDONLY))


def inspect(profile=None, request_bytes=0, default_name="kirra_verifier.sqlite"):
    if request_bytes < 0:
        raise ValueError("request_bytes must be nonnegative")
    config, bulk, reserve = read_profile(PROFILE if profile is None else profile)
    rows = []
    for role in ("root", "state", "bulk"):
        row = {"role": role}
        try:
            path = Path("/") if role == "root" else bulk
            if role == "state":
                db, origin = database_path(default_name)
                row.update(database=str(db), database_origin=origin)
                path = db.resolve().parent
            expected = config.get(role + "_mount")
            row.update(path=str(path), expected_mount=expected, expected_uuid=config.get(role + "_uuid"))
            fs = filesystem(path)
            floor = (fs["total_bytes"] * reserve + 99) // 100
            margin = fs["available_bytes"] - floor
            row.update(**fs, reserve_bytes=floor, budget_bytes=max(0, margin))
            if expected and Path(fs["mount"]) != Path(expected):
                raise ValueError("expected mount is absent or a different mount backs this path")
            if row["expected_uuid"] and row["expected_uuid"] != fs["uuid"]:
                raise ValueError("filesystem UUID differs from profile")
            if fs["read_only"] or fs["available_inodes"] == 0 or fs["available_bytes"] == 0:
                raise ValueError("read-only filesystem or exhausted bytes/inodes")
            if role == "bulk" and request_bytes and request_bytes > margin:
                raise ValueError(f"proposed write exceeds reserve-adjusted budget by {request_bytes-margin} bytes")
            row["status"] = "WARN" if margin <= 0 else "PASS"
            row["reason"] = "at or below reserve" if margin <= 0 else "above reserve"
        except ValueError as exc:
            row.update(status="FAIL", reason=str(exc))
        except (OSError, subprocess.SubprocessError, KeyError, IndexError) as exc:
            row.update(status="UNKNOWN", reason=str(exc))
        rows.append(row)
    return rows


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--profile", type=Path)
    ap.add_argument("--request-bytes", type=int, default=0, help="estimate a prospective bulk write")
    ap.add_argument("--default-db-name", choices=("kirra.db", "kirra_verifier.sqlite"),
                    default="kirra_verifier.sqlite", help=argparse.SUPPRESS)
    args = ap.parse_args(argv)
    try:
        rows = inspect(args.profile, args.request_bytes, args.default_db_name)
    except (ValueError, OSError) as exc:
        ap.exit(2, f"storage profile: {exc}\n")
    print(json.dumps(rows, indent=2))
    return max({"PASS": 0, "WARN": 1, "UNKNOWN": 1, "FAIL": 2}[r["status"]] for r in rows)


if __name__ == "__main__":
    raise SystemExit(main())
