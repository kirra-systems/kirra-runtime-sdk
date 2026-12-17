"""Kirra World, end to end in the simulated R2: see a thing, remember it, answer.

The simulated R2 drives to the workbench through the real governed stack
(``run_trip``: Mick, Taj, Occy, the verifier and the signed consumer). A
simulated forward camera reports the labelled objects inside its field of
view, with the pose it saw them from, as sighting records. Those records go
through the deployed path unchanged:

* the inbox drain script (``deploy/systemd/world_sighting_drain.sh``) and the
  real ``world_sighting_writer``, against the deployed example config's
  format, into a real Kirra World store;
* the real ``world_explain_service`` reading that store;
* the real ``mick_chat_service`` (no model: "where is X?" is a deterministic
  route), reached through the real voice router as a spoken turn.

So "Mick, where is the red cup?" is answered from what the robot itself saw
on this trip, and a thing it never looked at is "not seen", never a guess.
"""
import contextlib
import json
import math
import os
import subprocess
import time
from pathlib import Path
from unittest.mock import patch

import pytest

from workbench_sim import MAP, POINT, ROOT, run_trip, sidecar

BIN = Path(os.environ.get('KIRRA_SIM_BIN_DIR', ROOT / 'target/debug'))
DRAIN = ROOT / 'deploy/systemd/world_sighting_drain.sh'

# The simulated camera: forward-facing, the same +/- 0.6 rad as the lidar.
CAMERA_HALF_FOV_RAD = .6
CAMERA_RANGE_M = 3.
# Ground truth, in the map frame. The cup sits just past the workbench, so it
# is in view for the whole trip; the box is behind the robot's left shoulder
# and never in view.
OBJECTS = {'red cup': (POINT[0] + .5, POINT[1]), 'blue box': (.3, 6.)}
PLACES = [{'key': 'workbench', 'x_m': POINT[0], 'y_m': POINT[1]},
          {'key': 'door', 'x_m': 0., 'y_m': 4.}]


@pytest.fixture
def built_world():
    needed = ('mick_service', 'taj_service', 'planner_service', 'kirra_verifier_service',
              'world_sighting_writer', 'world_explain_service', 'mick_chat_service')
    missing = [n for n in needed if not (BIN / n).is_file()]
    if missing:
        pytest.skip(f'build the simulator + Kirra World binaries first (missing {missing})')


def camera_sightings(x, y, yaw, now_ms):
    """What the simulated camera sees from (x, y, yaw): one record per object in view,
    in the ego frame (x forward, y left), stamped with the pose it was seen from."""
    records = []
    for label, (ox, oy) in OBJECTS.items():
        dx, dy = ox - x, oy - y
        ex = math.cos(yaw) * dx + math.sin(yaw) * dy
        ey = -math.sin(yaw) * dx + math.cos(yaw) * dy
        if ex <= 0 or math.hypot(ex, ey) > CAMERA_RANGE_M:
            continue
        if abs(math.atan2(ey, ex)) > CAMERA_HALF_FOV_RAD:
            continue
        records.append({
            'label': label, 'x_m': ex, 'y_m': ey, 'score': .9, 'seen_at_ms': now_ms,
            'pose': {'x_m': x, 'y_m': y, 'heading_rad': yaw, 'at_ms': now_ms, 'map': MAP,
                     'frame': 'map', 'localization': 'map_localized'}})
    return records


def drain(world, writer_config):
    env = {'PATH': os.environ.get('PATH', '/usr/bin:/bin'),
           'KIRRA_WORLD_INBOX': str(world / 'inbox'),
           'KIRRA_SIGHTING_WRITER_BIN': str(BIN / 'world_sighting_writer'),
           'KIRRA_WORLD_DB': str(world / 'world.sqlite'),
           'KIRRA_SIGHTING_CONFIG': str(writer_config),
           'KIRRA_WORLD_DONE_KEEP_DAYS': '7', 'KIRRA_WORLD_FAILED_KEEP_DAYS': '30'}
    return subprocess.run(['bash', str(DRAIN)], env=env, capture_output=True, text=True,
                          timeout=60)


def ask(chat_url, question, capsys):
    from voice_turn_router import handle_turn
    capsys.readouterr()
    with patch.dict(os.environ, {'KIRRA_MICK_CHAT_URL': chat_url}):
        handle_turn(question, 9, None)
    spoken = [line[len('Mick: '):] for line in capsys.readouterr().out.splitlines()
              if line.startswith('Mick: ')]
    return ' '.join(spoken)


def test_the_robot_answers_where_it_saw_things_on_its_trip(tmp_path, built_world, capsys):
    world = tmp_path / 'world'
    (world / 'inbox').mkdir(parents=True)
    writer_config = tmp_path / 'sighting_config.json'
    example = json.loads((ROOT / 'deploy/systemd/world-sighting-config.example.json').read_text())
    writer_config.write_text(json.dumps({**example, 'map': MAP, 'frame': 'map',
                                         'places': PLACES}))

    seen = []

    def observe(x, y, yaw, speed, barrier):
        seen.extend(camera_sightings(x, y, yaw, time.time_ns() // 10**6))

    _, _, error, moving = run_trip(tmp_path, 'Mick, go to the workbench', (0., 4., 0.), observe)
    assert error <= .25 and moving > 0
    assert {r['label'] for r in seen} == {'red cup'}, 'the camera model saw the wrong things'

    # Producers write *.part and rename, so the drain never reads half a file.
    part = world / 'inbox' / 'trip.jsonl.part'
    part.write_text(''.join(json.dumps(r) + '\n' for r in seen))
    part.rename(world / 'inbox' / 'trip.jsonl')
    result = drain(world, writer_config)
    assert result.returncode == 0, result.stderr
    assert f'lines={len(seen)} recorded={len(seen)}' in result.stdout, result.stdout
    assert [p.name for p in (world / 'done').glob('*/*')] == ['trip.jsonl']

    with contextlib.ExitStack() as stack:
        explain = stack.enter_context(sidecar(
            'world_explain_service', 'KIRRA_WORLD_EXPLAIN_ADDR',
            {'KIRRA_WORLD_DB': str(world / 'world.sqlite')}))
        chat = stack.enter_context(sidecar(
            'mick_chat_service', 'KIRRA_MICK_CHAT_ADDR',
            {'KIRRA_WORLD_EXPLAIN_URL': explain, 'KIRRA_MICK_CHAT_WARMUP': '0',
             # No model is reachable here: a "where" answer must never need one.
             'KIRRA_OLLAMA_URL': 'http://127.0.0.1:9'}))

        answer = ask(chat, 'Mick, where is the red cup?', capsys)
        assert answer == 'I saw the red cup at the workbench a moment ago.', answer
        answer = ask(chat, 'Mick, where is the blue box?', capsys)
        assert answer == "I haven't seen the blue box.", answer
    print(f'{len(seen)} sightings of the red cup recorded on the trip; '
          'Mick answered from memory')
