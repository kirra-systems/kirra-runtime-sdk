"""R2 bench sensor policy and local, report-only systemd socket adapter.

No ROS dependency. The adapter runs under a different UID from the monitor.
"""
import argparse
import http.client
import json
import math
import os
from pathlib import Path
import socket
import ssl
import time

SOCKET = '/run/kirra-r2-sensors.sock'
PROFILE = '/etc/kirra/r2-sensors.json'
REPORT = '/fleet/diagnostics/report'
REQUIRED = {'lidar_front', 'wheel_encoders'}
TYPES = {'lidar_front': 'lidar', 'wheel_encoders': 'odometry',
         'depth_camera': 'camera', 'imu_primary': 'imu'}


def inventory(path):
    """Only explicitly installed sensors participate. Never infer from discovery."""
    items = json.loads(Path(path).read_text())
    if not isinstance(items, dict) or not REQUIRED <= items.keys() <= TYPES.keys():
        raise ValueError('R2 requires lidar_front and wheel_encoders and known IDs only')
    if any(not isinstance(v, str) or not v.strip() or v != v.strip() for v in items.values()):
        raise ValueError('provide the physical hardware ID for each installed sensor')
    if len(set(items.values())) != len(items):
        raise ValueError('duplicate hardware ID')
    return items


def plan(items, existing):
    """Generate reviewable API bodies. Never write fleet state or mint identities."""
    if not isinstance(existing, list) or any(
        not isinstance(x, str) or not x.strip() or x == 'r2-bench' for x in existing
    ):
        raise ValueError('supply the current r2-bench dependency list')
    return {
        'prerequisite_attested_nodes': ['r2-bench', *sorted(items)],
        '/fleet/assets/register': [
            dict(node_id=k, subsystem_type=TYPES[k], hardware_id=items[k])
            for k in sorted(items)
        ],
        '/fleet/dependencies': {
            'node_id': 'r2-bench', 'depends_on': sorted(set(existing).union(items)),
        },
    }


def send_report(payload):
    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as peer:
        peer.settimeout(0.5)
        peer.connect(SOCKET)
        peer.sendall(json.dumps(payload, allow_nan=False).encode())
        return int(peer.recv(16))


def forward(packet, items, token, context, last_sent):
    """Never accept a URL, headers, method, or arbitrary node from the client."""
    try:
        data = json.loads(packet)
    except (ValueError, RecursionError):
        return 400
    if not isinstance(data, dict) or data.keys() != {
        'source_node_id', 'confidence_score', 'hardware_fault_detected'
    }:
        return 400
    node = data['source_node_id']
    if not isinstance(node, str) or node not in items:
        return 403
    score = data['confidence_score']
    if type(score) not in (float, int) or not 0 <= score <= 1 or not math.isfinite(score):
        return 400
    if type(data['hardware_fault_detected']) is not bool:
        return 400
    # Bound the authenticated write rate even for a misbehaving local caller.
    now = time.monotonic()
    if node in last_sent and now - last_sent[node] < 0.05:
        return 429
    last_sent[node] = now
    conn = http.client.HTTPSConnection('127.0.0.1', 8443, timeout=0.35, context=context)
    try:
        conn.request('POST', REPORT, json.dumps(data, allow_nan=False), {
            'Content-Type': 'application/json', 'Authorization': 'Bearer ' + token,
        })
        response = conn.getresponse()
        if response.status != 200:
            return response.status
        body = json.loads(response.read(4096))
        if isinstance(body, dict) and body.get('accepted') is True and body.get('source_node_id') == node:
            return 200
        return 502
    except (ValueError, OSError, http.client.HTTPException):
        return 502
    finally:
        conn.close()


def serve(items):
    if os.getenv('LISTEN_PID') != str(os.getpid()) or os.getenv('LISTEN_FDS') != '1':
        raise RuntimeError('requires systemd socket activation')
    token = (Path(os.environ['CREDENTIALS_DIRECTORY']) / 'report-upstream').read_text().strip()
    if len(token) != 64 or any(c not in '0123456789abcdef' for c in token):
        raise ValueError('expected a dedicated minted API token')
    context = ssl.create_default_context(cafile='/etc/kirra/r2-report-ca.pem')
    with socket.socket(fileno=3) as listener:
        if listener.family != socket.AF_UNIX or listener.type != socket.SOCK_SEQPACKET:
            raise RuntimeError('unexpected listener')
        retry_at = 0.0
        last_sent = {}
        while True:
            peer, _ = listener.accept()
            with peer:
                peer.settimeout(0.5)
                try:
                    packet = peer.recv(1025)
                    status = 400
                    if 0 < len(packet) <= 1024:
                        if time.monotonic() < retry_at:
                            status = 429
                        else:
                            status = forward(packet, items, token, context, last_sent)
                            if status == 401:
                                retry_at = time.monotonic() + 5
                    peer.sendall(str(status).encode())
                except OSError:
                    continue


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--inventory', default=PROFILE)
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument('--serve', action='store_true')
    action.add_argument('--plan', metavar='CURRENT_DEPENDENCIES_JSON')
    args = parser.parse_args()
    sensors = inventory(args.inventory)
    if args.serve:
        serve(sensors)
    else:
        print(json.dumps(plan(sensors, json.loads(args.plan)), indent=2))
