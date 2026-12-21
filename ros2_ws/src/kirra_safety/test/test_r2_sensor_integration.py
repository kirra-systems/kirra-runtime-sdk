"""Run via unittest discovery with no ROS, hardware or external verifier."""
import http.client
import json
import os
from pathlib import Path
import runpy
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from types import SimpleNamespace
import unittest
from unittest.mock import MagicMock, patch

from test_sensor_monitor_diagnostics import load_monitor

HERE = Path(__file__).resolve().parent
PKG = HERE.parent / 'kirra_safety'
sys.path.insert(0, str(PKG))
try:
    import r2_sensors as adapter
finally:
    sys.path.pop(0)
FAULT = json.loads((HERE / 'data/r2_fault.json').read_text())


class SensorIntegration(unittest.TestCase):
    def setUp(self):
        mod = load_monitor()
        self.monitor = m = object.__new__(mod['SensorMonitor'])
        m._states = {k: mod['SensorState'](k, v) for k, v in adapter.TYPES.items()}
        m._report_ids = ['lidar_front', 'wheel_encoders']
        m._relay = MagicMock(return_value=200)
        m._auth_retry, m._delay, m._retry = 0, 1, {}
        m.get_logger = MagicMock()
        m._lidar_min_hz = 5
        m._odom_stale_s = 0.5

    def test_humble_fault_matches_rust_fixture_and_missing_odom_stays_zero(self):
        m = self.monitor
        m._on_scan(None)
        m._states['lidar_front'].hz_estimate = 10
        m._on_diagnostics(SimpleNamespace(status=[SimpleNamespace(name='lidar', level=b'\x02')]))
        m._report_all()
        self.assertEqual(m._relay.call_count, 2)
        self.assertEqual(m._relay.call_args_list[0].args[0], FAULT)
        self.assertEqual(m._relay.call_args.args[0]['confidence_score'], 0)

    def test_denial_stops_batch_and_recomputes_after_cooldown(self):
        m = self.monitor
        with patch('time.monotonic', return_value=100) as clock:
            m._relay.return_value = 401
            m._report_all()
            m._report_all()
            self.assertEqual(m._relay.call_count, 1)
            clock.return_value = 101
            m._relay.return_value = 403
            m._report_all()
            self.assertEqual(m._auth_retry, 103)
            clock.return_value = 103
            m._relay.return_value = 200
            m._on_odom(None)
            m._report_all()
            self.assertEqual(m._relay.call_count, 4)
            self.assertEqual(m._relay.call_args.args[0]['confidence_score'], 1)
            self.assertEqual(m._delay, 1)

    def test_bad_sensor_does_not_starve_other_reports(self):
        m = self.monitor
        m._relay.side_effect = [404, 200, 200]
        m._report_all()
        m._report_all()
        self.assertEqual(m._relay.call_count, 3)
        self.assertEqual(m._relay.call_args.args[0]['source_node_id'], 'wheel_encoders')

    def test_socket_failure_never_falls_back_to_admin(self):
        self.monitor._relay.side_effect = OSError()
        self.assertEqual(self.monitor._post_report('lidar_front', 1, False), 503)

    def test_profile_and_graph(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'sensors'
            for invalid in [{}, {'lidar_front': 'L'}, {'admin': 'x'},
                            {'lidar_front': 'L', 'wheel_encoders': 'L'}]:
                path.write_text(json.dumps(invalid))
                with self.assertRaises(ValueError):
                    adapter.inventory(path)
            path.write_text(json.dumps({'lidar_front': 'L', 'wheel_encoders': 'E'}))
            plan = adapter.plan(adapter.inventory(path), ['brake'])
            self.assertEqual(plan['/fleet/dependencies'], {
                'node_id': 'r2-bench', 'depends_on': ['brake', 'lidar_front', 'wheel_encoders']})
            self.assertEqual(len(plan['/fleet/assets/register']), 2)

    def test_reject_untrusted_input_before_http(self):
        with patch.object(http.client, 'HTTPSConnection') as connect:
            for change in [dict(source_node_id='r2-bench'), dict(source_node_id='imu_primary'),
                           dict(confidence_score=True), dict(confidence_score=float('nan')),
                           dict(confidence_score=1.1), dict(hardware_fault_detected=1),
                           dict(url='http://example.invalid')]:
                status = adapter.forward(json.dumps({**FAULT, **change}), adapter.REQUIRED, 'unused', None, {})
                self.assertIn(status, (400, 403))
            connect.assert_not_called()

    def test_verified_tls_hop(self):
        received = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                received.append((self.path, self.headers.get('Authorization'),
                                 json.loads(self.rfile.read(int(self.headers['Content-Length'])))))
                self.send_response(204)
                self.end_headers()

        with tempfile.TemporaryDirectory() as temp, HTTPServer(('127.0.0.1', 0), Handler) as server:
            server.timeout = 3
            cert, key = str(Path(temp) / 'cert'), str(Path(temp) / 'key')
            subprocess.run([
                'openssl', 'req', '-x509', '-nodes', '-newkey', 'rsa:2048', '-days', '1',
                '-subj', '/CN=localhost', '-addext', 'subjectAltName=IP:127.0.0.1',
                '-keyout', key, '-out', cert,
            ], check=True, stderr=subprocess.PIPE)
            ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            ctx.load_cert_chain(cert, key)
            server.socket = ctx.wrap_socket(server.socket, server_side=True)
            client = ssl.create_default_context(cafile=cert)
            thread = threading.Thread(target=server.handle_request)
            thread.start()
            conn = http.client.HTTPSConnection(*server.server_address, timeout=2, context=client)
            with patch.object(http.client, 'HTTPSConnection', return_value=conn) as connect:
                code = adapter.forward(json.dumps(FAULT), adapter.REQUIRED, 'test-only', client, {})
                self.assertEqual(code, 200)
                connect.assert_called_once_with('127.0.0.1', 8443, timeout=0.35, context=client)
            thread.join(3)
            self.assertEqual(received, [('/fleet/sensors/lidar_front/reported-health', 'Bearer test-only',
                                         {k: FAULT[k] for k in ('confidence_score', 'hardware_fault_detected')})])

    def test_unix_report_carries_no_credential(self):
        try:
            sock = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        except PermissionError:
            self.skipTest('sandbox forbids Unix sockets')
        with sock, tempfile.TemporaryDirectory() as tmp:
            addr = str(Path(tmp) / 'adapter.sock')
            sock.bind(addr)
            sock.listen()
            sock.settimeout(2)
            packets = []

            def relay():
                peer, _ = sock.accept()
                with peer:
                    packets.append(json.loads(peer.recv(1025)))
                    peer.sendall(b'200')

            thread = threading.Thread(target=relay)
            thread.start()
            with patch.object(adapter, 'SOCKET', addr):
                self.assertEqual(adapter.send_report(FAULT), 200)
            thread.join(2)
            self.assertEqual(packets, [FAULT])

    def test_posture_credentials_require_separate_https_ingress(self):
        with patch.dict(sys.modules, {name: MagicMock() for name in (
                'rclpy', 'rclpy.node', 'std_msgs.msg', 'geometry_msgs.msg')}):
            sys.modules["rclpy.node"].Node = object
            module = runpy.run_path(str(PKG / 'posture_subscriber.py'))
            access = module['posture_access']
            bridge = MagicMock()
            bridge._socket_mode = True
            bridge._last_stamp = None
            process = module['PostureSubscriber']._process_sse_block

            def deliver(posture, epoch, generation, kind='SYSTEM_POSTURE_TRANSITION'):
                event = dict(event_type=kind, fleet_posture=posture, posture=None,
                             epoch=epoch, generation=generation)
                process(bridge, 'data: ' + json.dumps(event))

            deliver('LockedOut', 5, 12)
            deliver('Nominal', 5, 11)
            deliver('Nominal', 4, 100)
            deliver('Nominal', 5, 12)
            deliver('Nominal', None, None)
            self.assertEqual(bridge._on_posture_change.call_count, 1)
            deliver('Nominal', 6, 1)
            deliver('LockedOut', 6, 1, 'SYSTEM_POSTURE_SNAPSHOT')
            self.assertEqual([call.args[0] for call in bridge._on_posture_change.call_args_list],
                             ['LockedOut', 'Nominal', 'LockedOut'])
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, CREDENTIALS_DIRECTORY=tmp):
            (Path(tmp) / 'posture-integrator').write_text('test-integrator')
            os.environ['KIRRA_R2_POSTURE_URL'] = 'http://localhost:8090'
            with self.assertRaises(ValueError):
                access()
            os.environ['KIRRA_R2_POSTURE_URL'] = 'https://ingress.example/'
            self.assertEqual(access(), ('https://ingress.example', 'test-integrator'))
