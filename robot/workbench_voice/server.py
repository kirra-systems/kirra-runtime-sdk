"""Local microphone-to-R2 simulator with interruptible, isolated workbench trips."""
import argparse
import contextlib
from dataclasses import dataclass, field
import json
import logging
import os
from pathlib import Path
import secrets
import signal
import subprocess
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from tempfile import TemporaryDirectory
from threading import Event, Lock
from urllib.parse import urlsplit

import numpy as np
from pywhispercpp.model import Model

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(ROOT / 'robot'))
sys.path.insert(0, str(ROOT / 'ros2_ws/src/kirra_safety/test'))
from wake_word import transcript_tokens, wake_hit
from workbench_sim import PLACES, run_trip
from workbench_camera import OBJECTS, camera_sightings, visible_at_place
from trip_memory import open_memory, spoken_wav

RATE = 16000
MAX_BYTES = 8 * RATE * 2
START = (0., 4., .10)
ASSETS = {'/': ('index.html', 'text/html'), '/app.js': ('app.js', 'text/javascript'),
          '/capture.js': ('capture.js', 'text/javascript'), '/style.css': ('style.css', 'text/css')}


# Surveyed forward-only approach from the charger. Each waypoint is admitted as
# a named place and driven by the same planner, verifier and signed consumer.
# The last leg faces the bench so the fixed camera can inspect it at rest.
BENCH_RETURN = ((4.49, 5.18), (4.72, 6.02), (4.38, 6.83), (3.60, 7.30),
                (2.70, 7.26), (1.95, 6.75), (1.59, 5.90), (1.65, 5.00), (2.15, 4.23))


@dataclass(frozen=True)
class Parked:
    key: str = field(default_factory=lambda: secrets.token_urlsafe(18))
    pose: tuple = START
    barrier_ticks: int = 50
    held: bool = False
    destination: str = 'workbench'
    arrived: bool = False
    remaining_waypoints: tuple = ()


@dataclass(frozen=True)
class MemoryQuestion:
    text: str


@dataclass(frozen=True)
class VisitObject:
    label: str


def spoken_command(text):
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
    for prefix in (['where', 'did', 'you', 'see', 'the'], ['where', 'is', 'the']):
        if tokens[1:1+len(prefix)] == prefix and ' '.join(tokens[1+len(prefix):]) in OBJECTS:
            return MemoryQuestion(' '.join(tokens))
    if tokens[1:] == ['take', 'me', 'to', 'the', 'red', 'cup']:
        return VisitObject('red cup')
    if tokens[1:] == ['stop']:
        return 'mick stop'
    if tokens[-1] not in PLACES or tokens[1:-1] not in (['go', 'to', 'the'], ['go', 'to']):
        return None
    return ' '.join(tokens)


def recognize(pcm, model):
    # The AudioWorklet supplies signed little-endian mono PCM at exactly 16 kHz.
    if len(pcm) < RATE // 2 or len(pcm) > MAX_BYTES or len(pcm) % 2:
        return None
    audio = np.frombuffer(pcm, dtype='<i2').astype(np.float32) / 32768.
    if np.max(np.abs(audio)) < .01:
        return None
    # Worklet block boundaries give the same phrase variable leading silence
    # in a long-lived stream. Align every utterance the same way as a stop,
    # keeping all speech and pauses between the first and last audible samples.
    audible = np.flatnonzero(np.abs(audio) > .002)
    audio = np.pad(audio[audible[0]:audible[-1]+1], (RATE//4, 9*RATE//10))
    segments = model.transcribe(audio)
    return spoken_command(' '.join(s.text for s in segments))


class MicrophoneDemo(BaseHTTPRequestHandler):
    timeout = 10  # Bound idle connections, including while joining on shutdown.

    def log_message(self, *args):
        pass  # microphone requests and utterances stay out of access logs

    def do_GET(self):
        if self.path == '/state':
            if not self.authorized():
                return self.send_error(403)
            busy = self.server.busy.locked()
            parked = self.server.parked
            return self.json_reply(dict(key=parked.key, pose=parked.pose, held=parked.held,
                                        places=PLACES, destination=parked.destination, arrived=parked.arrived, busy=busy))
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

    def authorized(self):
        return secrets.compare_digest(self.headers.get('X-Kirra-Session', ''), self.server.token)

    def json_reply(self, value):
        data = json.dumps(value).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Cache-Control', 'no-store')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def speak(self, text):
        try:
            wav = spoken_wav(text)
        except (OSError, subprocess.SubprocessError):
            wav = None
        self.event('answer', text=text, wav=wav)

    def do_POST(self):
        if self.path not in ('/listen', '/stop'):
            return self.send_error(404)
        if not self.authorized():
            return self.send_error(403)
        if self.headers.get('Content-Type') != 'application/octet-stream':
            return self.send_error(415)
        try:
            size = int(self.headers.get('Content-Length', ''))
        except ValueError:
            return self.send_error(411)
        if not 0 < size <= MAX_BYTES or size % 2:
            return self.send_error(400)
        if self.path == '/stop':
            return self.stop_trip(size)
        if not self.server.busy.acquire(blocking=False):
            return self.send_error(409)
        interrupted = False
        try:
            parked = self.server.parked
            pose, barrier_ticks = parked.pose, parked.barrier_ticks
            if self.headers.get('X-Kirra-Start', '') != parked.key:
                return self.send_error(409)
            pcm = self.rfile.read(size)
            if len(pcm) != size:
                return self.send_error(400)
            self.send_response(200)
            self.send_header('Content-Type', 'application/x-ndjson')
            self.send_header('Cache-Control', 'no-store, no-transform')
            self.send_header('X-Accel-Buffering', 'no')
            self.end_headers()
            self.event('recognizing')
            with self.server.decoder:
                command = recognize(pcm, self.server.model)
            del pcm
            if command is None or command == 'mick stop':
                self.event('unmatched')
                return
            if isinstance(command, MemoryQuestion):
                self.speak(self.server.memory.answer(command.text))
                return
            visit = isinstance(command, VisitObject)
            remaining = ()
            if visit:
                destination, refusal = self.server.memory.last_place(command.label)
                if refusal:
                    self.speak(refusal)
                    return
                if parked.held and parked.destination == destination:
                    remaining = parked.remaining_waypoints
                elif destination == 'workbench' and pose[0] > PLACES['workbench']['x_m']:
                    remaining = BENCH_RETURN
            else:
                destination = command.split()[-1]
            trip_key, stop = secrets.token_urlsafe(18), Event()
            interrupted = True
            last_pose = pose
            barrier_present = bool(barrier_ticks)
            with self.server.trip_lock:
                self.server.active_trip = (trip_key, stop)
            self.event('accepted', trip=trip_key, pose=pose, destination=destination, held=parked.held,
                       inspecting=command.label if visit else None)
            held = False
            sightings = []
            spotted = set()

            def observe(x, y, yaw, speed, blocked):
                nonlocal last_pose, barrier_present
                last_pose, barrier_present = (x, y, yaw), blocked
                if not blocked:
                    frame = camera_sightings(x, y, yaw, time.time_ns()//10**6, self.server.objects)
                    sightings.extend(frame)
                    for record in frame:
                        label = record['label']
                        if label not in spotted:
                            spotted.add(label)
                            self.event('sighting', label=label)
                self.event('pose', x=x, y=y, yaw=yaw, speed=speed, blocked=blocked,
                           stopping=stop.is_set())

            def stopped(final_pose):
                nonlocal held, interrupted
                held, interrupted = True, False
                # Only a new capture bearing this post-stop key may start again.
                self.server.parked = Parked(pose=final_pose, barrier_ticks=0, held=True,
                                            destination=destination, remaining_waypoints=remaining)
                with self.server.trip_lock:
                    self.server.active_trip = None
                self.event('stopped', key=self.server.parked.key, pose=final_pose)

            with TemporaryDirectory(prefix='kirra-voice-sim-') as tmp:
                try:
                    while True:
                        waypoint = remaining[0] if remaining else None
                        leg = Path(tmp)/f'leg-{len(remaining)}'
                        leg.mkdir()
                        target = 'return waypoint' if waypoint else destination
                        leg_command = f'mick go to the {target}' if visit else command
                        _, _, error, _ = run_trip(leg, leg_command, last_pose, observe,
                                                  stop_requested=stop, on_stopped=stopped,
                                                  barrier_ticks=barrier_ticks, waypoint=waypoint)
                        if held or not remaining:
                            break
                        remaining = remaining[1:]
                        barrier_ticks = 0
                    # Retire the stop listener at rest before flushing memory.
                    # A stop acknowledged on the final tick wins over inspection.
                    with self.server.trip_lock:
                        self.server.active_trip = None
                    if stop.is_set() and not held:
                        stopped(last_pose)
                finally:
                    self.server.memory.record(Path(tmp), sightings)
            if not held:
                interrupted = False
                self.server.parked = Parked(pose=last_pose, barrier_ticks=0,
                                            destination=destination, arrived=True)
                if destination == 'charger' and self.server.cup_scene == 'moved':
                    self.server.objects['red cup'] = (.8, 6.9)
                self.event('arrived', distance=error, key=self.server.parked.key)
                if visit:
                    frame = camera_sightings(*last_pose, time.time_ns()//10**6, self.server.objects)
                    # Match a fresh detection near the remembered landmark at rest.
                    found = visible_at_place(frame, command.label, destination)
                    self.event('inspection', label=command.label, visible=found)
                    self.speak(f'I see the {command.label}.' if found else
                               "I saw it here earlier, but I don't see it now.")
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError, TimeoutError):
            pass
        except Exception as exc:
            logging.error('Simulator stopped (%s)', type(exc).__name__)
            with contextlib.suppress(OSError):
                self.event('failed')
        finally:
            if interrupted:
                # The isolated chassis is gone. Invalidate the old start clip
                # and preserve its last sampled position for an explicit retry.
                self.server.parked = Parked(pose=last_pose, held=True, destination=destination,
                                            barrier_ticks=barrier_ticks if barrier_present else 0,
                                            remaining_waypoints=remaining)
            with self.server.trip_lock:
                self.server.active_trip = None
            self.server.busy.release()

    def stop_trip(self, size):
        trip = self.server.active_trip
        if trip is None or self.headers.get('X-Kirra-Trip') != trip[0]:
            return self.send_error(409)
        pcm = self.rfile.read(size)
        if len(pcm) != size:
            return self.send_error(400)
        if not self.server.decoder.acquire(blocking=False):
            return self.send_error(429)
        try:
            if self.server.active_trip is not trip:
                return self.send_error(409)
            matched = recognize(pcm, self.server.model) == 'mick stop'
        finally:
            self.server.decoder.release()
        with self.server.trip_lock:
            if self.server.active_trip is not trip:
                return self.send_error(409)
            if matched:
                trip[1].set()
        self.json_reply(dict(matched=matched))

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
    parser.add_argument('--cup-scene', choices=('stationary', 'moved', 'unseen'), default='stationary',
                        help='keep the cup at the bench, move it after docking, or start it out of view')
    args = parser.parse_args()
    if not args.model.is_file():
        parser.error('missing local Whisper model')
    directory = Path(os.environ.get('KIRRA_SIM_BIN_DIR', ROOT / 'target/debug'))
    for name in ('mick_service', 'planner_service', 'taj_service', 'kirra_verifier_service',
                 'libkirra_consumer_ffi.so', 'world_sighting_writer', 'world_explain_service', 'mick_chat_service'):
        if not (directory / name).is_file():
            parser.error(f'missing simulator component {directory / name}')
    model = Model(str(args.model.resolve()), language='en', n_threads=4, no_context=True,
                  print_progress=False, print_timestamps=False, redirect_whispercpp_logs_to=None)
    with contextlib.ExitStack() as stack:
        directory = directory.resolve()
        world = stack.enter_context(TemporaryDirectory(prefix='kirra-sim-memory-'))
        memory = stack.enter_context(open_memory(Path(world), directory))
        # Close and join HTTP workers before closing the store's sidecars.
        http = stack.enter_context(ThreadingHTTPServer(('127.0.0.1', args.port), MicrophoneDemo))
        http.memory = memory
        http.cup_scene = args.cup_scene
        http.objects = dict(OBJECTS)
        if args.cup_scene == 'unseen':
            http.objects['red cup'] = (.3, .6)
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
        http.decoder = Lock()
        http.trip_lock = Lock()
        http.parked = Parked(key='')  # Keep the initial start compatible with existing clients.
        http.active_trip = None
        port = http.server_port
        print(f'Open http://localhost:{port}/#{http.token}', flush=True)
        if os.environ.get('CODESPACES') == 'true':
            print(f"Codespaces: https://{os.environ['CODESPACE_NAME']}-{port}."
                  f"{os.environ['GITHUB_CODESPACES_PORT_FORWARDING_DOMAIN']}/#{http.token}", flush=True)
        while not http.stopping:
            http.handle_request()


if __name__ == '__main__':
    main()
