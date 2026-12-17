"""world — is Kirra World ready to record what the camera sees? (read-only)

The pre-flight for `ros2 launch kirra_safety kirra_world.launch.py`. Each row
names one thing the bring-up needs and how to fix it:

  * the sighting config (`/etc/kirra/world/sighting_config.json`): parses,
    names a map and frame, has at least one place;
  * the camera params file (`/etc/kirra/world/camera_params.yaml`): names the
    model, its pinned SHA-256, the map and the localized pose topic;
  * the params' `map_id` equals the config's `map` (else every sighting is
    refused as being in the wrong map);
  * the model file exists and matches its pin;
  * the inbox is setgid, group-writable, and this user is in its group;
  * ONNX Runtime offers the CUDA execution provider (the detector refuses to
    fall back to the CPU silently);
  * the Kirra World services are active.

Opt-in (`DEFAULT = False`): only a robot set up for Kirra World needs it.
`kirra_doctor.py --module world`. Pure checks take text/stat values so they
are host-tested (`robot/world_doctor_test.py`); `run` does the read-only IO.
stdlib only.
"""
from __future__ import annotations

import grp
import hashlib
import json
import os
import re
import stat

from doctor.core import detail, run_cmd

NAME = "world"
DESCRIPTION = "Kirra World camera memory: config, model, inbox, GPU, services"
DEFAULT, HEAVY, TIMEOUT_S = False, False, 60

CONF_DIR = "/etc/kirra/world"
SIGHTING_CONFIG = f"{CONF_DIR}/sighting_config.json"
CAMERA_PARAMS = f"{CONF_DIR}/camera_params.yaml"
INBOX = "/var/lib/kirra/world/inbox"
UNITS = ("kirra-world-explain.service", "kirra-world-retention.service",
         "kirra-world-sighting-writer.path")
RUNBOOK = "docs/hardware/KIRRA_WORLD_BRINGUP.md"
_REQUIRED_PARAMS = ("model_path", "model_sha256", "map_id", "pose_topic")
_LINE = re.compile(r"^\s*([A-Za-z_][A-Za-z0-9_]*)\s*:\s*(.*?)\s*$")


# ---- pure checks -------------------------------------------------------------

def parse_flat_params(text: str) -> dict:
    """`key: value` scalars from a ROS 2 params YAML (nesting ignored).

    Enough for the handful of scalars this module checks; values keep their
    raw text, minus surrounding quotes and a trailing comment.
    """
    out = {}
    for line in (text or "").splitlines():
        if line.lstrip().startswith("#"):
            continue
        m = _LINE.match(line)
        if not m or not m.group(2):
            continue
        value = m.group(2)
        if not value.startswith(("'", '"')):
            value = value.split(" #", 1)[0].strip()
        out[m.group(1)] = value.strip("'\"")
    return out


def check_sighting_config(text):
    """(detail, config-or-None) for the writer's sighting config."""
    if text is None:
        return detail("sighting config", "FAIL", f"{SIGHTING_CONFIG} missing",
                      fix=f"copy {CONF_DIR}/sighting_config.example.json and measure "
                          f"this map's places ({RUNBOOK})"), None
    try:
        cfg = json.loads(text)
    except ValueError as e:
        return detail("sighting config", "FAIL", f"not JSON: {e}"), None
    if not isinstance(cfg, dict) or not cfg.get("map") or not cfg.get("frame"):
        return detail("sighting config", "FAIL", "needs `map` and `frame`"), None
    places = cfg.get("places")
    if not isinstance(places, list) or not places:
        return detail("sighting config", "FAIL", "no places: nothing a sighting could snap to",
                      fix="add the map-frame x/y of each place"), None
    return detail("sighting config", "PASS",
                  f"map {cfg['map']!r}, {len(places)} place(s)"), cfg


def check_camera_params(text):
    """(detail, params-or-None) for the launch file's params."""
    if text is None:
        return detail("camera params", "FAIL", f"{CAMERA_PARAMS} missing",
                      fix=f"copy {CONF_DIR}/camera_params.example.yaml and fill it in"), None
    params = parse_flat_params(text)
    missing = [k for k in _REQUIRED_PARAMS if not params.get(k)]
    if missing:
        return detail("camera params", "FAIL", f"missing {missing}",
                      fix=f"set them in {CAMERA_PARAMS}"), None
    return detail("camera params", "PASS",
                  f"model {params['model_path']}, pose {params['pose_topic']}"), params


def check_map_agreement(params, cfg):
    if params is None or cfg is None:
        return detail("map agreement", "UNKNOWN", "needs both files")
    if params["map_id"] != cfg["map"]:
        return detail("map agreement", "FAIL",
                      f"params map_id {params['map_id']!r} != config map {cfg['map']!r}",
                      fix="every sighting would be refused as the wrong map; make them equal")
    frame = params.get("pose_frame", "map")
    if frame != cfg["frame"]:
        return detail("map agreement", "FAIL",
                      f"params pose_frame {frame!r} != config frame {cfg['frame']!r}")
    return detail("map agreement", "PASS", f"{cfg['map']!r} / {cfg['frame']!r}")


def check_model(path, expected_sha256, actual_sha256):
    """`actual_sha256` is None when the file could not be read."""
    if actual_sha256 is None:
        return detail("model file", "FAIL", f"{path} unreadable or missing",
                      fix=f"export RF-DETR Nano and copy it there ({RUNBOOK})")
    if actual_sha256 != (expected_sha256 or "").strip().lower():
        return detail("model file", "FAIL", f"{path} sha256 {actual_sha256[:12]}… "
                      "does not match model_sha256",
                      fix="re-copy the model, or pin the digest of the file you exported")
    return detail("model file", "PASS", f"{path} matches its pin")


def check_inbox(mode, gid, group_name, user_groups):
    """`mode`/`gid` from stat (None when missing); `user_groups` = this user's groups."""
    if mode is None:
        return detail("sighting inbox", "FAIL", f"{INBOX} missing",
                      fix="sudo deploy/systemd/install_world.sh")
    problems = []
    if not mode & stat.S_ISGID:
        problems.append("not setgid")
    if not mode & stat.S_IWGRP:
        problems.append("not group-writable")
    if group_name not in user_groups:
        problems.append(f"this user is not in group {group_name!r}")
    if problems:
        return detail("sighting inbox", "FAIL", "; ".join(problems),
                      fix=f"re-run install_world.sh; sudo usermod -aG {group_name} $USER "
                          "(then log in again)")
    return detail("sighting inbox", "PASS", f"{INBOX} (group {group_name}, setgid)")


def check_onnx_providers(rc, stdout):
    if rc != 0:
        return detail("onnxruntime", "FAIL", "python3 cannot import onnxruntime",
                      fix="install onnxruntime-gpu built for JetPack (NVIDIA's Jetson wheel)")
    if "CUDAExecutionProvider" not in stdout:
        return detail("onnxruntime", "WARN", f"no CUDA provider: {stdout.strip()}",
                      fix="install onnxruntime-gpu for JetPack, or set "
                          "providers: ['CPUExecutionProvider'] deliberately")
    return detail("onnxruntime", "PASS", "CUDAExecutionProvider available")


def check_units(states):
    """`states` maps unit -> `systemctl is-active` output."""
    down = sorted(u for u, s in states.items() if s.strip() != "active")
    if down:
        return detail("world services", "FAIL", f"not active: {down}",
                      fix="sudo deploy/systemd/install_world.sh; the .path needs "
                          "sighting_config.json first")
    return detail("world services", "PASS", "explain, retention, inbox watch active")


# ---- IO ----------------------------------------------------------------------

def _read(path):
    try:
        with open(path, encoding="utf-8") as f:
            return f.read()
    except OSError:
        return None


def _sha256(path):
    h = hashlib.sha256()
    try:
        with open(path, "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
    except OSError:
        return None
    return h.hexdigest()


def run(_ctx):
    details = []
    d, cfg = check_sighting_config(_read(SIGHTING_CONFIG))
    details.append(d)
    d, params = check_camera_params(_read(CAMERA_PARAMS))
    details.append(d)
    details.append(check_map_agreement(params, cfg))
    if params is not None:
        details.append(check_model(params["model_path"], params["model_sha256"],
                                   _sha256(params["model_path"])))
    try:
        st = os.stat(INBOX)
        mode, gid = st.st_mode, st.st_gid
        group_name = grp.getgrgid(gid).gr_name
    except (OSError, KeyError):
        mode, gid, group_name = None, None, ""
    user_groups = {grp.getgrgid(g).gr_name for g in os.getgroups() if _has_group(g)}
    details.append(check_inbox(mode, gid, group_name, user_groups))
    rc, out, _ = run_cmd(["python3", "-c", "import onnxruntime as o; "
                          "print(o.get_available_providers())"], timeout_s=30)
    details.append(check_onnx_providers(rc, out))
    states = {}
    for unit in UNITS:
        _, out, _ = run_cmd(["systemctl", "is-active", unit], timeout_s=5)
        states[unit] = out
    details.append(check_units(states))
    return {"details": details,
            "recommended_action": None if all(x["status"] == "PASS" for x in details)
            else f"follow {RUNBOOK}",
            "metadata": {"read_only": True}}


def _has_group(gid):
    try:
        grp.getgrgid(gid)
        return True
    except KeyError:
        return False
