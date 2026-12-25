#!/usr/bin/env python3
"""Hang the board through the watchdog bench image and time its recovery (R2-RS-014).

    python3 watchdog_bench.py --sha256 DIGEST --provision FILE

Each try uses one boot slot. See bench/watchdog/README.md for the whole procedure.
Run it with nothing plugged into the motor and servo connectors.
"""
import argparse
import pathlib
import struct
import sys
import time

HERE = pathlib.Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parents[1] / "drive/host")]  # a flash kit, or the repository
import drive_bench as tool  # noqa: E402

FEATURE = 4
# 10,016 cycles of an oscillator specified for 30 to 60 kHz, plus serial and boot time.
EARLIEST_S, LATEST_S = 0.15, 0.45
GIVE_UP_S = 5.0


def report(board, wire):
    """(watchdog caused the last reset, uptime in s, accepted sequence), or None."""
    got = tool.unpack(wire, board.down)
    if not got or got[0] != tool.DIAGNOSTICS or got[2][:4] != b"SWD1" or len(got[2]) != 16:
        return None
    caused, uptime, accepted = struct.unpack("<B3xII", got[2][4:])
    return bool(caused), uptime / 1000, accepted


def next_report(board):
    for wire in board.frames(1.0):
        got = report(board, wire)
        if got:
            return got, tool.time.monotonic()
    raise tool.BenchError("no reports from the board")


def connect(board, attempts=3, wait=1.5):
    board.sequence = 2
    boot, _ = board.connect(attempts, wait)
    if board.features != FEATURE:
        raise tool.BenchError("this is not the watchdog bench image")
    return boot


def hang_once(board, boot):
    """Stop the watchdog service once. Times count from the board's answer."""
    board.sequence += 1
    board.port.write(tool.pack(tool.DIAGNOSTICS, board.sequence, b"BWD1HANG", board.up))
    start = None
    for wire in board.frames(1.0):
        got = report(board, wire)
        if got and got[2] == board.sequence:
            start = tool.time.monotonic()
            break
    if start is None:
        raise tool.BenchError("the board did not accept the command")
    while True:
        try:
            after = connect(board, 1, 0.1)
            break
        except tool.BenchError as error:
            if "no answer" not in str(error) and "not confirmed" not in str(error):
                raise
            if tool.time.monotonic() - start > GIVE_UP_S:
                raise tool.BenchError(
                    f"FAILED: no answer within {GIVE_UP_S:.0f} s. Either the watchdog did not reset the "
                    "board or it did not start again. Switch the robot off") from None
    back = tool.time.monotonic() - start
    (caused, uptime, _), at = next_report(board)
    # The board's clock starts after the reset, so the reset was no later than this.
    reset = at - uptime - start
    problems = []
    if after != boot + 1:
        problems.append(f"boot number went from {boot} to {after}, not to {boot + 1}")
    if not caused:
        problems.append("the watchdog did not cause the reset")
    if not EARLIEST_S <= reset <= LATEST_S:
        problems.append(f"reset after {reset:.3f} s, expected {EARLIEST_S} to {LATEST_S} s")
    return after, back, reset, problems


def measure(board, tries):
    boot = connect(board)
    print(f"Connected: Snapper {board.version} watchdog bench image, boot {boot}")
    if boot + tries >= 1024:
        raise tool.BenchError("too few boot slots left")
    failed = 0
    for number in range(1, tries + 1):
        before = boot
        boot, back, reset, problems = hang_once(board, before)
        failed += bool(problems)
        print(f"Try {number}: boot {before} -> {boot}, reset by {reset * 1000:.0f} ms, "
              f"answering again after {back * 1000:.0f} ms: {'; '.join(problems) or 'PASS'}")
    print(f"{'PASS' if not failed else 'FAILED'}: {tries - failed} of {tries}")
    return 1 if failed else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--port", default="/dev/myserial")
    parser.add_argument("--sha256", required=True, help="SHA-256 of the image you flashed")
    parser.add_argument("--provision", required=True, help="this board's provision record")
    parser.add_argument("--tries", type=int, default=5, choices=range(1, 21), metavar="1-20")
    args = parser.parse_args()
    tool.require_consumer_stopped()
    if input("M1, M4 and steering unplugged? Type UNPLUGGED: ") != "UNPLUGGED":
        raise tool.BenchError("cancelled")
    port = tool.SerialPort(args.port)
    try:
        return measure(tool.Board(port, tool.load_key(args.provision), bytes.fromhex(args.sha256)), args.tries)
    finally:
        port.close()


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (tool.BenchError, OSError, ValueError) as error:
        sys.exit(f"STOP: {error}")
