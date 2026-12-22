"""Software-in-the-loop R2 fixture shared by regression tests and the microphone demo."""
import base64
import contextlib
import json
import math
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import time
from types import SimpleNamespace as NS

from unittest.mock import patch

from test_occy_doer_async import LaserScan, _await_idle, _node
from kirra_safety.bound_proposal import parse_bound_proposal

ROOT = Path(__file__).resolve().parents[4]
sys.path.insert(0, str(ROOT / 'robot'))
from kirra_ffi import BoundKirraConsumer, split_bound_v3_frame  # noqa: E402
from voice_turn_router import handle_turn  # noqa: E402

MAP = 'workbench-sim'
BASE = 'base_link'
# Bench, charger and turn lane are inside this 10 m by 9 m simulated room.
WEST, EAST, SOUTH, NORTH = -2., 8., 0., 9.
POINT = (3., 4.)  # Shared workbench landmark for navigation and memory tests.
PLACES = {
    'workbench': dict(id='bench', name='Workbench', aliases=['the workbench'],
                      x_m=POINT[0], y_m=POINT[1], heading_rad=0.),
    'charger': dict(id='charger', name='Charger', aliases=['the charger'],
                    x_m=4., y_m=4.65, heading_rad=0.),
}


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
        raise FileNotFoundError(f'missing required simulator binary {binary}')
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
                raise RuntimeError(f'{name} failed to become ready')
            yield url
        finally:
            proc.terminate()


# A signed release expires 200 ms after the verifier mints it
# (ROS_BOUND_RELEASE_LIFETIME_MS), by the verifier's wall clock. On a stalled CI
# runner the response can reach the consumer after that: a genuinely late frame.
# The consumer still refuses it (EXPIRED, 105), and the trip treats that tick as
# a dropped frame, as the robot would, running the consumer's stop tick instead.
# Only refusals proved late against the signed expiry are tolerated, and only a few.
EXPIRED = 105
MAX_LATE_RELEASES = 8


def signed_expiry_ms(payload):
    # RosBoundCommandPayload layout: issued_at_ms [16:24], expires_at_ms [24:32].
    return int.from_bytes(payload[24:32], 'little')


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


def run_trip(tmp_path, transcript, start, observe, *, check_unknown=False,
             stop_requested=None, on_stopped=None, barrier_ticks=12, waypoint=None):
    from voice_route import RouteKind, classify_transcript
    decision = classify_transcript(transcript)
    if decision.kind is not RouteKind.DESTINATION or decision.destination.kind != 'named_place':
        raise ValueError('expected a named simulator destination')
    places = PLACES
    if waypoint is not None:
        places = {**PLACES, 'return waypoint': dict(id='return-waypoint', name='Return waypoint',
                  aliases=[], x_m=waypoint[0], y_m=waypoint[1], heading_rad=0.)}
    place = places.get(decision.destination.query)
    if place is None:
        raise ValueError('unknown simulator destination')
    target = (place['x_m'], place['y_m'])
    registry = dict(version=1, map_id=MAP, places=list(places.values()))
    path = tmp_path / 'places.json'
    path.write_text(json.dumps(registry))
    with contextlib.ExitStack() as stack:
        mick = stack.enter_context(sidecar('mick_service', 'KIRRA_MICK_ADDR',
                                           {'KIRRA_DEST_PLACES_PATH': str(path),
                                            'KIRRA_SIM_LITERAL_STOP': '1'}))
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
        # Route only to the ephemeral simulator service. Restore the caller's
        # environment after dispatch.
        with patch.dict(os.environ, {'KIRRA_MICK_INTENT_URL': mick}):
            if check_unknown:
                handle_turn('Mick, go to the tool shed', 1, None)
                assert requests.get(mick+'/motion/last', timeout=1).json() == {}
            time.sleep(.003)
            handle_turn(transcript, 2, None)
        latch = requests.get(mick+'/motion/last', timeout=1).json()
        if (latch.get('destination') or {}).get('destination_id') != place['id']:
            raise RuntimeError("Mick did not admit the selected destination")
        x, y, yaw = start
        speed = 0.
        proposals = 0
        late = 0
        at_target = math.dist(start[:2], target) <= n._goal_tol
        destination_identity = (latch['at_ms'], 'destination', latch['seq'])
        holding = False
        rest_pose = None
        clear_rest_ticks = 0
        for tick in range(320):
            time.sleep(.10)
            if not holding and stop_requested is not None and stop_requested.is_set():
                with patch.dict(os.environ, {'KIRRA_MICK_INTENT_URL': mick}):
                    handle_turn('mick stop', 3, None)
                latest = requests.get(mick+'/motion/last', timeout=1).json()
                if latest.get('intent') != {'intent': 'hold'}:
                    raise RuntimeError('Mick did not admit the hold')
                holding = True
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
                         ((EAST-x, dx), (WEST-x, dx), (NORTH-y, dy), (SOUTH-y, dy))
                         if abs(d) > 1e-8 and distance/d > 0]
                ranges.append(min(walls) + .001 * math.sin(tick + i))
            if tick < barrier_ticks:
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
            released = False
            if interceptor._pub_release.published:
                frame = bytes(interceptor._pub_release.published.pop().data)
                payload, token = split_bound_v3_frame(frame)
                arrived_ms = time.time_ns()//10**6
                result = consumer.on_frame_v3(payload, token, arrived_ms)
                if result.write:
                    released = True
                    speed = result.linear
                    yaw += result.angular * .1
                    proposals += int(speed > 0)
                else:
                    assert (result.refusal_code == EXPIRED
                            and arrived_ms >= signed_expiry_ms(payload)), result.refusal_code
                    late += 1
                    if late > MAX_LATE_RELEASES:
                        raise RuntimeError(f'{late} signed releases arrived after expiry')
            else:
                assert proposal is None, interceptor._pub_action.published[-1].data
            if not released:
                stopped = consumer.on_tick(time.time_ns()//10**6)
                if stopped.write:
                    speed = stopped.linear
                    yaw += stopped.angular * .1
            x += speed * math.cos(yaw) * .1
            y += speed * math.sin(yaw) * .1
            if holding:
                if proposal is not None or n._place is not None:
                    raise RuntimeError('stopped mission retained a motion proposal or goal')
                if rest_pose is not None and (speed != 0. or (x, y, yaw) != rest_pose):
                    raise RuntimeError('chassis moved after coming to rest')
                if speed == 0.:
                    rest_pose = (x, y, yaw)
                    if tick >= barrier_ticks:
                        clear_rest_ticks += 1
            observe(x, y, yaw, speed, tick < barrier_ticks)
            if tick < barrier_ticks:
                assert (x, y) == start[:2] and speed == 0.
            if holding and clear_rest_ticks >= 6:
                if on_stopped is not None:
                    on_stopped(rest_pose)
                return x, y, math.dist((x, y), target), proposals
            destination_used = n._last_motion == destination_identity
            if (not holding and n._place is None and speed == 0. and destination_used
                    and (proposals or at_target)):
                break
        error = math.dist((x, y), target)
        if holding or not (destination_used and (proposals or at_target)
                and error <= n._goal_tol and speed == 0.
                and n._place is None and n._pub.published[-1] == ''):
            raise RuntimeError(f'trip did not finish at rest within tolerance ({error:.3f} m)')
        n._tick()
        if n._place is not None or n._pub.published[-1] != '':
            raise RuntimeError('a completed trip restarted from the latched command')
        return x, y, error, proposals
