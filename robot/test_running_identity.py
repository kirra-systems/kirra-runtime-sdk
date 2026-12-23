#!/usr/bin/env python3
"""Check three freshly built R2 services through a separate Live Fleet console."""
import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import secrets
import signal
import socket
import subprocess
import tempfile
import time

from operator_report import SERVICES, IDENTITY, get, service
from report_file import publish

ROOT = Path(__file__).resolve().parents[1]
PREVIEW_ID = "r2-build-test"
TARGETS = (
    ("Kirra verifier", "kirra_verifier_service", "KIRRA_VERIFIER_ADDR", "kirra-verifier"),
    ("Occy planner", "planner_service", "KIRRA_PLANNER_ADDR", "kirra-sidecars"),
    ("Mick commands", "mick_service", "KIRRA_MICK_ADDR", "kirra-sidecars"),
)


def stop(proc):
    try:
        os.killpg(proc.pid, signal.SIGTERM)
        proc.wait(timeout=7)
    except subprocess.TimeoutExpired:
        os.killpg(proc.pid, signal.SIGKILL)
        proc.wait()
    except ProcessLookupError:
        pass


def launch(stack, args, cwd, env, log):
    stream = stack.enter_context(log.open("w"))
    proc = subprocess.Popen(args, env=env, cwd=cwd, stdout=stream, stderr=stream, start_new_session=True)
    stack.callback(stop, proc)
    return proc


def wait_for(proc, port, path, log):
    for _ in range(120):
        if proc.poll() is not None:
            raise SystemExit(f"{Path(proc.args[0]).name} exited ({proc.returncode})\n{log.read_text()[-2000:]}")
        data, error = get(port, path)
        if not error:
            return data
        time.sleep(0.5)
    raise SystemExit(f"Timed out waiting for {path} on {port}: {error}")


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(1024 * 1024), b""):
            h.update(block)
    return "sha256:" + h.hexdigest()


def run(console_port, serve):
    meta = json.loads(subprocess.check_output(["cargo", "metadata", "--format-version", "1",
                                               "--no-deps", "--locked"], cwd=ROOT))
    versions = {p["name"]: p["version"] for p in meta["packages"]}
    bins = Path(meta["target_directory"]) / "debug"
    next_cli = ROOT / "console/node_modules/next/dist/bin/next"
    if not next_cli.is_file():
        raise SystemExit("Run npm ci in console first.")
    specs = {row[0]: row for row in SERVICES}
    with tempfile.TemporaryDirectory(prefix="kirra-build-test-") as tmp, ExitStack() as stack:
        work = Path(tmp)
        reports = work / "reports"
        reports.mkdir()
        env = {k: v for k, v in os.environ.items() if not k.startswith(("KIRRA_", "NEXT_PUBLIC_KIRRA_"))}
        env.update(HOME=str(work), KIRRA_INSTANCE_ID=PREVIEW_ID, KIRRA_VEHICLE_CLASS="courier",
                   KIRRA_ADMIN_TOKEN=secrets.token_hex(32), KIRRA_DB_PATH=str(work / "bench.sqlite"))
        expected, ports, processes = {}, {}, []
        for name, binary, addr_env, package in TARGETS:
            exe = bins / binary
            with socket.socket() as sock:
                sock.bind(("127.0.0.1", 0))
                port = sock.getsockname()[1]
            log = work / (binary + ".log")
            proc = launch(stack, [str(exe)], work, {**env, addr_env: f"127.0.0.1:{port}"}, log)
            processes.append(proc)
            wanted = (versions[package], digest(exe))
            for path in (["/health", "/ready"] if name == "Kirra verifier" else ["/health"]):
                data = wait_for(proc, port, path, log)
                if ((data.get("pkg_version"), data.get("build_id")) != wanted or
                    data.get("service") != IDENTITY[name] or data.get("status") != ("ready" if path == "/ready" else "ok")):
                    raise SystemExit(f"FAIL {binary} {path}: unexpected health or identity {data}")
            expected[name], ports[name] = wanted, port
            print(f"PASS {name} · {wanted[0]} · {wanted[1]}", flush=True)

        def sample():
            rows = [service((name, None, port, *specs[name][3:])) for name, port in ports.items()]
            publish(reports / (PREVIEW_ID + ".json"), {"version": 1, "robot_id": PREVIEW_ID,
                    "sampled_at_ms": time.time_ns() // 1000000, "components": rows})
            return rows

        sample()
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", console_port))
        log = work / "console.log"
        console = launch(stack, ["node", str(next_cli), "dev", "--hostname", "127.0.0.1", "--port", str(console_port)],
                         ROOT / "console", {**env, "KIRRA_SOFTWARE_REPORT_DIR": str(reports),
                         "KIRRA_API_URL": f"http://127.0.0.1:{ports['Kirra verifier']}", "NEXT_TELEMETRY_DISABLED": "1"}, log)
        wait_for(console, console_port, "/api/fleet-software", log)
        sample()
        data = wait_for(console, console_port, "/api/fleet-software", log)
        robot = next((r for r in data.get("robots", []) if r["robot_id"] == PREVIEW_ID), {})
        actual = {r["name"]: (r["version"], r["build_id"]) for r in robot.get("components", [])}
        if actual != expected or robot.get("remaining_ms", 0) <= 0:
            raise SystemExit("FAIL Live Fleet API: expected all three current binary identities")
        print(f"PASS Live Fleet · {PREVIEW_ID} · http://127.0.0.1:{console_port}/live", flush=True)
        if serve:
            print("Preview running. Ctrl-C closes the test services.", flush=True)
            while all(p.poll() is None for p in [console, *processes]):
                sample()
                time.sleep(3)
            raise SystemExit("A preview process exited")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--serve", action="store_true")
    parser.add_argument("--console-port", type=int, default=3186)
    args = parser.parse_args()
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    try:
        run(args.console_port, args.serve)
    except KeyboardInterrupt:
        pass
