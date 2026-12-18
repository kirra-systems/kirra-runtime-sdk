#!/usr/bin/env python3
"""Tests for the Kirra World deploy tooling (KIRRA-WM-SIGHTING-001 slice 5).

Two halves:

* **Static** — the units, the installer and the uninstaller agree with each
  other: every Kirra World unit is installed and removed, runs as the
  unprivileged `kirra` user under the sidecar hardening, never loads the
  secrets file, shares ONE store path, binds the explain service to loopback,
  and the Mick drop-in points at that bind.
* **The inbox drain, run for real** — `world_sighting_drain.sh` against a
  temporary inbox, with a stub writer (always) and the real
  `world_sighting_writer` (when a release build is present; SKIPPED loudly
  otherwise): done/failed routing, `.part` files left alone, nothing moved
  when the environment is incomplete, idempotent re-drop.

Run: python3 deploy/systemd/world_units_test.py
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
DRAIN = HERE / "world_sighting_drain.sh"
INSTALL = (HERE / "install_world.sh").read_text()
UNINSTALL = (HERE / "uninstall.sh").read_text()
STORE = "/var/lib/kirra/world/world.sqlite"
EXPLAIN_ADDR = "127.0.0.1:8120"

UNITS = {
    "kirra-world-explain.service": "world_explain_service",
    "kirra-world-retention.service": "world_retention_service",
    "kirra-world-sighting-writer.service": "world_sighting_drain.sh",
    "kirra-world-sighting-writer.path": None,
}

RESULTS: list[tuple[bool, str, str]] = []


def check(ok: bool, name: str, detail: str = "") -> None:
    RESULTS.append((ok, name, detail))


def code_lines(text: str) -> list[str]:
    return [ln.strip() for ln in text.splitlines() if ln.strip() and not ln.lstrip().startswith("#")]


def settings(text: str, key: str) -> list[str]:
    return [ln.split("=", 1)[1] for ln in code_lines(text) if ln.startswith(key + "=")]


# ---------------------------------------------------------------- static ----


def static_checks() -> None:
    on_disk = {p.name for p in HERE.glob("kirra-world*") if p.suffix in {".service", ".path", ".timer"}}
    check(on_disk == set(UNITS), "every Kirra World unit on disk is accounted for",
          f"on disk {sorted(on_disk)}, expected {sorted(UNITS)}")

    for unit, exe in UNITS.items():
        text = (HERE / unit).read_text()
        check(unit in INSTALL, f"{unit}: installed by install_world.sh")
        check(unit in UNINSTALL, f"{unit}: removed by uninstall.sh")
        check(not settings(text, "EnvironmentFile"), f"{unit}: does not load the secrets file",
              "a Kirra World unit needs neither the admin token nor the reset key")
        lowered = text.lower()
        for marker in ("kirra-consumer", "kirra_motor_consumer", "cmd_vel", "/dev/tty", "kirra-verifier"):
            check(marker not in "\n".join(code_lines(lowered)), f"{unit}: no reference to {marker}")
        if unit.endswith(".service"):
            check(settings(text, "User") == ["kirra"], f"{unit}: runs as kirra")
            for key, want in (("NoNewPrivileges", "true"), ("ProtectSystem", "strict"),
                              ("ProtectHome", "true"), ("PrivateDevices", "true")):
                check(settings(text, key) == [want], f"{unit}: {key}={want}")
            check(settings(text, "StateDirectory") == ["kirra/world"], f"{unit}: StateDirectory=kirra/world")
            dbs = [v for v in settings(text, "Environment") if v.startswith("KIRRA_WORLD_DB=")]
            check(dbs == [f"KIRRA_WORLD_DB={STORE}"], f"{unit}: shares the one store path", str(dbs))
            execs = settings(text, "ExecStart")
            check(execs == [f"/opt/kirra/{exe}"], f"{unit}: ExecStart is /opt/kirra/{exe}", str(execs))
            check(exe in INSTALL, f"{unit}: install_world.sh installs {exe}")

    explain = (HERE / "kirra-world-explain.service").read_text()
    addrs = [v for v in settings(explain, "Environment") if v.startswith("KIRRA_WORLD_EXPLAIN_ADDR=")]
    check(addrs == [f"KIRRA_WORLD_EXPLAIN_ADDR={EXPLAIN_ADDR}"], "explain binds loopback", str(addrs))
    check("ALLOW_NONLOCAL" not in "\n".join(code_lines(explain)), "explain does not allow a routable bind")
    check(f"EXPLAIN_URL=http://{EXPLAIN_ADDR}" in INSTALL, "the Mick drop-in points at the explain bind")
    check("KIRRA_WORLD_EXPLAIN_URL=$EXPLAIN_URL" in INSTALL, "the drop-in sets KIRRA_WORLD_EXPLAIN_URL")

    for unit in ("kirra-world-retention.service", "kirra-world-sighting-writer.service"):
        text = (HERE / unit).read_text()
        check(settings(text, "PrivateNetwork") == ["true"], f"{unit}: has no network")

    writer_unit = (HERE / "kirra-world-sighting-writer.service").read_text()
    check(settings(writer_unit, "StartLimitIntervalSec") == ["0"],
          "the per-batch drain is not start-rate limited")
    keeps = sorted(v for v in settings(writer_unit, "Environment") if "_KEEP_DAYS=" in v)
    check(keeps == ["KIRRA_WORLD_DONE_KEEP_DAYS=7", "KIRRA_WORLD_FAILED_KEEP_DAYS=30"],
          "the drain's archives are bounded by age", str(keeps))
    check("systemctl restart kirra-world-explain.service kirra-world-retention.service" in INSTALL,
          "a re-install restarts the running World services")

    path = (HERE / "kirra-world-sighting-writer.path").read_text()
    check(settings(path, "Unit") == ["kirra-world-sighting-writer.service"],
          "the .path unit activates only the writer")
    check(settings(path, "PathExistsGlob") == ["/var/lib/kirra/world/inbox/*.jsonl"],
          "the .path unit watches completed files only (*.jsonl, not *.part)")
    cond = "/etc/kirra/world/sighting_config.json"
    check(settings(path, "ConditionPathExists") == [cond], "the watch waits for the sighting config")

    # The drop-in must only ever touch the Mick units: never a safety unit.
    dropin_targets = set(re.findall(r'for mick in ([^;]+);', INSTALL))
    check(dropin_targets == {"kirra-mick kirra-mick-chat"}, "drop-ins target only the Mick units",
          str(dropin_targets))
    check("kirra-verifier" not in INSTALL, "install_world.sh never touches the verifier")
    check(not re.search(r"^\s*cp .*sighting_config\.json\s*$", INSTALL, re.M) and
          "> \"$CONFIG\"" not in INSTALL, "install_world.sh never writes the real sighting config")


# ----------------------------------------------------------------- drain ----


def run_drain(root: Path, writer: str, extra_env: dict[str, str] | None = None,
              drop: tuple[str, ...] = ()) -> subprocess.CompletedProcess:
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "KIRRA_WORLD_INBOX": str(root / "inbox"),
        "KIRRA_SIGHTING_WRITER_BIN": writer,
        "KIRRA_WORLD_DB": str(root / "world.sqlite"),
        "KIRRA_SIGHTING_CONFIG": str(root / "config.json"),
        "KIRRA_WORLD_DONE_KEEP_DAYS": "7",
        "KIRRA_WORLD_FAILED_KEEP_DAYS": "30",
    }
    env.update(extra_env or {})
    for key in drop:
        env.pop(key, None)
    return subprocess.run(["bash", str(DRAIN)], env=env, capture_output=True, text=True, timeout=120)


def archived(d: Path) -> list[Path]:
    """Files under d/<stamp>/, the drain's archive layout."""
    return sorted(p for p in d.glob("*/*") if p.is_file()) if d.exists() else []


def names(d: Path) -> list[str]:
    return sorted(p.name for p in archived(d))


def drain_with_stub() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "inbox").mkdir()
        stub = root / "stub_writer.sh"
        stub.write_text("#!/usr/bin/env bash\ngrep -q FAIL \"$1\" && exit 1\necho stub-ok \"$1\"\n")
        stub.chmod(0o755)

        r = run_drain(root, str(stub))
        check(r.returncode == 0, "drain: an empty inbox is a clean exit", r.stderr)

        (root / "inbox" / "a.jsonl").write_text("{}\n")
        time.sleep(0.01)
        (root / "inbox" / "b.jsonl").write_text("FAIL\n")
        (root / "inbox" / "c.jsonl.part").write_text("{}\n")

        r = run_drain(root, str(stub), drop=("KIRRA_SIGHTING_CONFIG",))
        check(r.returncode != 0, "drain: an incomplete environment refuses", r.stdout)
        check(sorted(p.name for p in (root / "inbox").iterdir()) == ["a.jsonl", "b.jsonl", "c.jsonl.part"],
              "drain: an incomplete environment moves nothing")

        r = run_drain(root, str(stub))
        check(r.returncode == 1, "drain: a failing file makes the drain exit non-zero", r.stderr)
        check(names(root / "done") == ["a.jsonl"], "drain: a written file moves to done/", str(names(root / "done")))
        check(names(root / "failed") == ["b.jsonl"], "drain: a refused file moves to failed/",
              str(names(root / "failed")))
        check(sorted(p.name for p in (root / "inbox").iterdir()) == ["c.jsonl.part"],
              "drain: a half-written .part file is left alone")
        check("b.jsonl failed" in r.stderr, "drain: the failure is named in the log", r.stderr)

        # Bad archive bounds refuse before anything moves.
        (root / "inbox" / "d.jsonl").write_text("{}\n")
        r = run_drain(root, str(stub), extra_env={"KIRRA_WORLD_DONE_KEEP_DAYS": "0"})
        check(r.returncode != 0 and (root / "inbox" / "d.jsonl").exists(),
              "drain: a non-positive keep-days refuses and moves nothing", r.stderr)


def drain_prunes_archives() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "inbox").mkdir()
        stub = root / "stub_writer.sh"
        stub.write_text("#!/usr/bin/env bash\nexit 0\n")
        stub.chmod(0o755)
        day = 86400
        now = time.time()
        aged = {
            "done/old": 8, "done/fresh": 2,
            "failed/old": 8, "failed/ancient": 31,
        }
        for rel, days in aged.items():
            d = root / rel
            d.mkdir(parents=True)
            (d / "x.jsonl").write_text("{}\n")
            os.utime(d, (now - days * day, now - days * day))
        r = run_drain(root, str(stub))
        check(r.returncode == 0, "prune: a drain with an empty inbox still runs", r.stderr)
        left = sorted(str(p.relative_to(root)) for p in root.glob("*/*") if p.is_dir())
        check(left == ["done/fresh", "failed/old"],
              "prune: done/ keeps 7 days, failed/ keeps 30 days", str(left))


def find_writer() -> str | None:
    rel = Path(os.environ.get("KIRRA_RELEASE_DIR", REPO / "target" / "release"))
    for p in (rel / "world_sighting_writer", REPO / "target" / "debug" / "world_sighting_writer"):
        if p.is_file() and os.access(p, os.X_OK):
            return str(p)
    return None


def drain_with_real_writer() -> None:
    writer = find_writer()
    if writer is None:
        print("  SKIP  drain with the real world_sighting_writer (no build found; "
              "cargo build --release -p kirra-world-sighting-writer)")
        return
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "inbox").mkdir()
        (root / "config.json").write_text((HERE / "world-sighting-config.example.json").read_text())
        seen = int(time.time() * 1000) - 1000
        record = {
            "label": "red cup", "x_m": 2.0, "y_m": 0.0, "score": 0.9, "seen_at_ms": seen,
            "pose": {"x_m": 0.0, "y_m": 0.0, "heading_rad": 0.0, "at_ms": seen,
                     "map": "r2-lab-v1", "frame": "map", "localization": "map_localized"},
        }
        line = json.dumps(record) + "\n"
        (root / "inbox" / "cups.jsonl").write_text(line)
        r = run_drain(root, writer)
        check(r.returncode == 0, "real writer: a valid file drains cleanly", r.stderr)
        check("recorded=1" in r.stdout, "real writer: the sighting is recorded", r.stdout)
        check(names(root / "done") == ["cups.jsonl"], "real writer: the file is archived under its own name")

        # Recovery: move the ACTUAL archived file back, with one new record
        # appended. Its committed line must be skipped (same path -> same
        # identity), and only the new line recorded.
        [first] = archived(root / "done")
        extra = dict(record, label="blue cup", x_m=0.0, y_m=3.5)
        extra["pose"] = dict(record["pose"])
        first.write_text(line + json.dumps(extra) + "\n")
        first.rename(root / "inbox" / "cups.jsonl")
        r = run_drain(root, writer)
        check(r.returncode == 0 and "recorded=1" in r.stdout and "lines=2" in r.stdout,
              "real writer: a moved-back archive re-records nothing already written", r.stdout)


def main() -> int:
    static_checks()
    drain_with_stub()
    drain_prunes_archives()
    drain_with_real_writer()
    failed = [r for r in RESULTS if not r[0]]
    for ok, name, detail in RESULTS:
        print(f"  {'PASS' if ok else 'FAIL'}  {name}")
        if not ok and detail:
            print(f"        {detail}")
    print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
