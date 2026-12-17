"""Local microphone-to-R2 simulator. One bounded audio clip, one isolated trip."""
import argparse
import contextlib
import json
import logging
import os
from pathlib import Path
import secrets
import signal
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from tempfile import TemporaryDirectory
from threading import Lock
from urllib.parse import urlsplit

import numpy as np
from pywhispercpp.model import Model

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(ROOT / 'robot'))
sys.path.insert(0, str(ROOT / 'ros2_ws/src/kirra_safety/test'))
from wake_word import transcript_tokens, wake_hit
from workbench_sim import run_trip

RATE = 16000
MAX_BYTES = 8 * RATE * 2
START = (0., 4., .10)
ASSETS = {'/': ('index.html', 'text/html'), '/app.js': ('app.js', 'text/javascript'),
          '/capture.js': ('capture.js', 'text/javascript'), '/style.css': ('style.css', 'text/css')}


def workbench_command(text):
    # ASR can spell the same spoken destination as either one word or two.
    # Normalize only that trailing compound, keeping every other token intact.
    if any(mark in text for mark in '()[]'):
        return None  # Keep uncertain/annotated speech out of motion commands.
    if any(char.isnumeric() for char in text):
        return None  # The wake tokenizer strips numbers from destination names.
    tokens = transcript_tokens(text)
    if tokens[-2:] == ['work', 'bench']:
        tokens[-2:] = ['workbench']
    # Require a leading, exact wake name and the complete destination command
    # in this utterance. A suffix, negation or extra instruction cannot drive.
    if not tokens or wake_hit(tokens[:1], [['mick']]) is None:
        return None
    if tokens[1:] not in (['go', 'to', 'the', 'workbench'], ['go', 'to', 'workbench']):
        return None
    return ' '.join(tokens)


def recognize(pcm, model):
    # The AudioWorklet supplies signed little-endian mono PCM at exactly 16 kHz.
    if len(pcm) < RATE // 2 or len(pcm) > MAX_BYTES or len(pcm) % 2:
        return None
    audio = np.frombuffer(pcm, dtype='<i2').astype(np.float32) / 32768.
    if np.max(np.abs(audio)) < .01:
        return None
    segments = model.transcribe(audio)
    return workbench_command(' '.join(s.text for s in segments))


class MicrophoneDemo(BaseHTTPRequestHandler):
    timeout = 10  # Bound idle connections, including while joining on shutdown.

    def log_message(self, *args):
        pass  # microphone requests and utterances stay out of access logs

    def do_GET(self):
        asset = ASSETS.get(urlsplit(self.path).path)
        if not asset:
            return self.send_error(404)
        name, content_type = asset
        data = (HERE / name).read_bytes()
        self.send_response(200)
        self.send_header('Content-Type', content_type + '; charset=utf-8')
        self.send_header('Cache-Control', 'no-store')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        if self.path != '/listen':
            return self.send_error(404)
        if not secrets.compare_digest(self.headers.get('X-Kirra-Session', ''), self.server.token):
            return self.send_error(403)
        if self.headers.get('Content-Type') != 'application/octet-stream':
            return self.send_error(415)
        try:
            size = int(self.headers.get('Content-Length', ''))
        except ValueError:
            return self.send_error(411)
        if not 0 < size <= MAX_BYTES or size % 2:
            return self.send_error(400)
        if not self.server.busy.acquire(blocking=False):
            return self.send_error(409)
        try:
            pcm = self.rfile.read(size)
            if len(pcm) != size:
                return self.send_error(400)
            self.send_response(200)
            self.send_header('Content-Type', 'application/x-ndjson')
            self.send_header('Cache-Control', 'no-store, no-transform')
            self.send_header('X-Accel-Buffering', 'no')
            self.end_headers()
            # Acknowledging the clip gives immediate feedback during inference.
            self.event('recognizing')
            command = recognize(pcm, self.server.model)
            del pcm
            if command is None:
                self.event('unmatched')
                return
            self.event('accepted')
            def observe(x, y, yaw, speed, blocked):
                self.event('pose', x=x, y=y, yaw=yaw, speed=speed, blocked=blocked)
            with TemporaryDirectory(prefix='kirra-voice-sim-') as tmp:
                _, _, error, _ = run_trip(Path(tmp), command, START, observe)
            self.event('arrived', distance=error)
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError, TimeoutError):
            pass  # leaving the page unwinds the fixture and tears down all sidecars
        except Exception as exc:
            logging.error('Simulator stopped (%s)', type(exc).__name__)
            with contextlib.suppress(OSError):
                self.event('failed')
        finally:
            self.server.busy.release()

    def event(self, state, **data):
        if self.server.stopping:
            raise ConnectionAbortedError('simulator is shutting down')
        line = json.dumps(dict(state=state, **data), allow_nan=False) + '\n'
        self.wfile.write(line.encode())
        self.wfile.flush()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--model', required=True, type=Path)
    parser.add_argument('--port', type=int, default=8765)
    args = parser.parse_args()
    if not args.model.is_file():
        parser.error('missing local Whisper model')
    directory = Path(os.environ.get('KIRRA_SIM_BIN_DIR', ROOT / 'target/debug'))
    for name in ('mick_service', 'planner_service', 'taj_service', 'kirra_verifier_service',
                 'libkirra_consumer_ffi.so'):
        if not (directory / name).is_file():
            parser.error(f'missing simulator component {directory / name}')
    model = Model(str(args.model.resolve()), language='en', n_threads=4, no_context=True,
                  print_progress=False, print_timestamps=False, redirect_whispercpp_logs_to=None)
    with ThreadingHTTPServer(('127.0.0.1', args.port), MicrophoneDemo) as http:
        # server_close joins non-daemon workers after each trip has unwound.
        http.daemon_threads = False
        http.timeout = .25
        http.stopping = False

        def stop(signum, frame):
            http.stopping = True

        signal.signal(signal.SIGINT, stop)
        signal.signal(signal.SIGTERM, stop)
        http.token = secrets.token_urlsafe(24)
        http.model = model
        http.busy = Lock()
        port = http.server_port
        print(f'Open http://localhost:{port}/#{http.token}', flush=True)
        if os.environ.get('CODESPACES') == 'true':
            print(f"Codespaces: https://{os.environ['CODESPACE_NAME']}-{port}."
                  f"{os.environ['GITHUB_CODESPACES_PORT_FORWARDING_DOMAIN']}/#{http.token}", flush=True)
        while not http.stopping:
            http.handle_request()


if __name__ == '__main__':
    main()
