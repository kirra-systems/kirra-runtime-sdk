"""Verify live and expired Jetson readings through a local test console."""
import argparse
import json
from pathlib import Path
import subprocess
import sys
import time
from urllib.request import urlopen


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--port", type=int, default=3185)
    cli.add_argument("--output-dir", type=Path, required=True)
    cli.add_argument("--boot-info-file", type=Path, required=True)
    cli.add_argument("--robot-id", default="r2-bench")
    args = cli.parse_args()
    url = f"http://127.0.0.1:{args.port}/api/fleet-compute"

    def rows():
        with urlopen(url, timeout=60) as response:
            return json.load(response)["robots"]

    rows()  # Warm the route before starting the five-second window.
    reporter = Path(__file__).with_name("compute_report.py")
    subprocess.run([sys.executable, reporter, "--robot-id", args.robot_id, "--output-dir",
                    args.output_dir, "--boot-info-file", args.boot_info_file], check=True)
    saved = json.loads((args.output_dir / (args.robot_id + ".json")).read_text())

    def check(state):
        row = next((r for r in rows() if r["robot_id"] == args.robot_id), {})
        for field in ("model", "l4t", "bootloader", "slot"):
            if not saved[field] or row.get(field) != saved[field]:
                sys.exit(f"FAIL {field} missing or different from the local R2 report")
        if row.get("health") != state:
            sys.exit(f"FAIL expected {state}, got {row.get('health')}")
        return row

    fresh = check("Fresh")
    expected = {"gpu_pct", "gpu_c", "cpu_c", "ram_used_mb", "ram_total_mb", "power_w"}
    if not expected.issubset(fresh["metrics"] or {}):
        sys.exit(f"FAIL incomplete R2 tegrastats sample: {fresh['metrics']}")
    if fresh["metrics"] != saved["metrics"]:
        sys.exit("FAIL telemetry differs from the measured Jetson sample")
    print(f"PASS Fresh: {fresh['model']} · L4T {fresh['l4t']} · bootloader "
          f"{fresh['bootloader']} slot {fresh['slot']} · {fresh['metrics']}", flush=True)
    time.sleep(5.2)
    stale = check("Stale")
    if stale["metrics"] is not None:
        sys.exit("FAIL expired metrics are still live")
    print("PASS Stale: model, L4T, bootloader and slot retained; live metrics cleared")


if __name__ == "__main__":
    main()
