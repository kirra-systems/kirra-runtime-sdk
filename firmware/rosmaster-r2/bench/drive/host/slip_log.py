#!/usr/bin/env python3
"""Measure how well the wheels' turn rate agrees with the gyro while you push the robot by hand.

    python3 slip_log.py record LOG.jsonl --provision FILE
    python3 slip_log.py report LOG.jsonl

It works with the drive bench image already on the board. It only listens: the port it
uses refuses to send anything except the connection handshake, so no motor or servo
command can leave this script. It also saves every lidar scan (/scan) of each push on the
same clock, for the lidar speed check. See bench/drive/SLIP.md for the procedure.
"""
import argparse
import collections
import json
import math
import select
import statistics
import sys
import threading
import time

import drive_bench as tool

DRIVE_BENCH_IMAGE = "e8e34c7fd239b7c4d19b76a2b5bb7c3232962cb6ed32b618e3a506fe13b74152"
RUNS = ("straight", "gentle left", "gentle right", "tight left", "tight right")

METRES_PER_COUNT = 0.209466 / 825  # both wheels, not yet confirmed (docs/HARDWARE_REFERENCE.md)
TRACK_M = 0.1911
# The encoder check proposed in issue #1592 item 7.
WINDOW_M = 0.30
LEAST_TRAVEL_M = 0.06
LIMIT = 0.17

REST_S = 3.0
SETTLE_S = 0.5  # after Enter, still counted as part of the push
STILL_COUNTS = 4
STILL_RAD_S = 0.03  # spread of the gyro at rest
DRIFT_RAD_S = 0.01  # change of its offset over one run
REPORT_S = (0.045, 0.060)  # the board reports about every 50 ms
SCAN_GAP_S = 0.25  # the lidar turns about 10 times a second
CLOCK_STEP_S = 0.005


class ListenOnlyPort:
    """A serial port that can send the handshake and nothing else."""

    def __init__(self, port):
        self._port = port
        self.read = port.read
        self.close = port.close

    def write(self, data):
        frames = [f for f in bytes(data).split(b"\0") if f]
        if len(frames) != 1 or tool.cobs_decode(frames[0])[4:5] != bytes([tool.HELLO]):
            raise tool.BenchError("refused: this tool only listens")
        self._port.write(data)

    def discard(self):
        """Drop what piled up while nobody was reading."""
        while self._port.read(0):
            pass


# Lidar -------------------------------------------------------------------

def scan_record(message, arrived, wall):
    """A LaserScan as plain data. Ranges are whole millimetres, 0 for no return.

    stamp is the driver's own time for the scan. arrived (the clock of the wheel reports)
    and wall (the clock of stamp) were read together, which ties the two clocks.
    """
    stamp = message.header.stamp.sec + message.header.stamp.nanosec / 1e9
    return dict(at=stamp - wall + arrived, arrived=arrived, wall=wall, stamp=stamp,
                angle_min=message.angle_min, angle_increment=message.angle_increment,
                time_increment=message.time_increment, scan_time=message.scan_time,
                range_min=message.range_min, range_max=message.range_max, frame=message.header.frame_id,
                ranges_mm=[round(r * 1000) if math.isfinite(r) and r > 0 else 0 for r in message.ranges])


class Lidar:
    """Collects /scan in the background. It only subscribes: it has no topic of its own."""

    def __init__(self):
        try:
            import rclpy
            from rclpy.signals import SignalHandlerOptions
            from rclpy.qos import qos_profile_sensor_data
            from sensor_msgs.msg import LaserScan
        except ImportError as error:
            raise tool.BenchError(f"ROS is not set up in this terminal ({error}). See SLIP.md") from None
        self._ros, self._scans = rclpy, collections.deque(maxlen=6000)
        rclpy.init(signal_handler_options=SignalHandlerOptions.NO)  # Ctrl-C stays ours
        self._node = rclpy.create_node("slip_log", enable_rosout=False, start_parameter_services=False)
        self._node.create_subscription(LaserScan, "/scan", self._keep, qos_profile_sensor_data)
        self._thread = threading.Thread(target=self._spin, daemon=True)
        self._thread.start()

    def _keep(self, message):
        self._scans.append(scan_record(message, time.monotonic(), time.time()))

    def _spin(self):
        try:
            self._ros.spin(self._node)
        except Exception:  # the ROS context was shut down
            pass

    def take(self):
        """Scans since the last call."""
        return [self._scans.popleft() for _ in range(len(self._scans))]

    def wait(self, seconds=5.0):
        until = time.monotonic() + seconds
        while not self._scans:
            if time.monotonic() > until:
                raise tool.BenchError("no /scan. Start the lidar driver and check ROS_DOMAIN_ID")
            time.sleep(0.05)

    def close(self):
        self._ros.shutdown()
        self._thread.join(2.0)


def lidar_problem(run):
    """Why this run's scans cannot be used with its wheel reports, or None."""
    scans, rows = run.get("scans"), run["samples"]
    if scans is None:
        return "not recorded"
    if len(scans) < 2:
        return "no scans"
    offsets = [s["wall"] - s["arrived"] for s in scans]
    if max(offsets) - min(offsets) > CLOCK_STEP_S:
        return "the computer's clock was adjusted during the run"
    if any(not -0.02 <= s["arrived"] - s["at"] <= 0.5 for s in scans):
        return "scan times do not match this computer's clock"
    times = [rows[0][0], *(s["at"] for s in scans), rows[-1][0]]
    gap = max(b - a for a, b in zip(times, times[1:]))
    if min(b - a for a, b in zip(times[1:-1], times[2:-1])) <= 0:
        return "scans repeated or out of order"
    if gap > SCAN_GAP_S:
        return f"no scan for {gap:.2f} s"
    if not any(any(s["ranges_mm"]) for s in scans):
        return "the scans are empty"
    return None


# Recording ---------------------------------------------------------------

def samples(board, seconds):
    """[host time, report number, left, right, gyro xyz, acceleration xyz] of each report."""
    for wire in board.frames(seconds):
        report = board.telemetry(wire)
        if not report:
            continue
        if report["active"]:
            raise tool.BenchError("the board says an actuator is on. Switch the robot off")
        if report["rotation"] is None:
            raise tool.BenchError(f"no gyro reading (motion sensor {report['imu']})")
        number = tool.unpack(wire, board.down)[1]
        yield [tool.time.monotonic(), number, *report["counts"], *report["rotation"], *report["acceleration"]]


def enter_pressed():
    if select.select([sys.stdin], [], [], 0)[0]:
        if not sys.stdin.readline():
            raise tool.BenchError("input closed")
        return True
    return False


def record_run(board, kind, say=print, finished=enter_pressed, lidar=None):
    """One run: still, pushed until finished() says so, still again."""
    say("  Hold it still...")
    if lidar:
        lidar.take()  # older than this run
    data = list(samples(board, REST_S))
    first = len(data)
    say(f"  PUSH: {kind}. Press Enter once it has stopped.")
    while not finished():
        data += samples(board, 0.1)
    say("  Hold it still...")
    data += samples(board, SETTLE_S)
    last = len(data)
    data += samples(board, REST_S)
    run = dict(kind=kind, moving=[first, last], samples=data)
    if lidar:
        run["scans"] = lidar.take()
    return run


# Analysis ----------------------------------------------------------------

def mean(values):
    return sum(values) / len(values)


def resting(rows):
    """(mean gyro xyz, mean acceleration xyz) of a period without motion."""
    if len(rows) < 20:
        raise ValueError("too few reports at rest")
    for column in (2, 3):
        if max(r[column] for r in rows) - min(r[column] for r in rows) > STILL_COUNTS:
            raise ValueError("a wheel moved during the rest")
    for column in (4, 5, 6):
        if max(r[column] for r in rows) - min(r[column] for r in rows) > 2 * STILL_RAD_S:
            raise ValueError("the robot moved during the rest")
    return [mean([r[c] for r in rows]) for c in (4, 5, 6)], [mean([r[c] for r in rows]) for c in (7, 8, 9)]


def mismatch(left, right, turn):
    """Disagreement as a share of the slower wheel's travel, as the proposed check computes it."""
    travel = min(abs(right - TRACK_M * turn), abs(left + TRACK_M * turn))
    return abs(right - left - TRACK_M * turn) / max(travel, LEAST_TRAVEL_M)


def analyse(run):
    """Figures for one run. ValueError when it cannot be used."""
    rows, (first, last) = run["samples"], run["moving"]
    offset, up = resting(rows[:first])
    after, _ = resting(rows[last:])
    gravity = math.sqrt(sum(a * a for a in up))
    if not 9.0 < gravity < 10.6:
        raise ValueError(f"gravity reads {gravity:.2f} m/s2")
    up = [a / gravity for a in up]  # so the sensor may be mounted any way round
    drift = sum((b - a) * u for a, b, u in zip(offset, after, up))
    if abs(drift) > DRIFT_RAD_S:
        raise ValueError(f"the gyro's offset changed by {drift:+.3f} rad/s")

    numbers = [r[1] for r in rows]
    if any(b - a not in (1, 2) for a, b in zip(numbers, numbers[1:])):
        raise ValueError("reports were lost")
    # The board sends no time, so its period comes from the whole run on the host's clock.
    period = (rows[-1][0] - rows[0][0]) / (numbers[-1] - numbers[0])
    if not REPORT_S[0] < period < REPORT_S[1]:
        raise ValueError(f"reports came every {period * 1000:.0f} ms, expected about 50")

    turns = [0.0]
    rates = [sum((r[4 + axis] - offset[axis]) * up[axis] for axis in range(3)) for r in rows]
    for i in range(1, len(rows)):
        turns.append(turns[-1] + (rates[i] + rates[i - 1]) / 2 * (numbers[i] - numbers[i - 1]) * period)

    def moved(a, b):
        return ((rows[b][2] - rows[a][2]) * METRES_PER_COUNT, (rows[b][3] - rows[a][3]) * METRES_PER_COUNT,
                turns[b] - turns[a])

    # Whole run, from the end of one rest to the start of the next.
    start, end = first - 1, min(last, len(rows) - 1)
    left, right, turn = moved(start, end)
    distance = (left + right) / 2
    if max(abs(left), abs(right)) < WINDOW_M:
        raise ValueError(f"pushed only {abs(distance):.2f} m, too short for one window")
    windows, base = [], start
    for i in range(start + 1, end + 1):
        step = moved(base, i)
        if max(abs(step[0]), abs(step[1])) >= WINDOW_M:
            windows.append(mismatch(*step))
            base = i
    seconds = (numbers[end] - numbers[start]) * period
    return dict(kind=run["kind"], distance=distance, turn=turn, seconds=seconds,
                radius=abs(distance / turn) if abs(turn) > 0.02 else math.inf,
                wheel_turn=(right - left) / TRACK_M, whole=mismatch(left, right, turn), windows=windows,
                offset=sum(o * u for o, u in zip(offset, up)), drift=drift)


def warnings(result):
    kind, turn, radius = result["kind"], result["turn"], result["radius"]
    found = []
    if result["distance"] < 0:
        found.append("pushed backward")
    if kind == "straight" and radius < 3:
        found.append("not straight")
    if kind != "straight":
        # Pushing backward swaps the direction of turn for the same steering.
        if (turn > 0) != (("left" in kind) == (result["distance"] > 0)):
            found.append("turned the other way")
        if "tight" in kind and radius > 0.45:
            found.append("not tight")
        if "gentle" in kind and not 0.45 <= radius < 3:
            found.append("not gentle")
    if abs(turn) > 0.5 and turn * result["wheel_turn"] < 0:
        found.append("WHEELS AND GYRO TURN OPPOSITE WAYS: check signs before using this")
    return found


def percent(value):
    return f"{100 * value:.1f}%"


def report(runs, say=print):
    """Prints every run and a summary for each kind. True when all runs could be used."""
    good = []
    for number, run in enumerate(runs, 1):
        try:
            result = analyse(run)
        except ValueError as error:
            say(f"{number:2d} {run['kind']:<13} NOT USED: {error}")
            continue
        problem = lidar_problem(run)
        notes = warnings(result)
        if not notes:
            good.append(result)
        say(f"{number:2d} {result['kind']:<13} {result['distance']:+.2f} m in {result['seconds']:.1f} s, "
            f"radius {'-' if math.isinf(result['radius']) else format(result['radius'], '.2f') + ' m'}, "
            f"turned: gyro {math.degrees(result['turn']):+.1f} deg, wheels {math.degrees(result['wheel_turn']):+.1f} deg, "
            f"mismatch {percent(result['whole'])}, offset removed {math.degrees(result['offset']):+.2f} deg/s"
            + (f", lidar: {problem}" if problem else f", {len(run['scans'])} scans")
            + (f", tape {run['tape_m']:.2f} m" if run.get("tape_m") else "")
            + "".join(f"  [{w}]" for w in notes))
    say("")
    say(f"Mismatch over each {WINDOW_M:.2f} m, as a share of the slower wheel's travel. The proposed limit is {percent(LIMIT)}.")
    say(f"{'':<13} runs windows median  worst  over the limit")
    for kind in RUNS:
        # A run that did not match its label would distort that row.
        chosen = [r for r in good if r["kind"] == kind]
        windows = sorted(w for r in chosen for w in r["windows"])
        if windows:
            over = sum(w > LIMIT for w in windows)
            say(f"{kind:<13} {len(chosen):4d} {len(windows):7d} {percent(statistics.median(windows)):>6} "
                f"{percent(windows[-1]):>6}  {over} of {len(windows)}")
        else:
            say(f"{kind:<13}    0       -      -      -  no usable run")
    say("Runs marked [...] are left out of this table.")
    say("Hand pushing has no motor torque, so driven wheels may slip more than this.")
    return len(good) == len(runs)


def load(path):
    with open(path) as source:
        runs = [json.loads(line) for line in source if line.strip()]
    if not runs:
        raise tool.BenchError("the log is empty")
    return runs


def tape_distance():
    while True:
        answer = input("  Tape-measured distance in metres (Enter = not measured): ").strip()
        try:
            if not answer:
                return None
            if 0 < float(answer) < 100:
                return float(answer)
        except ValueError:
            pass
        print("  A number of metres, such as 1.52")


def record(args):
    tool.require_consumer_stopped()
    lidar = None if args.no_lidar else Lidar()
    try:
        if lidar:
            lidar.wait()
        record_runs(args, lidar)
    finally:
        if lidar:
            lidar.close()


def record_runs(args, lidar):
    port = ListenOnlyPort(tool.SerialPort(args.port))
    try:
        board = tool.Board(port, tool.load_key(args.provision), bytes.fromhex(args.sha256))
        boot, _ = board.connect()
        print(f"Connected: Snapper {board.version}, boot {boot}. This tool cannot move anything.")
        with open(args.log, "x") as log:  # never replaces a log
            for attempt in range(1, args.repeat + 1):
                for kind in RUNS:
                    answer = input(f"\n{kind.upper()}, {attempt} of {args.repeat}. "
                                   "Set the front wheels. Enter = start, s = skip, q = finish: ").strip().lower()
                    if answer == "q":
                        return
                    if answer == "s":
                        continue
                    board.port.discard()
                    board.buffer.clear()
                    run = record_run(board, kind, lidar=lidar)
                    if kind == "straight":
                        run["tape_m"] = tape_distance()
                    log.write(json.dumps(run) + "\n")
                    log.flush()
                    try:
                        found = analyse(run)
                        notes = warnings(found)
                        print(f"  {found['distance']:+.2f} m, mismatch {percent(found['whole'])}"
                              + "".join(f"  [{n}]" for n in notes))
                    except ValueError as error:
                        print(f"  NOT USED: {error}")
                    problem = lidar_problem(run)
                    if lidar and problem:
                        print(f"  LIDAR NOT USABLE: {problem}")
    finally:
        port.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="action", required=True)
    one = sub.add_parser("record")
    one.add_argument("log")
    one.add_argument("--port", default="/dev/myserial")
    one.add_argument("--provision", required=True, help="this board's provision record")
    one.add_argument("--sha256", default=DRIVE_BENCH_IMAGE, help="the image on the board (default: %(default)s)")
    one.add_argument("--no-lidar", action="store_true", help="record only the wheels and the gyro")
    one.add_argument("--repeat", type=int, default=3, choices=range(1, 11), metavar="1-10")
    sub.add_parser("report").add_argument("log")
    args = parser.parse_args()
    if args.action == "record":
        record(args)
        print()
    return 0 if report(load(args.log)) else 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit("STOP: cancelled. Finished runs are in the log")
    except (tool.BenchError, OSError, ValueError) as error:
        sys.exit(f"STOP: {error}")
