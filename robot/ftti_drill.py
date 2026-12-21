"""Measure release loss through SS-002. Host injection or single-clock bench replay."""
import argparse
import csv
import hashlib
import io
import json
import subprocess
import time
import uuid
from pathlib import Path

from kirra_ffi import BoundKirraConsumer, split_bound_v3_frame
from kirra_release_publisher import find_mint, mint_frame

MS = 1_000_000
PERIOD_MS = 100
STAGES = ("moving", "release_lost", "stop_ramp", "zero_command", "stopped")
SOURCES = ("encoder", "injector", "consumer", "bus", "encoder")


def inject(consumer, frame, clock=time.monotonic_ns, sleep=time.sleep):
    """Withhold the next release after a positive V3 control. No ROS or motor I/O."""
    parsed = split_bound_v3_frame(frame)
    if parsed is None:
        raise ValueError("invalid V3 fixture")
    payload, token = parsed
    control = consumer.on_frame_v3(payload, token, 10_000)
    if control.write != 1 or not 0 < control.linear <= 0.15 or control.angular != 0:
        raise RuntimeError("positive control did not release forward motion")
    start = clock()
    stamps = []
    ticks = []
    previous = control.linear
    for index in range(1, 21):
        due = start + index * PERIOD_MS * MS
        sleep(max(0, due - clock()) / 1e9)
        now = clock()
        if not stamps:
            stamps.append(due)  # Scheduler delay after a missed release counts toward latency.
        tick = consumer.on_tick(10_000 + (now - start) // MS)
        observed = clock()
        if tick.write != 1:
            continue
        ticks.append([observed, tick.linear, tick.angular])
        if not 0 <= tick.linear <= previous or tick.angular != 0:
            raise RuntimeError("invalid stop ramp")
        previous = tick.linear
        if len(stamps) == 1:
            stamps.append(observed)
        if tick.linear == 0:
            stamps.append(observed)
            return stamps, ticks
    raise RuntimeError("consumer did not command zero within 20 ticks")


def host():
    mint = find_mint()
    seed = "2a" * 32  # same public demo fixture as ffi_smoke_test.py
    key = subprocess.check_output([mint, "--seed", seed, "pubkey"], text=True)
    profile = "ab" * 32
    consumer = BoundKirraConsumer(
        bytes.fromhex(key.strip()), bytes.fromhex(profile), epoch_bound=True,
        maximum_token_lifetime_ms=200, boot_wall_ms=0, control_period_ms=PERIOD_MS,
        missed_periods=3, stop_decel_mps2=1.0, vx_max=0.15, vz_max=0.4)
    try:
        frame = mint_frame(mint, seed, 1, 10_000, 0.15, 0.0, False,
                           profile_digest=profile, lifetime_ms=200, scan_seq=1,
                           tracker_gen=1, consumer_epoch=consumer.consumer_epoch)
        return inject(consumer, frame)
    finally:
        consumer.close()


def bench(events, run_id):
    """Validate a single ordered acquisition. Never join across runs or clocks."""
    stamps = []
    for index, event in enumerate(events):
        if not isinstance(event, dict) or index >= len(STAGES):
            raise ValueError("unexpected event")
        expected = dict(run_id=run_id, clock="monotonic_ns", fault="release_loss",
                        stage=STAGES[index], source=SOURCES[index])
        if any(event.get(k) != v for k, v in expected.items()):
            raise ValueError("unmatched event at " + STAGES[index])
        stamp = event.get("ns")
        if type(stamp) is not int or stamp < 0 or (stamps and stamp < stamps[-1]):
            raise ValueError("invalid or reversed timestamp")
        if index == 0:
            if type(event.get("speed_mm_s")) is not int or event["speed_mm_s"] <= 0:
                raise ValueError("missing forward-motion control")
        if index == 3 and any(type(event.get(k)) is not int or event[k] != 0
                              for k in ("linear_mm_s", "angular_mrad_s")):
            raise ValueError("bus command is not zero")
        if index == 4:
            if type(event.get("speed_mm_s")) is not int or event["speed_mm_s"] != 0:
                raise ValueError("missing measured standstill")
        stamps.append(stamp)
    if len(stamps) >= 2 and stamps[0] >= stamps[1]:
        raise ValueError("motion must precede injection")
    if len(stamps) == 5 and stamps[4] <= stamps[3]:
        raise ValueError("standstill must be independently observed after zero")
    return stamps[1:]


def evaluate(stamps, deadline_ns, uncertainty_ns):
    if len(stamps) < 4:
        return "INCONCLUSIVE", "missing " + STAGES[len(stamps) + 1]
    elapsed = stamps[3] - stamps[0]
    if elapsed - uncertainty_ns > deadline_ns:
        return "FAIL", "deadline exceeded"
    if elapsed + uncertainty_ns <= deadline_ns:
        return "PASS", "within deadline"
    return "INCONCLUSIVE", "uncertainty overlaps deadline"


def timing_csv(run_id, stamps, result):
    times = stamps + [None] * (4 - len(stamps))
    with io.StringIO(newline="") as output:
        writer = csv.writer(output)
        writer.writerow(["run_id", "t0_ns", "t1_ns", "t2_ns", "t3_ns",
                         "t01_ns", "t12_ns", "t23_ns", "t03_ns", "result"])
        spans = [times[b] - times[a] if times[b] is not None else None
                 for a, b in ((0, 1), (1, 2), (2, 3), (0, 3))]
        writer.writerow([run_id, *times, *spans, result])
        return output.getvalue().encode("utf-8")


def verified_pass(meta, data):
    """Reconstruct the decision and the exact CSV from the bundled observations."""
    deadline = meta.get("deadline_ms")
    uncertainty = meta.get("uncertainty_ns")
    run_id = meta.get("run_id")
    if (meta.get("fault") != "release_loss" or meta.get("evidence_class") != "BENCH-REPLAY"
            or meta.get("valid") is not True or meta.get("result") != "PASS"
            or not isinstance(run_id, str) or not run_id.strip()
            or type(deadline) is not int or deadline <= 0
            or type(uncertainty) is not int or uncertainty < 0
            or not isinstance(meta.get("events"), list)
            or meta.get("csv_sha256") != hashlib.sha256(data).hexdigest()):
        return False
    try:
        stamps = bench(meta["events"], run_id)
    except ValueError:
        return False
    result, _ = evaluate(stamps, deadline * MS, uncertainty)
    return result == "PASS" and data == timing_csv(run_id, stamps, result)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--host", action="store_true")
    mode.add_argument("--capture", type=Path)
    parser.add_argument("--run-id")
    parser.add_argument("--deadline-ms", required=True, type=int)
    parser.add_argument("--uncertainty-ns", type=int)
    parser.add_argument("--out", required=True, type=Path)
    args = parser.parse_args(argv)
    if args.deadline_ms <= 0:
        parser.error("positive hazard deadline required")
    if args.capture and (not (args.run_id or "").strip() or
                         args.uncertainty_ns is None or args.uncertainty_ns < 0):
        parser.error("capture requires --run-id and nonnegative --uncertainty-ns")
    sidecar = Path(str(args.out) + ".meta.json")
    if args.out.exists() or sidecar.exists():
        parser.error("use a fresh output path")
    meta = dict(run_id=args.run_id or uuid.uuid4().hex, fault="release_loss",
                evidence_class="HOST-ONLY" if args.host else "BENCH-REPLAY",
                deadline_ms=args.deadline_ms, uncertainty_ns=args.uncertainty_ns)
    stamps = []
    try:
        if args.host:
            stamps, meta["writes_ns_mps_radps"] = host()
        else:
            data = args.capture.read_bytes()
            meta["capture_sha256"] = hashlib.sha256(data).hexdigest()
            meta["events"] = [json.loads(line) for line in data.splitlines()]
            stamps = bench(meta["events"], args.run_id)
        result, reason = evaluate(stamps, args.deadline_ms * MS, args.uncertainty_ns)
    except RuntimeError as error:
        result, reason = "FAIL", str(error)
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        result, reason = "INCONCLUSIVE", str(error)
    meta.update(result=result, reason=reason, valid=result == "PASS")
    with args.out.open("xb") as output:
        output.write(timing_csv(meta["run_id"], stamps, result))
    meta["csv_sha256"] = hashlib.sha256(args.out.read_bytes()).hexdigest()
    with sidecar.open("x") as output:
        json.dump(meta, output, indent=2)
    print(result, reason)
    if args.host and len(stamps) == 3:
        return 0  # host regression only, never a physical pass
    return {"PASS": 0, "FAIL": 1, "INCONCLUSIVE": 2}[result]


if __name__ == "__main__":
    raise SystemExit(main())
