#!/usr/bin/env python3
"""Host tests for the camera → Kirra World recorder core (no ROS, no camera).

The last test runs the recorder's real output through the deployed inbox drain
and the real `world_sighting_writer` (skipped when the writer is not built), so
the record format cannot drift from what the writer accepts.
"""

import json
import math
import os
import subprocess
import sys
from pathlib import Path

import pytest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), '..'))

from kirra_safety.camera_detect_core import (  # noqa: E402
    Blob,
    CameraExtrinsics,
    CameraIntrinsics,
    DetectConfig,
    build_detection_frame,
)
from kirra_safety.world_sightings_core import (  # noqa: E402
    InboxBatcher,
    LabelThrottle,
    MapPose,
    PendingFrames,
    PoseHistory,
    frame_to_records,
    pose_from_odometry,
)

ROOT = Path(__file__).resolve().parents[4]
MAP = 'r2-lab-v1'
UNIT_Q = (0.0, 0.0, 0.0, 1.0)
INTR = CameraIntrinsics(fx=520.0, fy=520.0, cx=320.0, cy=240.0)
LEVEL = CameraExtrinsics(x_m=0.10, y_m=0.0, z_m=0.20, pitch_rad=0.0)


def red_frame(stamp_ms, depth_m=1.8):
    """A real `camera_detect` frame holding one red target dead ahead."""
    blob = Blob(colour='red', u=INTR.cx, v=INTR.cy, pixel_count=900,
                depth_m=depth_m, depth_valid_fraction=0.9)
    return build_detection_frame([blob], [], 0.9, stamp_ms, INTR, LEVEL, DetectConfig())


def history(*poses):
    h = PoseHistory(keep_ms=2000)
    for p in poses:
        h.add(p)
    return h


# --- localized pose ---------------------------------------------------------

def test_a_map_pose_is_accepted_and_its_yaw_read_from_the_quaternion():
    half = math.sqrt(0.5)
    p = pose_from_odometry(MAP, 'base_link', MAP, 'base_link', (1.0, 2.0),
                           (0.0, 0.0, half, half), 1000)
    assert p == MapPose(1.0, 2.0, pytest.approx(math.pi / 2), 1000)


@pytest.mark.parametrize('frame_id,child,pos,q,stamp', [
    ('odom', 'base_link', (1.0, 2.0), UNIT_Q, 1000),        # wheel odometry, not the map
    ('other-map', 'base_link', (1.0, 2.0), UNIT_Q, 1000),   # a different map
    (MAP, 'camera_link', (1.0, 2.0), UNIT_Q, 1000),          # not the robot base
    (MAP, 'base_link', (math.nan, 2.0), UNIT_Q, 1000),       # non-finite
    (MAP, 'base_link', (1.0, 2.0), (0.0, 0.0, 0.0, 0.5), 1000),  # not a unit quaternion
    (MAP, 'base_link', (1.0, 2.0), UNIT_Q, 0),               # unstamped
])
def test_a_pose_that_cannot_place_the_robot_in_the_map_is_refused(frame_id, child, pos, q, stamp):
    assert pose_from_odometry(frame_id, child, MAP, 'base_link', pos, q, stamp) is None


def test_an_empty_configured_map_refuses_everything():
    assert pose_from_odometry('', 'base_link', '', 'base_link', (0.0, 0.0), UNIT_Q, 5) is None


def test_the_nearest_pose_within_the_skew_is_chosen():
    h = history(MapPose(0, 0, 0, 1000), MapPose(1, 0, 0, 1100), MapPose(2, 0, 0, 1200))
    assert h.nearest(1140, 100).x_m == 1
    assert h.nearest(1160, 100).x_m == 2
    assert h.nearest(1400, 100) is None          # nothing close enough: never a guess
    assert h.nearest(800, 100) is None


def test_a_backwards_stamp_restarts_the_history():
    h = history(MapPose(0, 0, 0, 5000))
    h.add(MapPose(9, 0, 0, 100))
    assert h.nearest(5000, 100) is None
    assert h.nearest(100, 0).x_m == 9


def test_old_poses_age_out():
    h = history(MapPose(0, 0, 0, 0), MapPose(1, 0, 0, 3000))
    assert h.nearest(0, 100) is None


# --- frames → records -------------------------------------------------------

def test_a_seen_target_becomes_a_record_with_the_pose_it_was_seen_from():
    records, drops = frame_to_records(red_frame(1000), history(MapPose(3.0, 4.0, 0.5, 1010)),
                                      MAP, 'map', 100, None)
    assert drops == {}
    [r] = records
    assert r['label'] == 'red'                   # the colour term, never a guessed noun
    assert r['x_m'] == pytest.approx(1.9) and r['y_m'] == pytest.approx(0.0)
    assert r['seen_at_ms'] == 1000 and r['calibration'] is None
    assert r['pose'] == {'x_m': 3.0, 'y_m': 4.0, 'heading_rad': 0.5, 'at_ms': 1010,
                         'map': MAP, 'frame': 'map', 'localization': 'map_localized'}


def test_no_localized_pose_near_the_frame_records_nothing():
    records, drops = frame_to_records(red_frame(1000), history(MapPose(0, 0, 0, 1500)),
                                      MAP, 'map', 100, None)
    assert records == [] and drops == {'no_localized_pose': 1}


def test_an_unusable_depth_frame_records_nothing():
    frame = build_detection_frame([], [], 0.05, 1000, INTR, LEVEL, DetectConfig())
    assert frame['usable'] is False
    records, drops = frame_to_records(frame, history(MapPose(0, 0, 0, 1000)), MAP, 'map', 100, None)
    assert records == [] and drops == {'frame_unusable': 1}


@pytest.mark.parametrize('frame', [
    None, 'not a dict', {'usable': True, 'targets': [{'label': 'red', 'x': 1, 'y': 0, 'confidence': .9}]},
    {'usable': True, 'stamp_ms': True, 'targets': [{'label': 'red', 'x': 1, 'y': 0, 'confidence': .9}]},
    {'usable': True, 'stamp_ms': 0, 'targets': [{'label': 'red', 'x': 1, 'y': 0, 'confidence': .9}]},
])
def test_an_unstamped_or_malformed_frame_records_nothing(frame):
    records, drops = frame_to_records(frame, history(MapPose(0, 0, 0, 1000)), MAP, 'map', 100, None)
    assert records == [] and sum(drops.values()) >= 1


@pytest.mark.parametrize('target', [
    'red', {'x': 1, 'y': 0, 'confidence': .9}, {'label': '  ', 'x': 1, 'y': 0, 'confidence': .9},
    {'label': 'red', 'x': math.inf, 'y': 0, 'confidence': .9},
    {'label': 'red', 'x': 1, 'y': None, 'confidence': .9},
    {'label': 'red', 'x': 1, 'y': 0, 'confidence': True},
])
def test_a_malformed_target_is_dropped_and_counted(target):
    frame = {'usable': True, 'stamp_ms': 1000, 'targets': [target]}
    records, drops = frame_to_records(frame, history(MapPose(0, 0, 0, 1000)), MAP, 'map', 100, None)
    assert records == [] and drops == {'target_malformed': 1}


def test_an_empty_look_is_not_an_error():
    frame = build_detection_frame([], [], 0.9, 1000, INTR, LEVEL, DetectConfig())
    assert frame_to_records(frame, history(), MAP, 'map', 100, None) == ([], {})


# --- throttle and batching --------------------------------------------------

def test_the_throttle_admits_one_record_per_label_per_interval():
    t = LabelThrottle(1000)
    assert t.admit('red', 0)
    assert not t.admit('red', 999)
    assert t.admit('blue', 999)
    assert t.admit('red', 1000)
    assert t.admit('red', 10)                    # a clock step back never mutes a label


def test_a_batch_is_invisible_until_published(tmp_path):
    b = InboxBatcher(str(tmp_path), 'camera-1', max_lines=2, max_age_ms=10_000)
    assert b.add({'n': 1}, wall_ms=5, mono_ms=0) is None
    assert [p.name for p in tmp_path.iterdir()] == ['camera-1-5-1.jsonl.part']
    published = b.add({'n': 2}, wall_ms=6, mono_ms=1)
    assert Path(published).name == 'camera-1-5-1.jsonl'
    assert [json.loads(line) for line in Path(published).read_text().splitlines()] == [
        {'n': 1}, {'n': 2}]
    b.add({'n': 3}, wall_ms=7, mono_ms=2)
    assert b.tick(9_999) is None
    assert Path(b.tick(10_002)).name == 'camera-1-7-2.jsonl'   # aged out; a new, unique name
    assert b.close() is None


def test_close_publishes_a_partial_batch(tmp_path):
    b = InboxBatcher(str(tmp_path), 'camera-1', max_lines=100, max_age_ms=10_000)
    b.add({'n': 1}, wall_ms=5, mono_ms=0)
    assert Path(b.close()).name == 'camera-1-5-1.jsonl'
    assert not list(tmp_path.glob('*.part'))


def test_a_missing_inbox_is_refused(tmp_path):
    with pytest.raises(ValueError):
        InboxBatcher(str(tmp_path / 'nope'), 'camera-1', 10, 10)


# --- the real writer accepts what the recorder produces ---------------------

WRITER = Path(os.environ.get('KIRRA_SIM_BIN_DIR', ROOT / 'target/debug')) / 'world_sighting_writer'


@pytest.mark.skipif(not WRITER.is_file(), reason='world_sighting_writer not built')
def test_recorded_frames_are_accepted_by_the_real_writer(tmp_path):
    import time
    now = int(time.time() * 1000) - 5_000
    inbox = tmp_path / 'inbox'
    inbox.mkdir()
    config = json.loads((ROOT / 'deploy/systemd/world-sighting-config.example.json').read_text())
    config['places'] = [{'key': 'workbench', 'x_m': 2.0, 'y_m': 0.0}]
    (tmp_path / 'config.json').write_text(json.dumps(config))

    poses = history(*(MapPose(0.1, 0.0, 0.0, now + k) for k in range(0, 1001, 50)))
    throttle = LabelThrottle(1000)
    batch = InboxBatcher(str(inbox), 'camera-test', max_lines=100, max_age_ms=60_000)
    admitted = 0
    for k in range(0, 1001, 100):                 # 11 frames over one second
        records, drops = frame_to_records(red_frame(now + k), poses, config['map'],
                                          config['frame'], 100, None)
        assert drops == {}
        for r in records:
            if throttle.admit(r['label'], r['seen_at_ms']):
                batch.add(r, wall_ms=now, mono_ms=k)
                admitted += 1
    batch.close()
    assert admitted == 2                          # throttled: not one row per frame

    env = {'PATH': os.environ.get('PATH', '/usr/bin:/bin'),
           'KIRRA_WORLD_INBOX': str(inbox), 'KIRRA_SIGHTING_WRITER_BIN': str(WRITER),
           'KIRRA_WORLD_DB': str(tmp_path / 'world.sqlite'),
           'KIRRA_SIGHTING_CONFIG': str(tmp_path / 'config.json'),
           'KIRRA_WORLD_DONE_KEEP_DAYS': '7', 'KIRRA_WORLD_FAILED_KEEP_DAYS': '30'}
    out = subprocess.run(['bash', str(ROOT / 'deploy/systemd/world_sighting_drain.sh')],
                         env=env, capture_output=True, text=True, timeout=60)
    assert out.returncode == 0, out.stderr
    assert 'lines=2 recorded=2' in out.stdout + out.stderr


# --- review fixes -----------------------------------------------------------

def test_a_republished_pose_replaces_rather_than_grows_the_history():
    h = history(MapPose(0, 0, 0, 1000))
    for _ in range(1000):
        h.add(MapPose(5, 0, 0, 1000))
    assert len(h) == 1 and h.nearest(1000, 0).x_m == 5


def test_an_oversized_json_integer_is_refused_not_a_crash():
    frame = json.loads('{"usable": true, "stamp_ms": 1000, "targets": '
                       '[{"label": "red", "x": 1' + '0' * 400 + ', "y": 0, "confidence": 0.9}]}')
    records, drops = frame_to_records(frame, history(MapPose(0, 0, 0, 1000)), MAP, 'map', 100, None)
    assert records == [] and drops == {'target_malformed': 1}


def test_a_frame_waits_for_the_pose_that_arrives_after_it():
    poses, pending = history(MapPose(0.0, 0.0, 0.0, 1000)), PendingFrames(max_frames=5)
    records, drops = pending.add(red_frame(1200), poses, MAP, 'map', 100, None)
    assert records == [] and drops == {} and len(pending) == 1   # held, not dropped
    poses.add(MapPose(2.0, 0.0, 0.0, 1210))
    records, drops = pending.resolve(poses, MAP, 'map', 100, None)
    assert drops == {} and [r['pose']['at_ms'] for r in records] == [1210]


def test_a_frame_after_its_pose_resolves_at_once():
    poses, pending = history(MapPose(0.0, 0.0, 0.0, 1300)), PendingFrames(max_frames=5)
    records, drops = pending.add(red_frame(1250), poses, MAP, 'map', 100, None)
    assert drops == {} and len(records) == 1 and len(pending) == 0


def test_a_frame_with_no_pose_near_it_is_refused_once_poses_pass_it():
    poses, pending = history(MapPose(0.0, 0.0, 0.0, 1000)), PendingFrames(max_frames=5)
    pending.add(red_frame(1500), poses, MAP, 'map', 100, None)
    poses.add(MapPose(0.0, 0.0, 0.0, 2000))
    assert pending.resolve(poses, MAP, 'map', 100, None) == ([], {'no_localized_pose': 1})


def test_pending_frames_are_bounded_when_localization_stalls():
    poses, pending = history(MapPose(0.0, 0.0, 0.0, 1000)), PendingFrames(max_frames=2)
    pending.add(red_frame(1100), poses, MAP, 'map', 100, None)
    pending.add(red_frame(1200), poses, MAP, 'map', 100, None)
    records, drops = pending.add(red_frame(1300), poses, MAP, 'map', 100, None)
    assert records == [] and drops == {'pose_timeout': 1} and len(pending) == 2
    assert pending.clear() == {'no_localized_pose': 2} and len(pending) == 0


def test_an_unusable_frame_is_judged_immediately_not_queued():
    pending = PendingFrames(max_frames=2)
    frame = build_detection_frame([], [], 0.05, 1000, INTR, LEVEL, DetectConfig())
    assert pending.add(frame, history(), MAP, 'map', 100, None) == ([], {'frame_unusable': 1})
    assert len(pending) == 0


def test_a_batch_is_group_readable_whatever_the_umask(tmp_path):
    old = os.umask(0o077)
    try:
        b = InboxBatcher(str(tmp_path), 'camera-1', max_lines=1, max_age_ms=10)
        published = b.add({'n': 1}, wall_ms=5, mono_ms=0)
    finally:
        os.umask(old)
    st = os.stat(published)
    assert st.st_mode & 0o777 == 0o640 and st.st_gid == os.stat(tmp_path).st_gid
