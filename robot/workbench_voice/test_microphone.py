"""Opt-in browser + real Whisper + governed R2 integration tests (Linux)."""
from contextlib import contextmanager
import json
import math
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import time
from urllib.request import Request, urlopen

import pytest

HERE = Path(__file__).resolve().parent
pytestmark = pytest.mark.skipif(
    not os.environ.get('KIRRA_SIM_WHISPER_MODEL'),
    reason='set KIRRA_SIM_WHISPER_MODEL to run the browser microphone tests',
)


@contextmanager
def running_demo(log, *args):
    model = os.environ['KIRRA_SIM_WHISPER_MODEL']
    with log.open('w') as output, subprocess.Popen(
            [sys.executable, str(HERE/'server.py'), '--port', '0', '--model', model, *args],
            stdout=output, stderr=output, start_new_session=True) as proc:
        try:
            deadline = time.monotonic() + 25
            while time.monotonic() < deadline:
                match = re.search(r'Open (http://localhost:\d+/#\S+)', log.read_text())
                if match:
                    yield proc, match[1]
                    return
                assert proc.poll() is None, log.read_text()
                time.sleep(.1)
            pytest.fail('simulator did not start')
        finally:
            proc.terminate()


@pytest.fixture
def demo(tmp_path):
    with running_demo(tmp_path / 'sim.log') as (_, url):
        yield url


def file_mic_args(tmp_path, phrase):
    wav = tmp_path/'microphone.wav'
    subprocess.run(['ffmpeg','-nostdin','-loglevel','error','-f','lavfi','-i',
                    f"flite=text='{phrase}':voice=slt",'-af','adelay=1200,apad=pad_dur=1.5',
                    '-ar','48000','-ac','1',str(wav)], check=True)
    return ['--use-fake-device-for-media-stream','--use-fake-ui-for-media-stream',
            f'--use-file-for-fake-audio-capture={wav}']


def expose_mic_track(page):
    page.add_init_script("""const media = navigator.mediaDevices;
        const capture = media.getUserMedia.bind(media);
        media.getUserMedia = async options => {
            const stream = await capture(options);
            window.micTrack = stream.getAudioTracks()[0];
            return stream;
        };""")


@pytest.mark.parametrize(('phrase', 'expected'), [
    ('Mick, go to the workbench.', 'Arrived and stopped'),
    ('Go to the workbench.', 'R2 stayed parked'),
    ('Nick, go to the workbench.', 'R2 stayed parked'),
    ('Mick.', 'R2 stayed parked'),
    ('Mick, go to the kitchen.', 'R2 stayed parked'),
    ('Mick, do not go to the workbench.', 'R2 stayed parked'),
])
def test_microphone_trip(demo, tmp_path, phrase, expected):
    from playwright.sync_api import sync_playwright
    args = file_mic_args(tmp_path, phrase)
    with sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=os.environ.get('KIRRA_TEST_CHROMIUM'), args=args)
        try:
            page = browser.new_page(permissions=['microphone'])
            expose_mic_track(page)
            page.goto(demo)
            page.get_by_role('button',name='Turn on microphone').click()
            if expected.startswith('Arrived'):
                page.get_by_text('Waiting for the barrier to clear…').wait_for(timeout=40000)
                page.get_by_text('Approaching the workbench…').wait_for()
            page.get_by_text(expected,exact=False).wait_for(timeout=70000)
            assert page.evaluate('window.micTrack.readyState') == 'live'
            page.get_by_role('button', name='End session').click()
            page.wait_for_function("window.micTrack.readyState === 'ended'")
            if expected.startswith('Arrived'):
                assert float(page.locator('#distance').inner_text().split()[0]) <= .25
                assert page.locator('#speed').inner_text() == '0.00 m/s'
            else:
                assert page.locator('#distance').inner_text() == '3.00 m to workbench'
        finally:
            browser.close()


@pytest.mark.parametrize('end_session', ['button', 'disconnect'])
def test_end_session_while_driving(tmp_path, end_session):
    from playwright.sync_api import sync_playwright
    args = file_mic_args(tmp_path, 'Mick, go to the workbench.')
    with running_demo(tmp_path/'end.log') as (_, url), sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=os.environ.get('KIRRA_TEST_CHROMIUM'), args=args)
        try:
            page = browser.new_page(permissions=['microphone'])
            expose_mic_track(page)
            page.goto(url)
            mic = page.get_by_role('button', name='Turn on microphone')
            mic.click()
            page.wait_for_function("parseFloat(document.querySelector('#speed').textContent) >= .2")
            if end_session == 'disconnect':
                page.evaluate("micTrack.stop(); micTrack.dispatchEvent(new Event('ended'))")
                expected = 'Microphone disconnected.'
            else:
                page.get_by_role('button', name='End session').click()
                expected = 'Stopped. Turn on the microphone to give a new command.'
            # The button becomes available after the refreshed pose and key are applied.
            page.get_by_role('button', name='Turn on microphone', disabled=False).wait_for()
            assert page.locator('#status').inner_text() == expected
            assert page.locator('#speed').inner_text() == '0.00 m/s'
            assert page.locator('#mic-state').inner_text() == 'Mic off'
            distance = page.locator('#distance').inner_text()
            assert .25 < float(distance.split()[0]) < 3.
            page.reload()
            page.get_by_text('Stopped. Turn on the microphone to give a new command.').wait_for()
            assert page.locator('#distance').inner_text() == distance
        finally:
            browser.close()


def test_capture_discards_utterance_started_during_recognition(demo):
    from playwright.sync_api import sync_playwright
    args = ['--use-fake-device-for-media-stream', '--use-fake-ui-for-media-stream']
    with sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=os.environ.get('KIRRA_TEST_CHROMIUM'), args=args)
        try:
            page = browser.new_page(permissions=['microphone'])
            # Deliver exact worklet blocks across a delayed recognition response.
            # Different amplitudes let us identify which utterance was submitted.
            page.add_init_script("""window.AudioWorkletNode = class {
              constructor(context) {
                const node = context.createGain();
                node.gain.value = 0;
                node.port = {};
                window.blocks = (value, count) => {
                  for (let i=0; i<count; i++)
                    node.port.onmessage?.({data:new Float32Array(1024).fill(value)});
                };
                return node;
              }
            };
            const originalFetch = window.fetch.bind(window);
            window.clips = [];
            window.fetch = async (url, options) => {
              if (url !== '/listen') return originalFetch(url, options);
              clips.push([...new Set(new Int16Array(options.body))]);
              if (clips.length === 1) await new Promise(resolve => window.release = resolve);
              return new Response(JSON.stringify({state:'unmatched'}) + '\\n');
            };""")
            page.goto(demo)
            page.get_by_role('button', name='Turn on microphone').click()
            page.get_by_text('Pause before speaking…').wait_for()
            page.evaluate('blocks(0, 16)')
            page.get_by_text('Listening. Say the full phrase.').wait_for()
            page.evaluate('blocks(.1, 6); blocks(0, 16)')
            page.wait_for_function('clips.length === 1')
            # Speech begins while the previous command is still being decoded.
            page.evaluate('blocks(.2, 8); release()')
            page.get_by_text('R2 stayed parked', exact=False).wait_for()
            # A short internal pause and a voiced suffix belong to that same
            # utterance. Only the following complete utterance can be sent.
            page.evaluate('blocks(0, 4); blocks(.3, 8); blocks(0, 16); blocks(.5, 8); blocks(0, 16)')
            page.wait_for_function('clips.length >= 2')
            assert page.evaluate('clips.slice(1)') == [[0, 16384]]
        finally:
            browser.close()


def test_cancel_pending_permission(demo):
    from playwright.sync_api import sync_playwright
    with sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=os.environ.get('KIRRA_TEST_CHROMIUM'))
        try:
            page = browser.new_page()
            page.add_init_script("""navigator.mediaDevices.getUserMedia = () =>
                new Promise(resolve => {window.grant = resolve;});""")
            page.goto(demo)
            page.get_by_role('button', name='Turn on microphone').click()
            page.wait_for_function('typeof window.grant === "function"')
            page.get_by_role('button', name='Cancel').click()
            page.get_by_text('Canceled.', exact=True).wait_for()
            page.evaluate("""window.grant({getTracks: () => [
                {stop: () => window.released = true}
            ]})""")
            page.wait_for_function('window.released === true')
            assert page.locator('#speed').inner_text() == '0.00 m/s'
        finally:
            browser.close()


def test_recognition_spelling_variants(demo):
    from server import VisitObject, spoken_command
    assert spoken_command('Mick, go to the work bench.') == 'mick go to the workbench'
    assert spoken_command('Mick, go to workbench!') == 'mick go to workbench'
    assert spoken_command('Nick, go to the work bench.') is None
    assert spoken_command('Mick, do not go to the work bench.') is None
    assert spoken_command('Mick, go to the work bench then turn.') is None
    assert spoken_command('Mick, [do not] go to the work bench.') is None

    assert spoken_command('Mick, go to the workbench 2') is None
    assert spoken_command('Mick, go to workbench2') is None
    assert spoken_command('Mick, go to the charger.') == 'mick go to the charger'
    for phrase in ('Mick, go to the charger 2', 'Nick, go to the charger',
                   'go to the charger', 'Mick, do not go to the charger', 'Mick, go to the workbench then the charger'):
        assert spoken_command(phrase) is None
    assert spoken_command('Mick, take me to the red cup.') == VisitObject('red cup')
    for phrase in ('take me to the red cup', 'Nick, take me to the red cup',
                   'Mick, do not take me to the red cup', 'Mick, take me to the red cup then drive'):
        assert spoken_command(phrase) is None
    assert spoken_command('Mick, stop!') == 'mick stop'
    for phrase in ('stop', 'Nick, stop', 'Mick, do not stop', 'Mick, stop then go'):
        assert spoken_command(phrase) is None


def test_only_verified_landmarks_can_start_a_visit(monkeypatch):
    from unittest.mock import Mock
    monkeypatch.syspath_prepend(str(HERE.parents[1]/'ros2_ws/src/kirra_safety/test'))
    import trip_memory

    memory = trip_memory.TripMemory(None, {}, None, 'http://localhost')
    response = Mock()
    monkeypatch.setattr(trip_memory.requests, 'post', lambda *args, **kwargs: response)
    located = dict(outcome='located', subject='red cup', place='charger', recency='stale')
    response.json.return_value = located
    assert memory.last_place('red cup') == ('charger', None)
    for body in (dict(outcome='ambiguous'), dict(outcome='unavailable'), {},
                 {**located, 'subject': 'blue box'}, {**located, 'place': 'unknown'}):
        response.json.return_value = body
        place, refusal = memory.last_place('red cup')
        assert place is None and refusal


def test_inspection_needs_a_visible_cup_at_the_remembered_landmark():
    from server import camera_sightings, visible_at_place

    # Both positions are in front and close to R2. Only one is at the bench.
    def frame(cup_x, yaw=0.):
        return camera_sightings(2.9, 4., yaw, 123, {'red cup': (cup_x, 4.)})
    assert visible_at_place(frame(3.5), 'red cup', 'workbench')
    assert frame(3.8) and not visible_at_place(frame(3.8), 'red cup', 'workbench')
    assert not visible_at_place(frame(3.5, math.pi), 'red cup', 'workbench')


def test_memory_before_first_drive(demo):
    base, token = demo.split('/#')
    pcm = subprocess.check_output([
        'ffmpeg', '-nostdin', '-loglevel', 'error', '-f', 'lavfi', '-i',
        "flite=text='Mick, where did you see the red cup?':voice=slt",
        '-ar', '16000', '-ac', '1', '-f', 's16le', 'pipe:1'])
    req = Request(base+'/listen', data=pcm, headers={'Content-Type':'application/octet-stream',
                                                     'X-Kirra-Session':token})
    with urlopen(req, timeout=15) as response:
        events = [json.loads(line) for line in response]
    assert [e['state'] for e in events] == ['recognizing', 'answer']
    assert events[-1]['text'] == "I haven't seen the red cup."


@pytest.mark.parametrize('stop_signal', [signal.SIGINT, signal.SIGTERM])
def test_shutdown_reaps_active_trip(tmp_path, stop_signal):
    with running_demo(tmp_path / 'shutdown.log') as (proc, url):
        pcm = subprocess.check_output([
            'ffmpeg', '-nostdin', '-loglevel', 'error', '-f', 'lavfi', '-i',
            "flite=text='Mick, go to the workbench.':voice=slt",
            '-af', 'adelay=250,apad=pad_dur=0.9', '-ar', '16000', '-ac', '1',
            '-f', 's16le', 'pipe:1'])
        base, token = url.split('/#')
        request = Request(base + '/listen', data=pcm, headers={
            'Content-Type': 'application/octet-stream', 'X-Kirra-Session': token})
        with urlopen(request, timeout=30) as response:
            for line in response:
                if json.loads(line)['state'] == 'pose':
                    break
            else:
                pytest.fail('did not start a trip')
            # The dedicated process group contains the server and its six Rust
            # services. Signal just the server and verify the entire group exits.
            processes = subprocess.check_output(['ps', '-eo', 'pgid='], text=True)
            assert processes.split().count(str(proc.pid)) == 7
            proc.send_signal(stop_signal)
            assert proc.wait(timeout=8) == 0
            with pytest.raises(ProcessLookupError):
                os.killpg(proc.pid, 0)


def speech(phrase, voice):
    import base64
    raw = subprocess.check_output([
        'ffmpeg', '-nostdin', '-loglevel', 'error', '-f', 'lavfi', '-i',
        f"flite=text='{phrase}':voice={voice}", '-ar', '16000', '-ac', '1',
        '-f', 's16le', 'pipe:1'])
    return base64.b64encode(raw).decode()



def install_spoken_mic(page):
    page.add_init_script("""navigator.mediaDevices.getUserMedia = async () => {
      const ctx = new AudioContext({sampleRate:16000});
      await ctx.resume();
      const dest = ctx.createMediaStreamDestination();
      window.say = encoded => {
        const bytes = Uint8Array.from(atob(encoded), c=>c.charCodeAt(0));
        const samples = new Int16Array(bytes.buffer);
        const clip = ctx.createBuffer(1,samples.length,16000);
        clip.copyToChannel(Float32Array.from(samples,s=>s/32768),0);
        const source = ctx.createBufferSource();
        source.buffer=clip; source.connect(dest); source.start(ctx.currentTime+.3);
      };
      window.micTrack = dest.stream.getAudioTracks()[0];
      window.micOpens = (window.micOpens || 0) + 1;
      return dest.stream;
    };""")
    page.add_init_script("""window.played = [];
      const connect = AudioBufferSourceNode.prototype.connect;
      AudioBufferSourceNode.prototype.connect = function(target, ...args) {
        if (target === this.context.destination) {
          const clip = this.buffer;
          this.addEventListener('ended', () => played.push({
            duration:clip.duration, audible:clip.getChannelData(0).some(s=>Math.abs(s)>.02)
          }));
        }
        return connect.call(this, target, ...args);
      };""")


@pytest.mark.parametrize('when', ['blocked', 'moving', 'halfway'])
def test_spoken_stop_and_fresh_restart(tmp_path, when):
    """Drive Web Audio into the page's mic at measured points in a real trip."""
    from playwright.sync_api import sync_playwright
    from urllib.error import HTTPError

    go = speech('Mick, go to the workbench.', 'slt')
    destination = 'charger' if when == 'halfway' else 'workbench'
    resume = speech('Mick, go to the charger.', 'slt') if when == 'halfway' else go
    stop = speech('Mick, stop.', 'awb' if when == 'blocked' else 'rms')
    wrong_name = speech('Nick, stop.', 'rms')
    with running_demo(tmp_path/'stop.log') as (_, url), sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=os.environ.get('KIRRA_TEST_CHROMIUM'))
        try:
            page = browser.new_page()
            install_spoken_mic(page)
            stops = []
            trips = []
            clips = []
            page.on('response', lambda r: stops.append(r) if r.url.endswith('/stop') else None)
            page.on('response', lambda r: trips.append(r) if r.url.endswith('/listen') else None)
            page.on('request', lambda r: clips.append(r.post_data_buffer) if r.url.endswith('/listen') else None)
            page.goto(url)
            mic = page.get_by_role('button', name='Turn on microphone')
            mic.click()
            page.get_by_text('Listening. Say the full phrase.').wait_for()
            page.evaluate('encoded => window.say(encoded)', go)
            page.get_by_text('Waiting for the barrier to clear…').wait_for()
            if when == 'moving':
                page.wait_for_function("parseFloat(document.querySelector('#speed').textContent) >= .2")
                page.evaluate('encoded => window.say(encoded)', wrong_name)
                page.get_by_role('status').filter(has_text='Stop not recognized.').wait_for()
                assert stops[-1].json() == {'matched': False}
            if when == 'halfway':
                # Start speaking before the midpoint so capture, recognition
                # and braking can finish around the middle of the 3 m route.
                page.wait_for_function("parseFloat(document.querySelector('#distance').textContent) <= 2.23")
            page.evaluate('encoded => window.say(encoded)', stop)
            page.get_by_text('Stopped. Listening for a new Mick command.').wait_for()
            assert stops and stops[-1].json()['matched']
            events = [json.loads(line) for line in trips[0].body().splitlines()]
            poses = [e for e in events if e['state'] == 'pose']
            clear_rest = [e for e in poses if e['stopping'] and not e['blocked'] and e['speed'] == 0]
            assert len(clear_rest) >= 6
            assert all((e['x'], e['y'], e['yaw']) == tuple(events[-1]['pose']) for e in clear_rest)
            if when == 'blocked':
                assert any(e['blocked'] and e['stopping'] for e in poses)
                assert all(e['speed'] == 0 for e in poses)
            else:
                assert any(e['speed'] > 0 and not e['blocked'] for e in poses)
            assert page.locator('#speed').inner_text() == '0.00 m/s'
            distance = float(page.locator('#distance').inner_text().split()[0])
            if when == 'blocked':
                assert distance == 3.0
            elif when == 'halfway':
                assert 1.2 <= distance <= 1.8
            else:
                assert .25 < distance < 3.0

            base, token = url.split('/#')
            def state():
                request = Request(base+'/state', headers={'X-Kirra-Session':token})
                with urlopen(request) as response:
                    return json.load(response)
            held = state()
            # Replaying the previously accepted start clip with its original
            # headers must not restart this held chassis.
            def assert_replay_refused(clip, key):
                replay = Request(base+'/listen', data=clip, headers={
                    'Content-Type':'application/octet-stream', 'X-Kirra-Session':token,
                    'X-Kirra-Start':key})
                with pytest.raises(HTTPError) as refused:
                    urlopen(replay)
                assert refused.value.code == 409
            assert_replay_refused(clips[0], '')
            if when == 'halfway':
                page.evaluate('encoded => window.say(encoded)', speech('Go to the charger.', 'slt'))
                page.get_by_text('R2 stayed parked', exact=False).wait_for()
                rejected = [json.loads(line)['state'] for line in trips[-1].body().splitlines()]
                assert rejected == ['recognizing', 'unmatched']
                assert state() == held
                # Leave the very same mic open in silence. No motion, auto-resume
                # or new capture request may occur without another utterance.
                page.wait_for_timeout(10000)
                assert len(trips) == 2
                assert page.evaluate("window.micOpens === 1 && window.micTrack.readyState === 'live'")
            else:
                if when == 'blocked':
                    page.get_by_role('button', name='End session').click()
                    page.wait_for_function("window.micTrack.readyState === 'ended'")
                page.reload()
                page.get_by_text('Stopped. Turn on the microphone to give a new command.').wait_for()
                mic.click()
                page.get_by_text('Listening. Say the full phrase.').wait_for()
            assert state() == held
            assert page.locator('#speed').inner_text() == '0.00 m/s'
            assert float(page.locator('#distance').inner_text().split()[0]) == distance
            page.evaluate('encoded => window.say(encoded)', resume)
            page.get_by_text(f'Approaching the {destination}…').wait_for()
            assert page.locator('#distance').inner_text().endswith(' m to '+destination)
            page.get_by_text('Arrived and stopped', exact=False).wait_for(timeout=50000)
            assert float(page.locator('#distance').inner_text().split()[0]) <= .25
            resumed = [json.loads(line) for line in trips[-1].body().splitlines()]
            accepted = next(e for e in resumed if e['state'] == 'accepted')
            assert (accepted['pose'], accepted['destination']) == (held['pose'], destination)
            if when == 'halfway':
                assert any(e['state'] == 'sighting' and e['label'] == 'red cup' for e in events)
                assert page.locator('#camera').inner_text() == 'Camera saw the red cup.'
                last = [e for e in resumed if e['state'] == 'pose'][-1]
                xy = (last['x'], last['y'])
                assert math.dist(xy, (4., 4.65)) <= .25
                assert math.dist(xy, (3., 4.)) > .75
                assert last['speed'] == 0
                print(f'Workbench distance at stop: {distance:.2f} m; '
                      f'charger arrival: {resumed[-1]["distance"]:.3f} m from goal')

            assert page.locator('#speed').inner_text() == '0.00 m/s'
            arrived = state()
            assert arrived['arrived'] and arrived['destination'] == destination
            assert resumed[-1]['key'] == arrived['key']
            assert arrived['key'] not in ('', held['key']) and not arrived['held']
            assert_replay_refused(clips[0], '')
            assert_replay_refused(clips[-1], held['key'])
            assert state() == arrived
            if when == 'halfway':
                for index, (label, expected) in enumerate([
                    ('red cup', 'I saw the red cup at the workbench'),
                    ('blue box', "I haven't seen the blue box.")], start=1):
                    question = speech(f'Mick, where did you see the {label}?', 'slt')
                    page.evaluate('encoded => window.say(encoded)', question)
                    page.locator('#answer').filter(has_text=expected).wait_for()
                    page.wait_for_function(f'played.length === {index}')
                    playback = page.evaluate('played.at(-1)')
                    assert playback['audible'] and playback['duration'] > .5
                    reply = [json.loads(line) for line in trips[-1].body().splitlines()]
                    assert [e['state'] for e in reply] == ['recognizing', 'answer']
                    assert state() == arrived
                    print(f"Mick: {reply[-1]['text']}")
                assert page.evaluate('window.micOpens') == 1
            # The open tab can send the next utterance with its new key.
            page.evaluate('encoded => window.say(encoded)', wrong_name)
            page.get_by_text('R2 stayed parked', exact=False).wait_for()
            page.reload()
            page.get_by_role('button', name='Turn on microphone', disabled=False).wait_for()
            assert page.locator('#status').inner_text() == f'Parked at the {destination}.'
        finally:
            browser.close()


@pytest.mark.parametrize('scene', ['stationary', 'moved', 'unseen'])
def test_visit_remembered_cup_from_charger(tmp_path, scene):
    from playwright.sync_api import sync_playwright

    with running_demo(tmp_path/'return.log', '--cup-scene', scene) as (_, url), sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=os.environ.get('KIRRA_TEST_CHROMIUM'))
        try:
            page = browser.new_page()
            install_spoken_mic(page)
            responses = []
            page.on('response', lambda r: responses.append(r) if r.url.endswith('/listen') else None)
            page.goto(url)
            page.get_by_role('button', name='Turn on microphone').click()
            page.get_by_text('Listening. Say the full phrase.').wait_for()
            def say(phrase, voice='slt'):
                page.evaluate('encoded => window.say(encoded)', speech(phrase, voice))
            def events():
                return [json.loads(line) for line in responses[-1].body().splitlines()]
            def state():
                return page.evaluate("""async () => (await fetch('/state', {headers:{
                    'X-Kirra-Session':location.hash.slice(1)}})).json()""")
            say('Mick, go to the charger.')
            page.get_by_text('Arrived and stopped', exact=False).wait_for(timeout=65000)
            docked = state()
            assert docked['arrived'] and docked['destination'] == 'charger'
            assert any(e.get('label') == 'red cup' for e in events()) == (scene != 'unseen')
            say('Take me to the red cup.')
            page.get_by_text('R2 stayed parked', exact=False).wait_for()
            assert state() == docked
            say('Mick, take me to the red cup.')
            if scene == 'unseen':
                page.get_by_text("I haven't seen the red cup.", exact=True).wait_for()
                page.wait_for_function('played.some(p=>p.audible)')
                assert [e['state'] for e in events()] == ['recognizing', 'answer']
                assert state() == docked
                return
            page.get_by_text('Approaching the workbench…').wait_for()
            if scene == 'stationary':
                page.wait_for_function("parseFloat(document.querySelector('#speed').textContent) >= .15")
                say('Mick, stop.', 'rms')
                page.get_by_text('Stopped. Listening for a new Mick command.').wait_for()
                held = state()
                stopped_events = events()
                assert held['held'] and not held['arrived'] and held['pose'] != docked['pose']
                assert stopped_events[-1]['state'] == 'stopped'
                assert not any(e['state'] in ('inspection','answer','arrived') for e in stopped_events)
                assert page.locator('#speed').inner_text() == '0.00 m/s'
                page.wait_for_timeout(1500)
                assert state() == held
                say('Mick, take me to the red cup.')
            found = scene == 'stationary'
            expected = 'I see the red cup.' if found else "I saw it here earlier, but I don't see it now."
            page.locator('#answer').get_by_text(expected, exact=True).wait_for(timeout=180000)
            page.wait_for_function('played.some(p=>p.audible)')
            trip = events()
            assert [e['state'] for e in trip[-3:]] == ['arrived', 'inspection', 'answer']
            if scene == 'moved':
                # The relocated cup was visible on the loop, outside the bench inspection area.
                assert any(e['state'] == 'sighting' and e['label'] == 'red cup' for e in trip)
            assert trip[-2] == dict(state='inspection', label='red cup', visible=found)
            accepted = next(e for e in trip if e['state'] == 'accepted')
            assert accepted['pose'] == (held if found else docked)['pose']
            assert any(e['state'] == 'pose' and e['speed'] > 0 for e in trip)
            parked = state()
            assert parked['arrived'] and parked['destination'] == 'workbench'
            assert math.dist(parked['pose'][:2], (3., 4.)) <= .25
            assert page.locator('#speed').inner_text() == '0.00 m/s'
            assert page.evaluate('window.micOpens') == 1
        finally:
            browser.close()
