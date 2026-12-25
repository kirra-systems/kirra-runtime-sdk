#!/usr/bin/env python3
"""Build and check Snapper's calibration page (firmware/src/configuration.cpp).

  calibration.py template                    print an empty measurement file
  calibration.py build MEASURED.json OUT.bin
  calibration.py show PAGE.bin

The page belongs at 0x0803A000 or 0x0803A800. The board uses the valid copy with
the higher generation. This tool never touches a board.

The board also refuses to arm if the gains are too weak to notice a wheel that does
not turn: at 0.05 m/s, on the inside of the tightest turn, each wheel's command must
reach its starting effort + 0.05 within one second (detects_stagnant_wheels).
"""
import json
import math
import pathlib
import struct
import sys

MAGIC, SCHEMA, SIZE, PAGE = 0x32433252, 3, 120, 2048
GAINS = ("proportional", "integral", "derivative", "feedforward", "anti_windup")
# Name, struct format, lowest, highest. Same order and ranges as the firmware.
FIELDS = (
    ("generation", "I", 1, 2**31 - 1),
    ("wheelbase_m", "f", 0.1, 1.0),
    ("rear_track_m", "f", 0.1, 1.0),
    ("wheel_radius_m", "f", 0.01, 0.25),
    ("maximum_steering_angle_rad", "f", 0.05, 1.2),
    ("maximum_speed_mps", "f", 0.05, 5.0),
    ("maximum_acceleration_mps2", "f", 0.05, 10.0),
    ("maximum_deceleration_mps2", "f", 0.05, 20.0),
    ("maximum_jerk_mps3", "f", 0.05, 100.0),
    ("maximum_steering_rate_rad_s", "f", 0.05, 20.0),
    ("battery_divider_ratio", "f", 1.0, 20.0),
    ("servo_minimum_us", "H", 500, 2500),
    ("servo_center_us", "H", 500, 2500),
    ("servo_maximum_us", "H", 500, 2500),
    ("left_encoder_counts_per_revolution", "I", 1, 2**32 - 1),
    ("right_encoder_counts_per_revolution", "I", 1, 2**32 - 1),
    ("command_timeout_ms", "H", 20, 1000),
) + tuple((f"{side}_{gain}", "f", 0.0, 10_000.0) for side in ("left", "right") for gain in GAINS) + (
    # Fraction of the full motor command at which the wheel just starts to turn, on the
    # ground. The board needs 0.05 more than this to tell a wheel that is not turning.
    ("left_starting_effort", "f", 0.01, 0.95),
    ("right_starting_effort", "f", 0.01, 0.95),
)
LAYOUT = "<IHH" + "".join(kind for _, kind, _, _ in FIELDS)
assert struct.calcsize(LAYOUT) + 4 <= SIZE


class CalibrationError(Exception):
    pass


def crc32c(data):
    crc = 0xFFFFFFFF
    for byte in data:
        crc ^= byte
        for _ in range(8):
            crc = crc >> 1 ^ (0x82F63B78 if crc & 1 else 0)
    return crc ^ 0xFFFFFFFF


def check(values):
    names = {name for name, *_ in FIELDS} | {"servo_left_is_shorter"}
    if set(values) != names:
        raise CalibrationError(f"missing or unknown: {', '.join(sorted(set(values) ^ names))}")
    if not isinstance(values["servo_left_is_shorter"], bool):
        raise CalibrationError("servo_left_is_shorter must be true or false")
    for name, kind, low, high in FIELDS:
        value = values[name]
        if isinstance(value, bool) or not isinstance(value, (int, float) if kind == "f" else int):
            raise CalibrationError(f"{name} is not measured yet")
        if not math.isfinite(value) or not low <= value <= high:
            raise CalibrationError(f"{name} must be from {low} to {high}")
    if not values["servo_minimum_us"] < values["servo_center_us"] < values["servo_maximum_us"]:
        raise CalibrationError("servo pulses must rise from minimum to center to maximum")
    for side in ("left", "right"):
        if not any(values[f"{side}_{gain}"] > 0 for gain in ("proportional", "integral", "feedforward")):
            raise CalibrationError(f"the {side} gains would never move the wheel")


def build(values):
    check(values)
    flags = 1 | (2 if values["servo_left_is_shorter"] else 0)
    body = struct.pack(LAYOUT, MAGIC, SCHEMA, flags, *(values[name] for name, *_ in FIELDS))
    body = body.ljust(SIZE - 4, b"\0")
    return (body + struct.pack("<I", crc32c(body))).ljust(PAGE, b"\xff")


def parse(page):
    body = page[: SIZE - 4]
    if len(page) < SIZE or struct.unpack_from("<I", page, SIZE - 4)[0] != crc32c(body):
        raise CalibrationError("damaged or blank page")
    magic, schema, flags, *numbers = struct.unpack_from(LAYOUT, body)
    if (magic, schema, flags & 1) != (MAGIC, SCHEMA, 1):
        raise CalibrationError("not a Snapper calibration")
    values = {name: number for (name, *_), number in zip(FIELDS, numbers)}
    values["servo_left_is_shorter"] = bool(flags & 2)
    check(values)
    return values


def main(arguments):
    try:
        if arguments == ["template"]:
            empty = {name: None for name, *_ in FIELDS}
            empty.update(generation=1, command_timeout_ms=100, servo_left_is_shorter=None)
            print(json.dumps(empty, indent=2))
        elif len(arguments) == 3 and arguments[0] == "build":
            page = build(json.loads(pathlib.Path(arguments[1]).read_text()))
            pathlib.Path(arguments[2]).write_bytes(page)
            print(f"wrote {arguments[2]}")
        elif len(arguments) == 2 and arguments[0] == "show":
            print(json.dumps(parse(pathlib.Path(arguments[1]).read_bytes()), indent=2))
        else:
            print(__doc__, file=sys.stderr)
            return 2
    except (CalibrationError, OSError, ValueError) as error:
        print(f"calibration: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
