"""R2 controller discovery from the serial owner's observations (no serial I/O)."""
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import time

from doctor.core import detail, run_cmd
import motor_authority

NAME = "controller"
DESCRIPTION = "R2 controller identity and observed feedback capabilities"
DEFAULT, HEAVY, TIMEOUT_S = False, False, 20
STOCK_SHA = "86a436700c56ec682084365711e5303ab9cc738e423fa65e532c4c608ae41a1f"
LAB3 = {
    "9ac3c3235fb13bea269add548af2badcd7a7589c5390055091e41f6dfcc6072f",
    "e4003948d3c6694a54f980763f408d500d6f0830aac7573be4d7d3bc6876fe01",
    "5f97c65be211dcd491c937ca00291f5f5d80edb45a79238d15a4ea0b7e074183",
}
LIMIT = 256 * 1024
BANNER = b"Firmware Version: V3.6.5"
VERSION_REPLY = bytes.fromhex("ff fb 05 51 03 06 5f")


def regular_bytes(path):
    # Pin the inode before opening it for read: even a tty/FIFO supplied in
    # place of a capture must never be opened by Doctor.
    fd = os.open(path, os.O_PATH)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode) or st.st_size > LIMIT:
            raise ValueError("expected a regular capture at most 256 KiB")
        with open(f"/proc/self/fd/{fd}", "rb") as stream:
            data = stream.read(LIMIT + 1)
        if len(data) > LIMIT:
            raise ValueError("capture grew beyond size limit")
        return data
    finally:
        os.close(fd)


def stock_frames(data):
    """Count only complete, checksum-valid vendor TX frames."""
    encoders = 0
    version = False
    start = 0
    while (pos := data.find(b"\xff\xfb", start)) >= 0:
        start = pos + 2
        if pos + 3 > len(data):
            break
        size = data[pos + 2]
        frame = data[pos:pos + size + 2]
        if size < 3 or len(frame) != size + 2 or sum(frame[2:-1]) % 256 != frame[-1]:
            continue
        version |= frame == VERSION_REPLY
        encoders += int(frame[2:4] == b"\x13\x0d")
        start = pos + len(frame)
    return version, encoders


def bridge_session(data):
    """One owner transcript. A later failed or ambiguous handshake invalidates it."""
    lines = data.decode("ascii", errors="replace").splitlines()
    caps = [i for i, line in enumerate(lines) if line.startswith("CAPS ")]
    ready = [i for i, line in enumerate(lines) if line.startswith("READY ")]
    if len(caps) != 1 or len(ready) != 1 or ready[0] <= caps[0]:
        return None
    match = re.fullmatch(r"CAPS LAB3 boot=([1-9][0-9]*) attempt=([1-9][0-9]*)", lines[caps[0]])
    digest = lines[ready[0]].removeprefix("READY LAB3 ")
    if (not match or digest not in LAB3 or any(line.startswith(("STOP", "UNREADY")) for line in lines)
            or any(line.startswith("SAMPLE ") for line in lines[:ready[0]])):
        return None
    samples = 0
    last_us = -1
    for line in lines[ready[0] + 1:]:
        if line.startswith("SAMPLE "):
            fields = re.fullmatch(r"SAMPLE (\d+) (\d+) (-?\d+) (-?\d+) (ANCHOR|DELTA)", line)
            if not fields:
                return None
            seq, stamp, _, _, mode = fields.groups()
            if int(seq) != samples + 1 or int(stamp) <= last_us or mode != ("DELTA" if samples else "ANCHOR"):
                return None
            samples += 1
            last_us = int(stamp)
    return dict(digest=digest, boot=int(match[1]), attempt=int(match[2]), samples=samples)


def identify(data):
    if len(data) == LIMIT:
        if hashlib.sha256(data).hexdigest() == STOCK_SHA:
            return "stock V3.6.5", [], {"basis": "pinned full-flash digest"}
        # Flash can contain banners and protocol templates as constants.
        return "unknown", [], {}
    version, frames = stock_frames(data)
    banners = re.findall(rb"(?m)^Firmware Version: ([^\r\n]+)\r?$", data)
    bridge = bridge_session(data)
    if bridge and not (banners or version or frames):
        caps = ["authenticated READY"]
        if bridge["samples"] >= 2:
            caps.append("authenticated consecutive left/right encoder reports")
        return "LAB3", caps, bridge
    if b"CAPS LAB3" in data or b"READY LAB3" in data:
        return "unknown", [], {}
    if banners and set(banners) != {b"V3.6.5"}:
        return "unknown", [], {}
    if banners or version or frames >= 2:
        label = "stock V3.6.5" if banners else "stock-compatible (patch unknown)"
        caps = (["3.6 version reply"] if version else []) + (["four-channel encoder reports"] if frames >= 2 else [])
        return label, caps, {"basis": "firmware banner" if banners else "vendor TX frames", "encoder_frames": frames}
    return "unknown", [], {}


def owner(port):
    auth = motor_authority.collect(port)
    holders = auth["holders"]
    if len(holders) != 1:
        return None
    h = holders[0]
    if auth["verdict"] == "PASS" and auth["consumer_active"] and h.pid == auth["consumer_pid"]:
        kind = "stock consumer"
    elif Path(h.exe).name == "lab3_bridge" and auth["consumer_active"] is False:
        kind = "LAB3 bench bridge"
    elif "snapper_monitor.py" in map(os.path.basename, h.cmdline.split()[:3]) and auth["consumer_active"] is False:
        kind = "Snapper monitor"
    else:
        return None
    # PID + kernel start time distinguish reuse; device inode catches re-enumeration.
    proc = Path("/proc", str(h.pid), "stat").read_text().rsplit(")", 1)[1].split()
    dev = os.stat(port)
    return kind, h.pid, int(proc[1]), int(proc[19]), dev.st_dev, dev.st_ino


def active_log(parent):
    matches = []
    for fd in Path(f"/proc/{parent}/fd").iterdir():
        try:
            name = Path(os.readlink(fd)).name
        except FileNotFoundError:
            continue
        if re.fullmatch(r"attempt-\d+\.log|bridge\.log|paced\.log|offset-\d+\.log", name):
            matches.append(fd)
    return matches[0] if len(matches) == 1 else None


def stock_rx():
    # rclpy is optional; use an independent context and a bounded volatile subscription.
    try:
        from diagnostic_msgs.msg import DiagnosticArray
        import rclpy
        from rclpy.context import Context
        from rclpy.qos import qos_profile_sensor_data
        from rclpy.signals import SignalHandlerOptions
    except ImportError:
        return False
    observations = []

    def receive(msg):
        for status in msg.status:
            if (status.hardware_id != "stock_r2_uart" or status.name != "R2 encoder receiver"
                    or status.level not in (0, b"\x00")):
                continue
            values = {v.key: v.value for v in status.values}
            try:
                reports, stamp = int(values["reports"]), int(values["last_rx_monotonic_ns"])
                for i in range(1, 5):
                    int(values[f"m{i}"])
            except (KeyError, ValueError):
                continue
            if reports > 0 and 0 <= time.monotonic_ns() - stamp < 250_000_000:
                observations.append((reports, stamp))

    ctx = Context()
    rclpy.init(args=[], context=ctx, signal_handler_options=SignalHandlerOptions.NO)
    try:
        node = rclpy.create_node("kirra_doctor_controller", context=ctx, enable_rosout=False,
                                 start_parameter_services=False)
        from rclpy.executors import SingleThreadedExecutor
        executor = SingleThreadedExecutor(context=ctx)
        try:
            executor.add_node(node)
            node.create_subscription(DiagnosticArray, "/kirra/r2/encoder_rx", receive, qos_profile_sensor_data)
            end = time.monotonic() + 4
            while time.monotonic() < end:
                executor.spin_once(timeout_sec=0.2)
                if len(observations) >= 2:
                    (a, t), (b, u) = observations[-2:]
                    endpoints = node.get_publishers_info_by_topic("/kirra/r2/encoder_rx")
                    if (b > a and u > t and len(endpoints) == 1
                            and endpoints[0].node_namespace == "/"
                            and endpoints[0].node_name == "kirra_motor_consumer"):
                        return True
        finally:
            executor.shutdown()
            node.destroy_node()
    finally:
        ctx.shutdown()
    return False


def snapper_report(pid):
    """The monitor's own authenticated session: published now, for the image it was told to expect."""
    argv = Path(f"/proc/{pid}/cmdline").read_bytes().decode().rstrip("\0").split("\0")
    option = {}
    for i, arg in enumerate(argv):
        name, equals, value = arg.partition("=")
        if name in ("--output-dir", "--robot-id", "--sha256"):
            option[name] = value if equals else argv[i + 1]
    path = Path(os.readlink(f"/proc/{pid}/cwd"), option["--output-dir"], option["--robot-id"] + ".json")
    report = json.loads(regular_bytes(path))
    age = time.time_ns() // 1_000_000 - (report["last_report_ms"] or 0)
    if (report["firmware"] != "Snapper" or report["monitoring"] is not True or not 0 <= age < 1000
            or report["session"]["digest"] != option["--sha256"]):
        raise ValueError("monitor has no live session")
    return report


def live_snapper(pid):
    a = snapper_report(pid)
    time.sleep(0.30)
    b = snapper_report(pid)
    if a["session"] != b["session"] or b["last_report_ms"] <= a["last_report_ms"]:
        raise ValueError("reports are not advancing")
    return "Snapper", b["capabilities"], dict(b["session"], version=b["firmware_version"], readings=b["readings"])


def live(port):
    who = owner(port)
    unknown = ("unknown", [], {})
    if who is None:
        return unknown
    kind, pid, parent, *_ = who
    if kind == "stock consumer":
        rc, invocation, _ = run_cmd(["systemctl", "show", "kirra-consumer.service", "-p", "InvocationID", "--value"], 1)
        banner = False
        if rc == 0 and re.fullmatch("[a-f0-9]{32}", invocation.strip()):
            rc, log, _ = run_cmd(["journalctl", "-b", "-q", "--no-pager", "-o", "cat",
                                   f"_SYSTEMD_INVOCATION_ID={invocation.strip()}", f"_PID={pid}",
                                   "--grep=^Firmware Version:", "-n", "2"], 2)
            banner = rc == 0 and set(log.splitlines()) == {BANNER.decode()}
        rx = stock_rx()
        if not rx:
            return unknown
        result = ("stock V3.6.5" if banner else "stock-compatible (patch unknown)",
                  ["four-channel encoder reports"], {"basis": "current invocation banner and ROS diagnostics" if banner else "ROS diagnostics"})
    elif kind == "Snapper monitor":
        try:
            result = live_snapper(pid)
        except (KeyError, IndexError, TypeError):
            return unknown
    else:
        fd = active_log(parent)
        if fd is None:
            return unknown
        a = bridge_session(regular_bytes(fd))
        time.sleep(0.20)
        b = bridge_session(regular_bytes(fd))
        if not a or not b or any(a[k] != b[k] for k in ("digest", "boot", "attempt")) or b["samples"] < max(2, a["samples"] + 1):
            return unknown
        argv = Path(f"/proc/{pid}/cmdline").read_bytes().rstrip(b"\0").split(b"\0")
        if len(argv) != 4 or argv[2:] != [str(b[k]).encode() for k in ("boot", "attempt")]:
            return unknown
        result = ("LAB3", ["authenticated READY", "authenticated consecutive left/right encoder reports"], b)
    return result if owner(port) == who else unknown


def run(ctx):
    capture = ctx["env"].get("KIRRA_R2_CONTROLLER_CAPTURE")
    scope = "saved capture" if capture else "live"
    try:
        identity, caps, evidence = (identify(regular_bytes(capture)) if capture else
                                    live(ctx["robot_env"].get("KIRRA_MOTOR_PORT", "/dev/myserial")))
    except (OSError, ValueError, RuntimeError):
        identity, caps, evidence = "unknown", [], {}
    info = f"{scope}: {identity}"
    if identity == "LAB3":
        info += f" (boot {evidence['boot']}, attempt {evidence['attempt']}, SHA-256 {evidence['digest']})"
    elif identity == "Snapper":
        volts, imu = evidence["readings"]["battery_v"], evidence["readings"]["imu"]
        info += (f" {evidence['version']} (boot {evidence['boot']}, attempt {evidence['attempt']}, SHA-256 "
                 f"{evidence['digest']}); battery {'no reading' if volts is None else f'{volts:.1f} V'}; "
                 f"motion sensor {imu}")
    elif "basis" in evidence:
        info += f" ({evidence['basis']})"
    info += "; motor actuation and steering untested"
    details = [detail("R2 firmware", "UNKNOWN" if identity == "unknown" else "PASS", info)]
    details.extend(detail("observed capability", "PASS", cap) for cap in caps)
    return {"details": details, "metadata": {"scope": scope, "firmware": identity,
            "verified_capabilities": caps, "evidence": evidence,
            "untested_capabilities": ["motor actuation", "steering"]}}
