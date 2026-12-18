#!/usr/bin/env python3
"""world_doctor_test — host tests for the doctor `world` module (no robot).

The pure checks are exercised with synthetic file text and stat values; the
live `run` is smoke-tested for a bounded, valid, non-raising result on a host
with nothing installed. The example files shipped in deploy/systemd are
checked to pass the module's own checks once filled in.
Runner style matches gpu_doctor_test.py (assert-based, stdlib only).
"""
from __future__ import annotations

import json
import os
import stat
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from doctor import core  # noqa: E402
from doctor.modules import world  # noqa: E402

REPO = os.path.dirname(HERE)
EXAMPLE_PARAMS = os.path.join(REPO, "deploy/systemd/world-camera-params.example.yaml")
EXAMPLE_CONFIG = os.path.join(REPO, "deploy/systemd/world-sighting-config.example.json")
_VALID = set(core.STATUSES)

PARAMS = """/**:
  ros__parameters:
    model_path: /opt/kirra/models/rf-detr-nano.onnx   # exported RF-DETR Nano
    model_sha256: "abc"
    map_id: 'r2-lab-v1'
    pose_topic: /localization/odometry
    inbox_dir: "/var/lib/kirra/world/inbox" # quoted, then a comment
    providers: ['CUDAExecutionProvider']
"""


def test_flat_params_parse_scalars_quotes_and_comments() -> None:
    p = world.parse_flat_params(PARAMS)
    assert p["model_path"] == "/opt/kirra/models/rf-detr-nano.onnx"
    assert p["model_sha256"] == "abc" and p["map_id"] == "r2-lab-v1"
    assert "ros__parameters" not in p and "/**" not in p
    assert p["inbox_dir"] == "/var/lib/kirra/world/inbox"
    assert world.parse_flat_params("# model_path: x\n") == {}
    q = world.parse_flat_params("a: \"x # y\" # c\nb: 'it''s' # c\nc: \"q\\\"r\"\n")
    assert q == {"a": "x # y", "b": "it's", "c": 'q"r'}, q


def test_sighting_config() -> None:
    assert world.check_sighting_config(None)[0]["status"] == "FAIL"
    assert world.check_sighting_config("{")[0]["status"] == "FAIL"
    assert world.check_sighting_config('{"map": "m", "frame": "map", "places": []}')[0]["status"] == "FAIL"
    # Shapes the writer's parse_config refuses must not pass pre-flight.
    good = json.load(open(EXAMPLE_CONFIG))
    for broken, why in (
        ({**good, "places": [{}]}, "key"),
        ({**good, "places": [{"key": "a", "x_m": 1.0}]}, "y_m"),
        ({**good, "places": [{"key": "a", "x_m": 0, "y_m": 0}] * 2}, "duplicate"),
        ({k: v for k, v in good.items() if k != "policy"}, "policy"),
        ({**good, "policy": {**good["policy"], "snap_radius": 1.0}}, "snap_radius"),
        ({**good, "policy": {k: v for k, v in good["policy"].items() if k != "min_score"}},
         "min_score"),
        ({**good, "policy": {**good["policy"], "max_pose_skew_ms": 1.5}}, "integer"),
        ({**good, "map": 3}, "map"),
    ):
        d, cfg = world.check_sighting_config(json.dumps(broken))
        assert d["status"] == "FAIL" and why in d["info"] and cfg is None, (why, d)
    d, cfg = world.check_sighting_config(open(EXAMPLE_CONFIG).read())
    assert d["status"] == "PASS" and cfg["map"] == "r2-lab-v1"


def test_camera_params() -> None:
    assert world.check_camera_params(None)[0]["status"] == "FAIL"
    d, _ = world.check_camera_params("model_path: /x\n")
    assert d["status"] == "FAIL" and "model_sha256" in d["info"]
    d, _ = world.check_camera_params(PARAMS.replace("inbox_dir", "# inbox_dir"))
    assert d["status"] == "FAIL" and "inbox_dir" in d["info"]
    d, p = world.check_camera_params(PARAMS)
    assert d["status"] == "PASS" and p["pose_topic"] == "/localization/odometry"


def test_the_shipped_example_names_every_required_param() -> None:
    p = world.parse_flat_params(open(EXAMPLE_PARAMS).read())
    for key in world._REQUIRED_PARAMS:
        assert key in p, key
    assert "detections_topic" not in p, "the launch file sets it per node"
    cfg = json.load(open(EXAMPLE_CONFIG))
    assert p["map_id"] == cfg["map"], "example params and example config disagree"


def test_map_agreement() -> None:
    cfg = {"map": "a", "frame": "map"}
    assert world.check_map_agreement(None, cfg)["status"] == "UNKNOWN"
    assert world.check_map_agreement({"map_id": "b"}, cfg)["status"] == "FAIL"
    assert world.check_map_agreement({"map_id": "a", "pose_frame": "odom"}, cfg)["status"] == "FAIL"
    assert world.check_map_agreement({"map_id": "a"}, cfg)["status"] == "PASS"


def test_model() -> None:
    assert world.check_model("/m", "ab", None)["status"] == "FAIL"
    assert world.check_model("/m", "ab", "cd")["status"] == "FAIL"
    assert world.check_model("/m", " AB ", "ab")["status"] == "PASS"


def test_inbox() -> None:
    good = stat.S_IFDIR | stat.S_ISGID | 0o770
    assert world.check_inbox(None, None, "", set())["status"] == "FAIL"
    assert world.check_inbox(good, 5, "kirra", {"kirra", "me"})["status"] == "PASS"
    d = world.check_inbox(stat.S_IFDIR | 0o750, 5, "kirra", {"me"})
    assert d["status"] == "FAIL"
    assert "setgid" in d["info"] and "group-writable" in d["info"] and "not in group" in d["info"]
    d = world.check_inbox(stat.S_IFDIR | stat.S_ISGID | 0o760, 5, "kirra", {"kirra"})
    assert d["status"] == "FAIL" and "search" in d["info"], d
    d = world.check_inbox(stat.S_IFREG | stat.S_ISGID | 0o770, 5, "kirra", {"kirra"})
    assert d["status"] == "FAIL" and "not a directory" in d["info"], d


def test_onnx_providers() -> None:
    assert world.check_onnx_providers(1, "")["status"] == "FAIL"
    assert world.check_onnx_providers(0, "['CPUExecutionProvider']")["status"] == "WARN"
    assert world.check_onnx_providers(
        0, "['CUDAExecutionProvider', 'CPUExecutionProvider']")["status"] == "PASS"


def test_units() -> None:
    assert world.check_units({u: "active\n" for u in world.UNITS})["status"] == "PASS"
    d = world.check_units({"a.service": "active", "b.path": "inactive"})
    assert d["status"] == "FAIL" and "b.path" in d["info"]


def test_opt_in_and_live_run_is_bounded() -> None:
    assert world.DEFAULT is False
    res = world.run(core.make_ctx())
    assert res["details"] and all(d["status"] in _VALID for d in res["details"])
    assert res["metadata"]["read_only"] is True


def _run_all() -> int:
    tests = [v for k, v in sorted(globals().items()) if k.startswith("test_") and callable(v)]
    print("world doctor host tests (no robot):")
    failed = 0
    for t in tests:
        try:
            t()
            print(f"  ok   {t.__name__}")
        except AssertionError as e:
            failed += 1
            print(f"  FAIL {t.__name__}: {e}")
    print(f"\n{len(tests) - failed}/{len(tests)} passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(_run_all())
