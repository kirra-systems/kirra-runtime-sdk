"""Workbench admission, cancellation and closed-loop trip regressions."""
import json
import math
import os
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from types import SimpleNamespace as NS

import pytest

from workbench_sim import BASE, MAP, POINT, ROOT, _node, localization, run_trip, sidecar
from kirra_safety.place_navigation import place_point


@pytest.fixture
def built_mick():
    if 'KIRRA_SIM_BIN_DIR' not in os.environ and not (ROOT/'target/debug/mick_service').is_file():
        pytest.skip('build the Mick service to run the admission test')


@pytest.fixture
def built_sim(built_mick):
    other_services = ('taj_service', 'planner_service', 'kirra_verifier_service')
    if 'KIRRA_SIM_BIN_DIR' not in os.environ and any(
            not (ROOT/'target/debug'/name).is_file() for name in other_services):
        pytest.skip('build the Rust sidecars to run the closed-loop simulation')


def baseline_wire():
    return dict(seq=1, at_ms=2000, destination=dict(kind='named_place', source='place_registry',
                frame='map', map_id=MAP, route_resolution='none', route_waypoints=[],
                goal_pose=dict(x_m=3., y_m=4., heading_rad=0.)))


@pytest.mark.parametrize('changes', [
    {'map_id': 'old-room'}, {'frame': 'ego'}, {'kind': 'saved_route'},
    {'route_resolution': 'first_waypoint_only'}, {'route_waypoints': [{}]},
    {'goal_pose': {'x_m': True, 'y_m': 4., 'heading_rad': 0.}},
    {'goal_pose': {'x_m': float('nan'), 'y_m': 4., 'heading_rad': 0.}},
])
def test_unusable_place_never_becomes_a_goal(changes):
    wire = baseline_wire()
    wire['destination'].update(changes)
    with pytest.raises(ValueError):
        place_point(wire, MAP, 1000, 2010, 1.)


@pytest.mark.parametrize('stamp', [999, 1000, 5000, 1500])
def test_unusable_admission_time(stamp):
    wire = dict(baseline_wire(), at_ms=stamp)
    with pytest.raises(ValueError):
        place_point(wire, MAP, 1000, 4000, 1.)


def mission_node():
    stamp = time.time_ns() // 10**6
    n = _node(None, _map_id=MAP, _base_frame=BASE, _mick='local',
              _localized=None, _pose_age=.5, _command_age=2., _last_motion=None,
              _started_ms=stamp-100, _goal=None)
    n._maybe_issue_mick = lambda: None
    n.get_clock = lambda: NS(now=lambda: NS(nanoseconds=2_000_000_000))
    wire = dict(baseline_wire(), at_ms=stamp)
    return n, wire


@pytest.mark.parametrize('sample', [
    None,
    localization(0, 4, 0, 0, 2_000_000_000, frame='odom'),
    localization(0, 4, 0, 0, 2_000_000_000, child='other_base'),
    localization(0, 4, 0, 0, 1_000_000_000),
    localization(0, 4, 0, 0, 2_100_000_000),
    localization(float('nan'), 4, 0, 0, 2_000_000_000),
])
def test_untrusted_localization_stays_parked(sample):
    n, wire = mission_node()
    if sample is not None:
        n._on_localization(sample)
    n._mick_result = wire
    n._tick()
    assert n._place is None and n._pub.published == ['']


@pytest.mark.parametrize('event', ['localization_loss', 'hold', 'clock_rollback_hold',
                                   'map_mismatch', 'route'])
def test_cancellation_invalidates_pending_plan_and_requires_new_command(event):
    n, wire = mission_node()
    fresh = localization(0, 4, 0, 0, 2_000_000_000)
    n._on_localization(fresh)
    n._mick_result = wire
    n._poll_mick()
    assert n._place == POINT
    n._last_issued_scan_sequence = 7
    latest = wire
    if event == 'localization_loss':
        n._on_localization(localization(0, 4, 0, 0, 1_000_000_000))
    elif event in ('hold', 'clock_rollback_hold'):
        latest = dict(seq=1, at_ms=wire['at_ms'] - int(event == 'clock_rollback_hold'),
                      intent={'intent': 'hold'})
    else:
        destination = dict(wire['destination'])
        destination.update({'map_id': 'other-map'} if event == 'map_mismatch'
                           else {'kind': 'saved_route', 'route_waypoints': [{}]})
        latest = dict(wire, seq=2, destination=destination)
    n._mick_result = latest
    n._tick()
    assert n._place is None and n._pub.published[-1] == ''
    assert n._last_used_scan_sequence >= 7
    n._on_localization(fresh)
    n._mick_result = latest
    n._tick()
    assert n._place is None and n._pub.published[-1] == ''
    n._mick_result = dict(wire, seq=3)
    n._poll_mick()
    assert n._place == POINT


@pytest.mark.parametrize('loss', ['bad_frame', 'stale_sample', 'header_gap', 'receipt_gap'])
def test_localization_loss_between_ticks_cancels_mission(loss):
    n, wire = mission_node()
    now = 2_000_000_000
    fresh = localization(0, 4, 0, 0, now)
    n._on_localization(fresh)
    n._mick_result = wire
    n._poll_mick()
    assert n._place == POINT
    n._last_issued_scan_sequence = 9
    if loss == 'bad_frame':
        n._on_localization(localization(0, 4, 0, 0, now, frame='odom'))
    elif loss == 'stale_sample':
        n._on_localization(localization(0, 4, 0, 0, now-1_000_000_000))
    elif loss == 'header_gap':
        now += 1_000_000_000
        n.get_clock = lambda: NS(now=lambda: NS(nanoseconds=now))
    else:
        pose, stamp, received = n._localized
        n._localized = (pose, stamp, received-1.)
    n._on_localization(localization(0, 4, 0, 0, now))
    assert n._place_pose() is not None and n._place is None
    assert n._last_used_scan_sequence >= 9
    n._mick_result = wire
    n._tick()
    assert n._pub.published == [''] and n._place is None


@pytest.mark.parametrize('next_event', ['odometry', 'hold', 'destination', 'expiry'])
def test_positional_intent_waits_for_odometry_without_replaying_superseded_motion(next_event):
    n, wire = mission_node()
    n._pose = None
    n._on_localization(localization(0, 4, 0, 0, 2_000_000_000))
    n._place = POINT
    n._last_issued_scan_sequence = 7
    motion = dict(seq=1, at_ms=wire['at_ms'], intent=dict(intent='go_to', x_m=2., y_m=0.))
    n._mick_result = motion
    n._poll_mick()
    assert n._place is None and n._goal is None and n._last_used_scan_sequence >= 7
    latest = motion
    if next_event == 'hold':
        latest = dict(motion, seq=2, intent={'intent': 'hold'})
    elif next_event == 'destination':
        latest = wire
    elif next_event == 'expiry':
        n._command_age = .000001
        time.sleep(.002)
    n._mick_result = latest
    n._poll_mick()  # can process a hold or destination before odometry arrives
    n._on_odom(localization(4, 1, 0, 0, 2_000_000_000))
    n._mick_result = latest
    n._poll_mick()
    assert n._goal == ((6., 1.) if next_event == 'odometry' else None)
    assert n._place == (POINT if next_event == 'destination' else None)


def test_shared_latch_dates_intent_after_slow_inference(built_mick):
    import requests
    n, _ = mission_node()
    reply_time = []

    class SlowModel(BaseHTTPRequestHandler):
        def do_POST(self):
            self.rfile.read(int(self.headers['Content-Length']))
            time.sleep(2.1)  # longer than the doer's two-second admission window
            reply_time.append(time.time_ns() // 10**6)
            body = json.dumps({'response': '{"intent":"go_to","x_m":2,"y_m":0}'}).encode()
            self.send_response(200)
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with HTTPServer(('127.0.0.1', 0), SlowModel) as model:
        env = {'KIRRA_OLLAMA_URL': f'http://127.0.0.1:{model.server_port}'}
        with sidecar('mick_service', 'KIRRA_MICK_ADDR', env) as mick:
            worker = threading.Thread(target=model.handle_request, daemon=True)
            worker.start()
            response = requests.post(mick+'/intent', json={'text': 'drive forward two meters'}, timeout=10)
            response.raise_for_status()
            worker.join(timeout=1)
            wire = requests.get(mick+'/motion/last', timeout=2).json()
            assert wire['at_ms'] >= reply_time[0]
            assert wire['at_ms'] == response.json()['at_ms']
            n._mick_result = wire
            n._poll_mick()
            assert n._goal == (2., 0.)


@pytest.mark.parametrize('start', [(0., 4., 0.), (3., 1., math.pi/2), (0., 4., .10)])
def test_spoken_workbench_trip(tmp_path, built_sim, start):
    x, y, error, moving = run_trip(tmp_path, 'Mick, go to the workbench', start,
                                   lambda *_: None, check_unknown=True)
    assert error <= .25 and moving > 0
    print(f'start={start}, final=({x:.3f}, {y:.3f}), error={error:.3f} m; {moving} moving steps')


def stalled_delivery(monkeypatch, stall):
    """Hold chosen release frames past their signed expiry before the consumer sees them."""
    import workbench_sim
    frames = []

    def split(frame):
        frames.append(frame)
        if stall(len(frames)):
            time.sleep(.25)
        return workbench_sim_split(frame)

    workbench_sim_split = workbench_sim.split_bound_v3_frame
    monkeypatch.setattr(workbench_sim, 'split_bound_v3_frame', split)
    return frames


def test_a_late_release_is_refused_and_the_trip_still_finishes(tmp_path, built_sim, monkeypatch):
    frames = stalled_delivery(monkeypatch, lambda n: n in (3, 6))
    x, y, error, moving = run_trip(tmp_path, 'Mick, go to the workbench', (0., 4., 0.),
                                   lambda *_: None)
    assert len(frames) >= 6 and error <= .25 and moving > 0


def test_releases_that_keep_arriving_late_fail_the_trip(tmp_path, built_sim, monkeypatch):
    stalled_delivery(monkeypatch, lambda n: True)
    with pytest.raises(RuntimeError, match='arrived after expiry'):
        run_trip(tmp_path, 'Mick, go to the workbench', (0., 4., 0.), lambda *_: None)


@pytest.mark.parametrize('when', ['blocked', 'moving'])
def test_hold_cancels_trip_through_clear_scans(tmp_path, built_sim, when):
    stop = threading.Event()
    stopped = []
    poses = []

    def observe(x, y, yaw, speed, barrier):
        poses.append((x, y, speed, barrier))
        if (when == 'blocked' and barrier) or (when == 'moving' and speed >= .2):
            stop.set()

    run_trip(tmp_path, 'mick go to the workbench', (0., 4., .1), observe,
             stop_requested=stop, on_stopped=stopped.append)
    assert len(stopped) == 1
    x, y, _ = stopped[0]
    assert poses[-6:] == [(x, y, 0., False)] * 6
    if when == 'blocked':
        assert (x, y) == (0., 4.) and all(speed == 0 for _, _, speed, _ in poses)
    else:
        assert 0 < x < POINT[0] and any(speed >= .2 for _, _, speed, _ in poses)


def test_fresh_command_at_target_stays_at_rest(tmp_path, built_sim):
    x, y, error, moving = run_trip(tmp_path, 'mick go to the workbench',
                                   (*POINT, 0.), lambda *_: None)
    assert (x, y) == POINT and error == 0 and moving == 0


def test_direct_trip_to_charger(tmp_path, built_sim):
    x, y, error, moving = run_trip(tmp_path, 'Mick, go to the charger', (0., 4., .1),
                                   lambda *_: None)
    assert moving > 0 and math.dist((x, y), (4., 4.65)) == pytest.approx(error)
    assert error <= .25
