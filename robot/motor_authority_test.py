#!/usr/bin/env python3
"""Host tests for serial-authority detection (`motor_authority.py`).

Every case below is a real state observed or reachable on the live R2, driven
through the PURE decision functions with injected data — no serial port, no
systemd, no /proc, no robot.

The ten required states plus the four live false positives that motivated the
rewrite. Cases 7-10 are the important ones: each is a process that the OLD
name-based matcher flagged as a vendor motor base and that the new logic must
ignore, because none of them holds the motor device.
"""
from __future__ import annotations

import os
import sys
import tempfile
from unittest.mock import patch
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import motor_authority as authority
from doctor.modules import devices
from motor_authority import (  # noqa: E402
    FAIL, MOTOR_BASE_SIGNATURES, PASS, Holder, classify, is_motor_base,
    parse_active_state, parse_lsof_pids, parse_mainpid, resolve_device,
    verdict_for,
)

_FAILURES: list[str] = []


def check(cond, msg):
    if not cond:
        _FAILURES.append(msg)
        print(f"  FAIL: {msg}", file=sys.stderr)


CONSUMER = 4242
VENDOR = 9001


def _consumer(pid=CONSUMER):
    return Holder(pid, "/usr/bin/python3",
                  "python3 /opt/kirra/robot/kirra_motor_consumer.py", "python3")


def _vendor(pid=VENDOR):
    return Holder(pid, "/usr/bin/python3",
                  "python3 /home/jetson/yahboomcar_ros2_ws/rosmaster_main.py", "python3")


# ── the ten required states ──────────────────────────────────────────────────

def test_1_consumer_is_sole_opener_passes():
    v, summary, _ = classify([_consumer()], CONSUMER, True)
    check(v == PASS, f"sole consumer must PASS, got {v}: {summary}")
    check(str(CONSUMER) in summary, f"the summary must name the pid: {summary}")


def test_2_consumer_plus_vendor_both_open_fails():
    v, summary, ev = classify([_consumer(), _vendor()], CONSUMER, True)
    check(v == FAIL, f"a shared port must FAIL, got {v}")
    check(str(VENDOR) in summary, f"the summary must name the intruder: {summary}")
    check(any(str(VENDOR) in e for e in ev), "the evidence must list the intruder")


def test_3_vendor_is_sole_opener_fails():
    v, summary, _ = classify([_vendor()], CONSUMER, True)
    check(v == FAIL, f"vendor-only must FAIL, got {v}")
    check("NOT" in summary or "not" in summary,
          f"the summary must say the consumer does not hold it: {summary}")


def test_4_no_opener_and_consumer_inactive_is_reported_pass():
    v, summary, _ = classify([], None, False)
    check(v == PASS, f"nothing running, nothing held → PASS, got {v}")
    check("not active" in summary, f"and it must SAY so: {summary}")


def test_5_no_opener_while_consumer_claims_active_fails():
    """The dangerous silent state: systemd says active, but the process holds
    no fd — so the chokepoint everyone assumes is simply not there."""
    v, summary, _ = classify([], CONSUMER, True)
    check(v == FAIL, f"active-but-holding-nothing must FAIL, got {v}")
    check("holds no handle" in summary, f"and be actionable: {summary}")


def test_6_symlink_and_underlying_tty_resolve_to_one_device(tmp=None):
    import os
    import tempfile
    with tempfile.TemporaryDirectory() as d:
        tty = os.path.join(d, "ttyUSB1")
        link = os.path.join(d, "myserial")
        open(tty, "w").close()
        os.symlink(tty, link)
        check(resolve_device(link) == resolve_device(tty),
              "the symlink and its target must resolve equal")
        check(resolve_device(link) == os.path.realpath(tty), "resolve to the real tty")


def test_7_lidar_in_a_vendor_workspace_is_ignored():
    """The live kill. The YDLIDAR driver lives under ~/yahboomcar_ros2_ws and
    was killed by the old matcher. It is a SENSOR."""
    exe = "/home/jetson/yahboomcar_ros2_ws/install/ydlidar_ros2_driver/lib/ydlidar_ros2_driver_node"
    check(not is_motor_base(exe, "ydlidar_ros2_driver_node --ros-args"),
          "a lidar in a vendor workspace must NOT be a motor base")


def test_8_avahi_hostname_is_ignored():
    """`avahi-daemon: running [yahboom.local]` — a hostname, not a process."""
    check(not is_motor_base("/usr/sbin/avahi-daemon",
                            "avahi-daemon: running [yahboom.local]"),
          "the mDNS hostname must NOT be a motor base")


def test_9_ollama_with_a_vendor_path_is_ignored():
    """The live disable. ollama.service merely had the workspace on PATH."""
    check(not is_motor_base("/usr/local/bin/ollama", "ollama serve"),
          "ollama must NOT be a motor base")
    check(not is_motor_base(
        "/usr/local/bin/ollama",
        "PATH=/home/jetson/yahboomcar_ros2_ws/install/bin:/usr/bin ollama serve"),
        "a vendor workspace on PATH must NOT make ollama a motor base")


def test_10_oled_service_is_ignored():
    check(not is_motor_base("/home/jetson/yahboomcar_ros2_ws/oled_node",
                            "python3 oled_display.py"),
          "the OLED display must NOT be a motor base")


# ── the positive control: a real motor base IS still recognised ──────────────

def test_a_real_rosmaster_base_is_still_recognised():
    check(is_motor_base("/usr/bin/python3",
                        "python3 /home/jetson/yahboomcar_ros2_ws/rosmaster_main.py"),
          "rosmaster_main.py must still match")
    check(is_motor_base("/usr/bin/python3", "python3 -m Rosmaster_Lib.driver"),
          "Rosmaster_Lib must still match")
    check(is_motor_base("/opt/ros/humble/lib/ros_robot_controller/node", "ros_robot_controller"),
          "ros_robot_controller must still match")


def test_every_signature_names_a_program_not_a_vendor_or_workspace():
    """The rule that keeps this from regressing: a bare vendor name is not a
    signature. `yahboom` alone matched a hostname, a lidar, an OLED and a PATH."""
    for sig in MOTOR_BASE_SIGNATURES:
        check(sig.lower() not in ("yahboom", "yahboomcar", "rosmaster"),
              f"{sig!r} is a vendor/workspace name, not a program — too broad")
        check(len(sig) >= 8, f"{sig!r} is short enough to match incidentally")


def test_non_vacuity_the_old_broad_pattern_would_have_matched_all_four():
    """Proof the new logic actually changed something: the OLD pattern matches
    every one of the four live false positives; the NEW one matches none."""
    import re
    old = re.compile(
        r"rosmaster_main|Rosmaster_Lib|yahboom|Yahboom|ros_robot_controller"
        r"|handsfree|bringup.*rosmaster|start_ros\.sh")
    live_false_positives = [
        ("/usr/local/bin/ollama",
         "PATH=/home/jetson/yahboomcar_ros2_ws/install/bin ollama serve"),
        ("/home/jetson/yahboomcar_ros2_ws/install/ydlidar_ros2_driver/lib/ydlidar_ros2_driver_node",
         "ydlidar_ros2_driver_node --ros-args"),
        ("/home/jetson/yahboomcar_ros2_ws/oled_node", "python3 oled_display.py"),
        ("/usr/sbin/avahi-daemon", "avahi-daemon: running [yahboom.local]"),
    ]
    for exe, cmd in live_false_positives:
        check(bool(old.search(f"{exe} {cmd}")),
              f"the OLD pattern should have matched (non-vacuity): {exe}")
        check(not is_motor_base(exe, cmd),
              f"the NEW check must NOT match: {exe}")


# ── systemd / lsof parsing ───────────────────────────────────────────────────

def test_mainpid_and_active_state_parse():
    out = "MainPID=4242\nActiveState=active\n"
    check(parse_mainpid(out) == 4242, "MainPID must parse")
    check(parse_active_state(out) == "active", "ActiveState must parse")
    check(parse_mainpid("MainPID=0\nActiveState=inactive\n") is None,
          "MainPID=0 means not running → None, not pid 0")
    check(parse_active_state("MainPID=0\nActiveState=inactive\n") == "inactive", "inactive")
    check(parse_mainpid("") is None, "empty output → None, not a crash")
    check(parse_mainpid("MainPID=garbage\n") is None, "garbage → None")


def test_lsof_pid_parsing_is_tolerant():
    check(parse_lsof_pids("4242\n9001\n") == [4242, 9001], "two pids")
    check(parse_lsof_pids("") == [], "no output → no holders")
    check(parse_lsof_pids("lsof: WARNING\n4242\n") == [4242],
          "a warning line must not invent a holder")


# ── the rendered result ──────────────────────────────────────────────────────

def test_missing_device_is_its_own_failure():
    r = verdict_for("/dev/myserial", "/dev/myserial", [], CONSUMER, True, exists=False)
    check(r["verdict"] == FAIL, "a missing device must FAIL")
    check("does not exist" in r["summary"], f"and say why: {r['summary']}")


def test_verdict_carries_the_evidence_a_operator_needs():
    r = verdict_for("/dev/myserial", "/dev/ttyUSB1", [_consumer()], CONSUMER, True)
    check(r["verdict"] == PASS, "the live good state must PASS")
    check(r["resolved"] == "/dev/ttyUSB1", "the resolved device must be carried")
    check(r["consumer_pid"] == CONSUMER, "the consumer pid must be carried")
    check(any("4242" in e for e in r["evidence"]), "evidence must name the holder")


def _doctor_snapshot(states, scans, mode=0o600):
    """Run the Doctor check with real paths and scripted systemd/holder observations."""
    with tempfile.TemporaryDirectory() as directory:
        tty = Path(directory) / "ttyUSB2"
        tty.touch(mode=0o600)
        tty.chmod(mode)
        port = tty.with_name("myserial")
        port.symlink_to(tty)
        with patch.object(authority, "consumer_state", side_effect=states) as state, \
                patch.object(authority, "find_holder_pids", side_effect=scans) as scan:
            row = devices._motor_detail(str(port))
        assert state.call_count == len(states) and scan.call_count == len(scans)
        assert all(call.args[0] == str(tty) for call in scan.call_args_list)
        assert str(tty) in row["info"]
        return row


def test_consumer_restart_discards_first_scan_and_rechecks_new_pid():
    old, new = (774, "active"), (1074521, "active")
    row = _doctor_snapshot([old, new, new, new], [([VENDOR], None), ([new[0]], None)])
    assert row["status"] == PASS and str(new[0]) in row["info"]
    assert str(VENDOR) not in row["info"]


def test_consumer_changes_during_retry_is_unknown():
    old, new, latest = (774, "active"), (1074521, "active"), (1074522, "active")
    row = _doctor_snapshot([old, new, new, latest], [([], None), ([new[0], VENDOR], None)])
    assert row["status"] == authority.UNKNOWN and "retry" in row["info"]
    assert str(new[0]) in row["info"] and str(latest[0]) in row["info"]
    assert "fix" not in row


def test_stable_consumer_reports_who_holds_the_port():
    stable = [(CONSUMER, "active")] * 2
    for holders, verdict in (([CONSUMER], PASS), ([], FAIL), ([CONSUMER, VENDOR], FAIL)):
        row = _doctor_snapshot(stable, [(holders, None)])
        assert row["status"] == verdict
        assert all(str(pid) in row["info"] for pid in holders)


def test_unknown_systemd_identity_and_partial_scan():
    for state in ((None, "unknown"), (None, "active"), (CONSUMER, "activating")):
        row = _doctor_snapshot([state] * 2, [([], None)])
        assert row["status"] == authority.UNKNOWN and "identity" in row["info"]
    stable = [(CONSUMER, "active")] * 2
    for holders, verdict in (([], authority.UNKNOWN), ([CONSUMER], authority.UNKNOWN),
                             ([VENDOR], FAIL)):
        row = _doctor_snapshot(stable, [(holders, "permission denied")])
        assert row["status"] == verdict
    row = _doctor_snapshot(stable, [PermissionError("proc unavailable")])
    assert row["status"] == authority.UNKNOWN and "proc unavailable" in row["info"]


def test_two_distinct_holders_fail_even_without_service_identity():
    state = [(None, "unknown")] * 2
    for gap in (None, "partial scan"):
        row = _doctor_snapshot(state, [([CONSUMER, VENDOR], gap)])
        assert row["status"] == FAIL and "multiple" in row["info"]
    for holders in ([CONSUMER], [CONSUMER, CONSUMER]):
        row = _doctor_snapshot(state, [(holders, None)])
        assert row["status"] == authority.UNKNOWN


def test_transitional_service_with_stable_pid_flags_only_confirmed_competition():
    for phase in ("activating", "deactivating"):
        state = [(CONSUMER, phase)] * 2
        row = _doctor_snapshot(state, [([VENDOR], "partial scan")])
        assert row["status"] == FAIL and str(VENDOR) in row["info"]
        row = _doctor_snapshot(state, [([CONSUMER], None)])
        assert row["status"] == authority.UNKNOWN


def test_unclear_ownership_still_fails_known_bad_mode():
    row = _doctor_snapshot([(None, "unknown")] * 2, [([], None)], mode=0o666)
    assert row["status"] == FAIL and "0666" in row["info"]


def test_idle_port_reports_no_owner():
    row = _doctor_snapshot([(None, "inactive")] * 2, [([], None)])
    assert row["status"] == PASS and "no process holds" in row["info"]


def test_inaccessible_consumer_fds_are_incomplete_even_without_lsof():
    with patch.object(os, "listdir", side_effect=[[str(CONSUMER)], PermissionError(13, "denied")]), \
            patch.object(authority.subprocess, "run", side_effect=FileNotFoundError):
        pids, gap = authority.find_holder_pids("/dev/ttyUSB2", CONSUMER)
    assert not pids and str(CONSUMER) in gap


def test_unreadable_pid_owner_keeps_previously_observed_holder():
    tty = "/dev/ttyUSB2"
    with patch.object(os, "listdir", side_effect=[[str(VENDOR), "321"], ["3"],
                                                 PermissionError(13, "denied")]), \
            patch.object(os, "readlink", return_value=tty), \
            patch.object(os, "stat", side_effect=PermissionError(13, "denied")), \
            patch.object(authority.subprocess, "run", side_effect=FileNotFoundError):
        pids, gap = authority.find_holder_pids(tty, CONSUMER)
    assert pids == [VENDOR] and "321" in gap
    row = _doctor_snapshot([(CONSUMER, "active")] * 2, [(pids, gap)])
    assert row["status"] == FAIL and str(VENDOR) in row["info"]


def test_port_alias_retargeted_during_restart_is_unknown():
    old, new = (774, "active"), (1074521, "active")
    with tempfile.TemporaryDirectory() as directory:
        first = Path(directory) / "ttyUSB2"
        second = first.with_name("ttyUSB3")
        first.touch()
        second.touch()
        alias = first.with_name("myserial")
        alias.symlink_to(first)

        def scan(target, pid):
            if pid == old[0]:
                alias.unlink()
                alias.symlink_to(second)
            return [], None

        with patch.object(authority, "consumer_state", side_effect=[old, new, new, new]), \
                patch.object(authority, "find_holder_pids", side_effect=scan):
            result = authority.collect(str(alias))
        assert result["verdict"] == authority.UNKNOWN
        assert "target changed" in result["summary"]
        assert str(first) in result["summary"] and str(second) in result["summary"]


def test_real_fd_seen_through_port_alias():
    # Exercise the Linux /proc reader using a pseudo-terminal; no robot needed.
    import pty
    master, slave = pty.openpty()
    try:
        with tempfile.TemporaryDirectory() as directory:
            alias = Path(directory) / "myserial"
            alias.symlink_to(os.ttyname(slave))
            with patch.object(authority, "consumer_state", return_value=(os.getpid(), "active")):
                result = authority.collect(str(alias))
            assert os.getpid() in [h.pid for h in result["holders"]]
            assert result["resolved"] == os.ttyname(slave)
    finally:
        os.close(slave)
        os.close(master)


def _run_all() -> int:
    tests = [v for k, v in sorted(globals().items())
             if k.startswith("test_") and callable(v)]
    print("motor_authority_test:")
    for t in tests:
        before = len(_FAILURES)
        t()
        print(f"  {'ok  ' if len(_FAILURES) == before else 'FAIL'} {t.__name__}")
    if _FAILURES:
        print(f"\n{len(_FAILURES)} check(s) FAILED", file=sys.stderr)
        return 1
    print(f"\nall {len(tests)} tests passed")
    return 0


if __name__ == "__main__":
    sys.exit(_run_all())
