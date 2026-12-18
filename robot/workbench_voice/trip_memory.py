"""Kirra World store and spoken recall for one running simulator."""
import base64
from contextlib import contextmanager, ExitStack
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory

import requests

from workbench_sim import MAP, PLACES, ROOT, sidecar


@contextmanager
def open_memory(directory, binaries):
    config = directory/'camera.json'
    settings = json.loads((ROOT/'deploy/systemd/world-sighting-config.example.json').read_text())
    settings.update(map=MAP, frame='map', places=[
        dict(key=name, x_m=p['x_m'], y_m=p['y_m']) for name, p in PLACES.items()])
    config.write_text(json.dumps(settings))
    db = {'KIRRA_WORLD_DB': str(directory/'memory.sqlite')}
    with ExitStack() as stack:
        explain = stack.enter_context(sidecar('world_explain_service', 'KIRRA_WORLD_EXPLAIN_ADDR', db))
        chat = stack.enter_context(sidecar('mick_chat_service', 'KIRRA_MICK_CHAT_ADDR', {
            'KIRRA_WORLD_EXPLAIN_URL': explain, 'KIRRA_MICK_CHAT_WARMUP': '0',
            'KIRRA_OLLAMA_URL': 'http://127.0.0.1:9'}))
        yield TripMemory(binaries/'world_sighting_writer', {**db, 'KIRRA_SIGHTING_CONFIG': str(config)}, chat, explain)


class TripMemory:
    def __init__(self, writer, env, chat, explain):
        self.writer, self.env, self.chat = writer, env, chat
        self.explain = explain
        self.incomplete = False

    def record(self, directory, sightings):
        if not sightings:
            return
        # The unique trip file is part of the writer's idempotent record identity.
        try:
            path = directory/'sightings.jsonl'
            path.write_text(''.join(json.dumps(row)+'\n' for row in sightings))
            subprocess.run([self.writer, path], env={**os.environ, **self.env},
                           check=True, capture_output=True, timeout=15)
        except (OSError, subprocess.SubprocessError):
            self.incomplete = True
            raise

    def last_place(self, label):
        """Return a registered landmark or a spoken refusal. World supplies no coordinates."""
        if not self.incomplete:
            try:
                response = requests.post(self.explain+'/where-is/current', json={'name': label}, timeout=5)
                response.raise_for_status()
                body = response.json()
                if body['outcome'] == 'not_seen':
                    return None, f"I haven't seen the {label}."
                if (body['outcome'] == 'located' and body['subject'] == label
                        and body['recency'] in ('recent', 'stale') and body['place'] in PLACES):
                    return body['place'], None
            except (requests.RequestException, ValueError, KeyError, TypeError):
                pass
        return None, f"I couldn't verify where I last saw the {label}."

    def answer(self, question):
        if self.incomplete:
            return "I couldn't save all my sightings on this trip."
        try:
            response = requests.post(self.chat+'/chat', json={'text': question}, timeout=5)
            response.raise_for_status()
            body = response.json()
            if body['ok'] and body['timing']['deterministic'] and isinstance(body['reply'], str):
                return body['reply']
        except (requests.RequestException, ValueError, KeyError, TypeError):
            pass
        return "I couldn't read my sighting memory."


def spoken_wav(text):
    # Keep reply text out of the filter expression. The browser plays this WAV
    # on the AudioContext unlocked by the original microphone tap.
    with TemporaryDirectory(prefix='kirra-answer-') as tmp:
        path = Path(tmp)
        (path/'reply.txt').write_text(text)
        subprocess.run(['ffmpeg', '-nostdin', '-loglevel', 'error', '-f', 'lavfi', '-i',
                        'flite=textfile=reply.txt:voice=slt', '-ac', '1', '-ar', '16000', 'reply.wav'],
                       cwd=path, check=True, capture_output=True, timeout=8)
        return base64.b64encode((path/'reply.wav').read_bytes()).decode('ascii')
