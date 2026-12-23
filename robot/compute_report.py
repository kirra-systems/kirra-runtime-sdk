#!/usr/bin/env python3
"""Report Jetson identity and fresh tegrastats observations to Live Fleet."""
import argparse
import os
from pathlib import Path
import re
import select
import subprocess
import sys
import time

from doctor.modules.gpu import detect_tegra
from report_file import publish


def text_file(path):
    try:
        return Path(path).read_text().strip("\0\r\n ")
    except OSError:
        return ""


def command(*args):
    try:
        return subprocess.check_output(args, text=True, stderr=subprocess.DEVNULL, timeout=4).strip()
    except (OSError, subprocess.SubprocessError):
        return ""


def identity(model, release, boot, jetpack):
    is_jetson, name = detect_tegra(model, release)
    if not is_jetson:
        raise ValueError("Jetson identity unavailable")
    l4t = re.search(r"# R(\d+) \(release\), REVISION:\s*([\d.]+)", release)
    version = re.search(r"^Current version:\s*([\w.-]+)[ \t]*$", boot, re.M)
    slot = re.search(r"^Current bootloader slot:\s*([AB])[ \t]*$", boot, re.M)
    return dict(model=name, l4t=".".join(l4t.groups()) if l4t else None,
                jetpack=jetpack or None, bootloader=version[1] if version else None,
                slot=slot[1] if slot else None)


def metrics(line):
    result = {}
    ram = re.search(r"\bRAM (\d+)/(\d+)MB\b", line)
    if ram and 0 <= int(ram[1]) <= int(ram[2]) and int(ram[2]) > 0:
        result.update(ram_used_mb=int(ram[1]), ram_total_mb=int(ram[2]))
    gpu = re.search(r"\bGR3D_FREQ (\d+)%", line)
    if gpu and int(gpu[1]) <= 100:
        result["gpu_pct"] = int(gpu[1])
    for sensor in ("gpu", "cpu"):
        temp = re.search(rf"\b{sensor}@(-?\d+(?:\.\d+)?)C\b", line)
        if temp:
            result[sensor + "_c"] = float(temp[1])
    power = re.search(r"\bVDD_IN (\d+)mW/", line)
    if power:
        result["power_w"] = int(power[1]) / 1000
    return result


def sample():
    """Collect the first complete reading from a new, line-buffered process."""
    try:
        proc = subprocess.Popen(["stdbuf", "-oL", "tegrastats", "--interval", "1000"],
                                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    except OSError:
        return {}
    with proc:
        try:
            deadline = time.monotonic() + 4
            pending = b""
            while time.monotonic() < deadline:
                ready, _, _ = select.select([proc.stdout], [], [], max(0, deadline - time.monotonic()))
                if not ready:
                    break
                chunk = os.read(proc.stdout.fileno(), 4096)
                if not chunk:
                    break
                *lines, pending = (pending + chunk).split(b"\n")
                for line in lines:
                    reading = metrics(line.decode("ascii", errors="replace"))
                    if reading:
                        return reading
                if len(pending) > 8192:
                    break
        finally:
            proc.kill()
    return {}


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--robot-id", required=True)
    cli.add_argument("--output-dir", required=True, type=Path)
    cli.add_argument("--boot-info-file", type=Path, help="output of nvbootctrl dump-slots-info from this boot")
    cli.add_argument("--watch", action="store_true", help="continue collecting until interrupted")
    args = cli.parse_args()
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}", args.robot_id):
        cli.error("Invalid robot ID")
    if args.boot_info_file:
        boot = args.boot_info_file.read_text()
    else:
        boot = command("nvbootctrl", "dump-slots-info")
    package = command("dpkg-query", "-W", "-f=${db:Status-Status} ${Version}", "nvidia-jetpack")
    info = identity(text_file("/proc/device-tree/model"), text_file("/etc/nv_tegra_release"),
                    boot, package.removeprefix("installed ") if package.startswith("installed ") else "")
    args.output_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    path = args.output_dir / (args.robot_id + ".json")
    report = dict(version=1, robot_id=args.robot_id, **info, sampled_at_ms=None, metrics=None)
    published = False
    while True:
        reading = sample()
        if reading:
            report.update(sampled_at_ms=time.time_ns() // 1_000_000, metrics=reading)
        if reading or not published:
            publish(path, report)
            published = True
        if not args.watch:
            if not reading:
                sys.exit("Identity recorded, but tegrastats provided no reading")
            return
        time.sleep(1)


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        pass
