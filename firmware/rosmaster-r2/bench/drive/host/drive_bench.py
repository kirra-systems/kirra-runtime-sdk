#!/usr/bin/env python3
"""Read the board, or pulse one R2 motor or servo through the drive bench image, wheels up.

    python3 drive_bench.py identify     --sha256 DIGEST --provision FILE
    python3 drive_bench.py motor M1 440 --sha256 DIGEST --provision FILE --ms 300
    python3 drive_bench.py servo S1 1500 --sha256 DIGEST --provision FILE --ms 500

Motor values are permille of full duty (-550..550). Servo values are
microseconds (1200..1800). The board enforces both limits and a one second
maximum by itself. See bench/README.md for the procedure.
"""
import argparse
import fcntl
import hashlib
import hmac
import os
import select
import struct
import subprocess
import sys
import termios
import time

HELLO, CAPABILITIES, MOTION, ACK, DIAGNOSTICS = 1, 2, 16, 17, 36
ROBOT_STATE = 32
AUTH, RESPONSE = 4, 2
RESULTS = {0: "accepted", 1: "malformed", 2: "out of limits", 3: "busy, try again", 4: "stop key pressed, reset the board"}
IMU_STATES = ("starting", "waking", "running", "absent", "misconfigured", "frozen")
SAFETY_STATES = ("boot", "self_test", "standby", "armed", "active", "controlled_stop", "fault_latched", "firmware_update")
FAULTS = ("emergency_stop", "command_timeout", "brownout", "battery_undervoltage", "battery_overcurrent",
          "motor_overtemperature", "control_deadline_missed", "encoder_implausible", "motor_runaway",
          "steering_implausible", "imu_invalid", "communication_corrupt", "configuration_invalid",
          "watchdog_precursor", "self_test_failed")
TARGETS = {"M1": 1, "M4": 2, "S1": 3, "S2": 4, "S3": 5, "S4": 6}


class BenchError(Exception):
    pass


def crc32c(data):
    crc = 0xFFFFFFFF
    for byte in data:
        crc ^= byte
        for _ in range(8):
            crc = crc >> 1 ^ (0x82F63B78 if crc & 1 else 0)
    return crc ^ 0xFFFFFFFF


def cobs_encode(data):
    out = bytearray()
    for block in bytes(data).split(b"\0"):
        while len(block) >= 254:
            out += b"\xff" + block[:254]
            block = block[254:]
        out += bytes([len(block) + 1]) + block
    return bytes(out)


def cobs_decode(data):
    out, at = bytearray(), 0
    while at < len(data):
        code = data[at]
        if code == 0 or at + code > len(data):
            raise BenchError("bad COBS")
        out += data[at + 1:at + code]
        at += code
        if code != 0xFF and at < len(data):
            out.append(0)
    return bytes(out)


def mac(key, *parts):
    return hmac.new(key, b"".join(parts), hashlib.sha256).digest()


def pack(kind, sequence, payload, key, flags=0):
    body = struct.pack("<HBBBBHIQ", 0x3252, 1, 0, kind, flags | AUTH, len(payload) + 16, sequence, 0)
    body += payload
    body += mac(key, body)[:16]
    return cobs_encode(body + struct.pack("<I", crc32c(body))) + b"\0"


def unpack(wire, key):
    """(kind, sequence, payload) of an authentic frame, or None."""
    try:
        raw = cobs_decode(wire[:-1])
    except BenchError:
        return None
    if len(raw) < 40 or struct.unpack("<I", raw[-4:])[0] != crc32c(raw[:-4]):
        return None
    magic, major, _, kind, flags, length, sequence, _ = struct.unpack("<HBBBBHIQ", raw[:20])
    if (magic, major) != (0x3252, 1) or not flags & AUTH or length != len(raw) - 24:
        return None
    if not hmac.compare_digest(mac(key, raw[:-20])[:16], raw[-20:-4]):
        return None
    return kind, sequence, raw[20:-20]


def load_key(path):
    with open(path, "rb") as source:
        record = source.read(72)
    if len(record) != 72 or record[:8] != b"KR2KEY01" or hashlib.sha256(record[:40]).digest() != record[40:]:
        raise BenchError("not a valid board provision record")
    return record[8:40]


class SerialPort:
    def __init__(self, path):
        self.fd = os.open(path, os.O_RDWR | os.O_NOCTTY)
        try:
            fcntl.ioctl(self.fd, termios.TIOCEXCL)
            fcntl.flock(self.fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            attrs = termios.tcgetattr(self.fd)
            attrs[0] = attrs[1] = attrs[3] = 0
            attrs[2] = termios.CS8 | termios.CREAD | termios.CLOCAL  # no HUPCL: keep DTR still
            attrs[4] = attrs[5] = termios.B115200
            attrs[6][termios.VMIN], attrs[6][termios.VTIME] = 0, 0
            termios.tcsetattr(self.fd, termios.TCSANOW, attrs)
            termios.tcflush(self.fd, termios.TCIFLUSH)
        except BaseException:
            os.close(self.fd)
            raise

    def write(self, data):
        while data:
            data = data[os.write(self.fd, data):]

    def read(self, timeout):
        if select.select([self.fd], [], [], timeout)[0]:
            return os.read(self.fd, 256)
        return b""

    def close(self):
        os.close(self.fd)


class Board:
    def __init__(self, port, root, digest):
        self.port, self.root, self.digest = port, root, digest
        self.buffer = bytearray()
        self.up = self.down = None
        self.sequence = 2
        self.version = self.latest = None
        self.bench = False
        self.features = 0

    def frames(self, seconds):
        until = time.monotonic() + seconds
        while (left := until - time.monotonic()) > 0:
            self.buffer += self.port.read(min(left, 0.05))
            while 0 in self.buffer:
                end = self.buffer.index(0) + 1
                wire = bytes(self.buffer[:end])
                del self.buffer[:end]
                yield wire

    def connect(self, attempts=3, wait=1.5):
        for _ in range(attempts):
            nonce = os.urandom(16)
            hello = pack(HELLO, 1, nonce + struct.pack("<IIBBH", 0x4B524231, 0, 1, 1, 192), self.root)
            self.port.write(b"\0" + hello)
            for wire in self.frames(wait):
                caps = unpack(wire, self.root)
                if caps and caps[0] == CAPABILITIES and caps[2][4:20] == nonce:
                    return self.finish(hello, wire, caps[2])
        raise BenchError("no answer from the board")

    def finish(self, hello, wire, caps):
        if caps[:4] != b"SNPR":
            raise BenchError(f"this is {caps[:4]!r}, not a Snapper board")
        boot, attempt = struct.unpack("<II", caps[36:44])
        proof = mac(self.root, b"R2CP-SNPR-MCU-NONCE", caps[36:44], caps[4:20])[:16]
        if caps[20:36] != proof:
            raise BenchError("board nonce does not verify")
        if caps[52:84] != self.digest:
            raise BenchError(f"wrong image on the board: {caps[52:84].hex()}")
        self.features = caps[44]
        self.bench = bool(caps[44] & 3)  # it runs timed pulses
        self.version = f"{caps[50]}.{caps[49]}.{caps[48]}"
        prk = mac(caps[4:36], self.root)
        self.up = mac(prk, b"R2CP-SBC-TO-MCU-V1\x01")
        self.down = mac(prk, b"R2CP-MCU-TO-SBC-V1\x01")
        transcript = hashlib.sha256(hello + wire).digest()
        self.port.write(pack(HELLO, 2, b"HFIN" + transcript, self.up))
        for wire in self.frames(1.5):
            reply = unpack(wire, self.down)
            if reply and reply[2] == b"MFIN" + transcript:
                return boot, attempt
        raise BenchError("handshake not confirmed")

    def pulse(self, target, value, duration):
        self.sequence += 1
        body = b"BPR1" + struct.pack("<BBhHH", target, 0, value, duration, 0)
        self.port.write(pack(MOTION, self.sequence, body, self.up))
        return self.sequence

    def telemetry(self, wire):
        """The readings in an authentic report, or None for any other frame."""
        got = unpack(wire, self.down)
        if got and got[0] == ROBOT_STATE:
            return robot_state(got[2])
        if not got or got[0] != DIAGNOSTICS or got[2][:4] != b"SNT1" or len(got[2]) != 36:
            return None
        body = got[2]
        left, right, active, imu, remaining, millivolts, who, valid = struct.unpack("<iiBBHHBB", body[4:20])
        axes = struct.unpack("<7h", body[20:34])
        return dict(
            counts=(left, right), active=active, remaining_ms=remaining,
            stop_key=bool(body[34]),
            battery_v=None if millivolts == 0xFFFF else millivolts / 1000,
            imu=IMU_STATES[imu] if imu < len(IMU_STATES) else "unknown", imu_who_am_i=who,
            acceleration=tuple(a / 100 for a in axes[:3]) if valid else None,
            rotation=tuple(a / 1000 for a in axes[3:6]) if valid else None,
            temperature_c=axes[6] / 100 if valid else None)

    def watch(self, seconds, sequence=None):
        """Wheel counts before and after, and the reply to sequence."""
        first = last = result = None
        for wire in self.frames(seconds):
            report = self.telemetry(wire)
            if report:
                self.latest = report
                last = report["counts"]
                first = first or last
                continue
            got = unpack(wire, self.down)
            if got and got[0] == ACK and struct.unpack("<I", got[2][4:8])[0] == sequence:
                result = got[2][8]
        return first, last, result


def robot_state(body):
    """Readings of the driving firmware (docs/PROTOCOL.md, ROBOT_STATE), or None."""
    if len(body) != 32 or body[0] != 1 or body[1] >= len(SAFETY_STATES):
        return None
    (_, state, flags, active, latched, left, right, left_mm_s, right_mm_s, millivolts, steering, command_age,
     _) = struct.unpack("<BBHIIiihhHhHH", body)
    faults = active | latched
    names = [FAULTS[bit] if bit < len(FAULTS) else f"fault_{bit}" for bit in range(32) if faults >> bit & 1]
    return dict(
        counts=(left, right), active=0, remaining_ms=0,
        stop_key="emergency_stop" in names,
        battery_v=None if millivolts == 0xFFFF else millivolts / 1000,
        imu="unknown" if "imu_invalid" in names else "running",
        acceleration=None, rotation=None, temperature_c=None,
        state=SAFETY_STATES[state], faults=names, actuation_locked=bool(flags & 1),
        speed_mps=None if -32768 in (left_mm_s, right_mm_s) else (left_mm_s + right_mm_s) / 2000,
        steering_rad=None if steering == -32768 else steering / 1000,
        command_age_ms=None if command_age == 0xFFFF else command_age)


def run(board, target, value, duration):
    _, before, _ = board.watch(0.3)
    if before is None:
        raise BenchError("no wheel reports")
    sequence = board.pulse(target, value, duration)
    try:
        _, after, result = board.watch(duration / 1000 + 0.5, sequence)
    except BaseException:
        board.pulse(0, 0, 0)
        raise
    if result is None:
        raise BenchError("the board did not answer the pulse")
    print(f"Board: {RESULTS.get(result, result)}")
    if after is None:
        raise BenchError("wheel reports stopped")
    print(f"M1 encoder {after[0] - before[0]:+d}   M4 encoder {after[1] - before[1]:+d}")
    return result


def require_consumer_stopped():
    state = subprocess.run(["systemctl", "is-active", "kirra-consumer.service"],
                           capture_output=True, text=True).stdout.strip()
    if state not in ("inactive", "failed"):
        raise BenchError(f"kirra-consumer.service is {state or 'unknown'}; stop it first")


def describe(report):
    lines = [f"Wheel counts: M1, M4 = {report['counts']}"]
    volts = report["battery_v"]
    lines.append("Battery: no reading" if volts is None else f"Battery: {volts:.2f} V (compare with a multimeter)")
    if "state" in report:
        lines.append(f"Motion sensor: {'OK' if report['imu'] == 'running' else 'not working'}")
        lines.append(f"Safety state: {report['state']}, faults: {', '.join(report['faults']) or 'none'}")
        lines.append(f"Motors and steering: {'locked in this firmware' if report['actuation_locked'] else 'enabled'}")
    else:
        lines.append(f"Motion sensor: {report['imu']}, chip id {report['imu_who_am_i']:#04x} (expected 0xea)")
    lines.append(f"Stop key: {'pressed, reset the board to continue' if report['stop_key'] else 'not pressed'}")
    if report["acceleration"]:
        lines.append("  acceleration m/s2 x {:.2f}  y {:.2f}  z {:.2f}".format(*report["acceleration"]))
        lines.append("  rotation rad/s    x {:.3f}  y {:.3f}  z {:.3f}".format(*report["rotation"]))
        lines.append(f"  temperature {report['temperature_c']:.1f} C")
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="action", required=True)
    for name in ("identify", "motor", "servo"):
        one = sub.add_parser(name)
        if name != "identify":
            one.add_argument("target", choices=[t for t in TARGETS if t[0] == name[0].upper()])
            one.add_argument("value", type=int)
            one.add_argument("--ms", type=int, default=300)
        one.add_argument("--port", default="/dev/myserial")
        one.add_argument("--sha256", required=True, help="SHA-256 of the image you flashed")
        one.add_argument("--provision", required=True, help="this board's provision record")
    args = parser.parse_args()
    require_consumer_stopped()
    digest = bytes.fromhex(args.sha256)
    if args.action != "identify" and input("Wheels off the ground and clear? Type WHEELS UP: ") != "WHEELS UP":
        raise BenchError("cancelled")
    port = SerialPort(args.port)
    try:
        board = Board(port, load_key(args.provision), digest)
        boot, attempt = board.connect()
        image = "drive bench image" if board.bench else "driving firmware"
        print(f"Connected: Snapper {board.version} {image}, boot {boot}, attempt {attempt}")
        if args.action != "identify":
            if not board.bench:
                raise BenchError("this board runs the driving firmware; pulses need the drive bench image")
            return run(board, TARGETS[args.target], args.value, args.ms)
        _, counts, _ = board.watch(0.5)
        if counts is None:
            raise BenchError("no reports from the board")
        print(describe(board.latest))
        return 0
    finally:
        port.close()


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (BenchError, OSError, ValueError) as error:
        sys.exit(f"STOP: {error}")
