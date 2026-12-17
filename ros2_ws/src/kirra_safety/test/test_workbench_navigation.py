"""Headless R2 mission. Rust HTTP services are real, ROS I/O and the room are simulated."""
import base64
import contextlib
import json
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
import math
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import time
from types import SimpleNamespace as NS

import pytest

from test_occy_doer_async import LaserScan, _await_idle, _node
from kirra_safety.bound_proposal import parse_bound_proposal
from kirra_safety.place_navigation import place_point

ROOT = Path(__file__).resolve().parents[4]
sys.path.insert(0, str(ROOT / 'robot'))
from kirra_ffi import BoundKirraConsumer, split_bound_v3_frame  # noqa: E402
from voice_turn_router import handle_turn  # noqa: E402

MAP = 'workbench-sim'
BASE = 'base_link'
POINT = (3.0, 4.0)


def localization(x, y, yaw, speed, stamp_ns, frame=MAP, child=BASE):
    q = NS(x=0., y=0., z=math.sin(yaw/2), w=math.cos(yaw/2))
    return NS(header=NS(frame_id=frame, stamp=NS(sec=stamp_ns // 10**9,
                 nanosec=stamp_ns % 10**9)), child_frame_id=child,
              pose=NS(pose=NS(position=NS(x=x, y=y), orientation=q)),
              twist=NS(twist=NS(linear=NS(x=speed))))


@contextlib.contextmanager
def sidecar(name, addr_var, env):
    directory = Path(os.environ.get('KIRRA_SIM_BIN_DIR', ROOT / 'target/debug'))
    binary = directory / name
    if not binary.is_file():
        if 'KIRRA_SIM_BIN_DIR' in os.environ:
            pytest.fail(f'missing required simulator binary {binary}')
        pytest.skip('build the Rust sidecars to run the closed-loop simulation')
    import requests
    with socket.socket() as reservation:
        reservation.bind(('127.0.0.1', 0))
        addr = f'127.0.0.1:{reservation.getsockname()[1]}'
    url = 'http://' + addr
    child_env = {k: v for k, v in os.environ.items() if not k.startswith('KIRRA_')}
    with subprocess.Popen([binary], env={**child_env, **env, addr_var: addr}) as proc:
        try:
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                assert proc.poll() is None, f'{name} exited before becoming ready'
                try:
                    if requests.get(url + '/health', timeout=.2).ok:
                        break
                except requests.ConnectionError:
                    time.sleep(.02)
            else:
                pytest.fail(f'{name} failed to become ready')
            yield url
        finally:
            proc.terminate()


def simulated_verifier(stack, tmp_path):
    import requests
    from cryptography.hazmat.primitives import serialization
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

    governor = Ed25519PrivateKey.generate()
    keyfile = tmp_path / 'governor.key'
    keyfile.touch(mode=0o600)
    keyfile.write_bytes(governor.private_bytes_raw())
    admin = secrets.token_hex(32)
    url = stack.enter_context(sidecar('kirra_verifier_service', 'KIRRA_VERIFIER_ADDR', {
        'KIRRA_DB_PATH': str(tmp_path / 'fleet.sqlite'), 'KIRRA_ADMIN_TOKEN': admin,
        'KIRRA_LOG_SIGNING_KEY': base64.b64encode(os.urandom(32)).decode(),
        'KIRRA_GOVERNOR_SIGNING_KEY_SOURCE': f'file:{keyfile}', 'KIRRA_VEHICLE_CLASS': 'r2',
    }))
    headers = {'Authorization': 'Bearer ' + admin, 'x-kirra-client-id': 'sim-r2'}
    node = 'sim-r2'
    ak = Ed25519PrivateKey.generate()
    pub = ak.public_key().public_bytes(serialization.Encoding.PEM,
                                       serialization.PublicFormat.SubjectPublicKeyInfo).decode()
    requests.post(url+'/attestation/register', headers=headers,
                  json={'node_id': node, 'ak_public_pem': pub}, timeout=2).raise_for_status()
    challenge = requests.post(url+'/attestation/challenge/'+node, timeout=2)
    challenge.raise_for_status()
    nonce = challenge.json()['nonce']
    payload = (b'kirra-attestation-challenge-v1' + len(node).to_bytes(8, 'little')
               + node.encode() + nonce.to_bytes(8, 'little'))
    requests.post(url+'/attestation/verify', json={'node_id': node, 'nonce': nonce,
                  'proof_hex': ak.sign(payload).hex()}, timeout=2).raise_for_status()
    directory = Path(os.environ.get('KIRRA_SIM_BIN_DIR', ROOT / 'target/debug'))
    consumer = BoundKirraConsumer(
        governor.public_key().public_bytes_raw(),
        # Reviewed Taj profile digest for the synthetic scan configuration.
        bytes.fromhex('59759854f54bed90a547f337966315440a339fdb4f0106b733543f951313633d'),
        maximum_token_lifetime_ms=200, boot_wall_ms=time.time_ns()//10**6,
        control_period_ms=100, missed_periods=3, stop_decel_mps2=1.,
        vx_max=.5, vz_max=1., lib_path=str(directory/'libkirra_consumer_ffi.so'), epoch_bound=True)
    stack.callback(consumer.close)
    return url, admin, consumer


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


def test_shared_latch_dates_intent_after_slow_inference():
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
def test_spoken_workbench_trip(tmp_path, monkeypatch, start):
    registry = dict(version=1, map_id=MAP, places=[dict(id='bench', name='Workbench',
                    aliases=['the workbench'], x_m=POINT[0], y_m=POINT[1], heading_rad=0.)])
    path = tmp_path / 'places.json'
    path.write_text(json.dumps(registry))
    with contextlib.ExitStack() as stack:
        mick = stack.enter_context(sidecar('mick_service', 'KIRRA_MICK_ADDR',
                                           {'KIRRA_DEST_PLACES_PATH': str(path)}))
        taj = stack.enter_context(sidecar('taj_service', 'KIRRA_TAJ_ADDR', {}))
        planner = stack.enter_context(sidecar('planner_service', 'KIRRA_PLANNER_ADDR', {}))
        import requests
        from test_cmd_vel_interceptor import _node as interceptor_node, _run as deliver_proposal
        gateway, admin, consumer = simulated_verifier(stack, tmp_path)
        interceptor = interceptor_node(requests, use_perception_cap=True)
        interceptor._kirra_url = gateway
        interceptor._kirra_token = admin
        interceptor._client_id = 'sim-r2'
        interceptor._wheelbase_m = .229
        interceptor._timeout_s = 1.
        interceptor._on_consumer_epoch(NS(data=consumer.consumer_epoch))
        caps = {}
        session = requests.Session()
        stack.callback(session.close)

        def observe_taj(response, *args, **kwargs):
            if response.url.endswith('/perception') and response.ok:
                obs = response.json()
                caps[obs['frame_id']['scan_sequence']] = (obs['speed_cap_mps'], time.monotonic())

        session.hooks['response'].append(observe_taj)
        n = _node(session, _mick=mick, _taj=taj, _planner=planner, _place=None,
                  _map_id=MAP, _base_frame=BASE, _pose_age=.5, _command_age=2.,
                  _last_motion=None, _started_ms=time.time_ns()//10**6, _goal=None,
                  _goal_tol=.25, _place_lookahead=.12, _cruise=.3, _max_v=.4, _timeout_s=1.)
        n._vehicle.update({'class': 'r2', 'wheelbase_m': .229, 'half_length_m': .17,
                           'half_width_m': .11, 'max_steering_deg': 39.,
                           'max_speed_mps': .4, 'lateral_clearance_target_m': .15,
                           'rss_lateral_alignment_tolerance_m': .15})
        # Deterministic scheduler for the background Mick slot; retain the real GET,
        # the executor callback, and the production async perception/planning worker.
        n._maybe_issue_mick = n._run_mick_fetch
        # An unresolved spoken place must leave the shared motion latch empty.
        monkeypatch.setenv('KIRRA_MICK_INTENT_URL', mick)
        handle_turn('Mick, go to the tool shed', 1, None)
        assert requests.get(mick+'/motion/last', timeout=1).json() == {}
        time.sleep(.003)
        handle_turn('Mick, go to the workbench', 2, None)
        assert requests.get(mick+'/motion/last', timeout=1).json()['destination']['destination_id'] == 'bench'
        x, y, yaw = start
        speed = 0.
        proposals = 0
        for tick in range(320):
            time.sleep(.10)
            now = 10**9 + tick * 100_000_000
            n.get_clock = lambda: NS(now=lambda: NS(nanoseconds=now))
            n._on_localization(localization(x, y, yaw, speed, now))
            # Scan identity advances at 10 Hz.
            # Raycast into a rectangular room, with deterministic 1 mm noise.
            # The simulated forward lidar covers +/- 0.6 rad at 0.01 rad steps.
            ranges = []
            for i in range(121):
                angle = yaw - .6 + i * .01
                dx, dy = math.cos(angle), math.sin(angle)
                walls = [distance/d for distance, d in
                         ((8.-x, dx), (-6.-x, dx), (9.-y, dy), (-6.-y, dy))
                         if abs(d) > 1e-8 and distance/d > 0]
                ranges.append(min(walls) + .001 * math.sin(tick + i))
            if tick < 12:
                # A temporary barrier fills the forward lidar at 22 cm.
                ranges = [.22 + .001 * math.sin(tick + i) for i in range(121)]
            scan = LaserScan(stamp_ms=now//10**6, ranges=ranges)
            scan.angle_min = -.6
            n._on_scan(scan)
            n._tick()
            _await_idle(n)
            envelope = n._pub.published[-1]
            proposal = parse_bound_proposal(envelope)
            if proposal is not None:
                seq = proposal.release_binding['scan_sequence']
                cap, observed = caps[seq]
                interceptor._on_perception_cap(NS(data=cap))
                interceptor._perception_cap_time = observed
            deliver_proposal(interceptor, NS(data=envelope))
            if interceptor._pub_release.published:
                frame = bytes(interceptor._pub_release.published.pop().data)
                payload, token = split_bound_v3_frame(frame)
                result = consumer.on_frame_v3(payload, token, time.time_ns()//10**6)
                assert result.write, result.refusal_code
                speed = result.linear
                yaw += result.angular * .1
                proposals += int(speed > 0)
            else:
                assert proposal is None, interceptor._pub_action.published[-1].data
                stopped = consumer.on_tick(time.time_ns()//10**6)
                if stopped.write:
                    speed = stopped.linear
                    yaw += stopped.angular * .1
            x += speed * math.cos(yaw) * .1
            y += speed * math.sin(yaw) * .1
            if tick < 12:
                assert (x, y) == start[:2] and speed == 0.
            if n._place is None and proposals > 0 and speed == 0.:
                break
        error = math.hypot(x - POINT[0], y - POINT[1])
        assert proposals > 0 and error <= n._goal_tol, (error, n._logger.text()[-3000:])
        assert speed == 0. and n._place is None and n._pub.published[-1] == ''
        n._tick()  # the same latched request cannot start the mission again
        assert n._place is None and n._pub.published[-1] == ''
        print(f'start={start}, final=({x:.3f}, {y:.3f}), error={error:.3f} m; {proposals} moving steps')
