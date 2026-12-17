"""Opt-in browser + real Whisper + governed R2 integration tests (Linux)."""
from contextlib import contextmanager
import json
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


@contextmanager
def running_demo(log):
    model = os.environ.get('KIRRA_SIM_WHISPER_MODEL')
    if not model:
        pytest.skip('set KIRRA_SIM_WHISPER_MODEL to run the browser microphone tests')
    with log.open('w') as output, subprocess.Popen(
            [sys.executable, str(HERE/'server.py'), '--port', '0', '--model', model],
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


@pytest.fixture(scope='module')
def demo(tmp_path_factory):
    with running_demo(tmp_path_factory.mktemp('mic') / 'sim.log') as (_, url):
        yield url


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
    wav = tmp_path/'microphone.wav'
    subprocess.run(['ffmpeg','-nostdin','-loglevel','error','-f','lavfi','-i',
                    f"flite=text='{phrase}':voice=slt",'-af','adelay=1200,apad=pad_dur=1.5',
                    '-ar','48000','-ac','1',str(wav)], check=True)
    args = ['--use-fake-device-for-media-stream','--use-fake-ui-for-media-stream',
            f'--use-file-for-fake-audio-capture={wav}']
    with sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=os.environ.get('KIRRA_TEST_CHROMIUM'), args=args)
        try:
            page = browser.new_page(permissions=['microphone'])
            page.add_init_script("""const media = navigator.mediaDevices;
                const capture = media.getUserMedia.bind(media);
                media.getUserMedia = async options => {
                    const stream = await capture(options);
                    window.micTrack = stream.getAudioTracks()[0];
                    return stream;
                };""")
            page.goto(demo)
            page.get_by_role('button',name='Turn on microphone').click()
            if expected.startswith('Arrived'):
                page.get_by_text('Waiting for the barrier to clear…').wait_for(timeout=40000)
                page.get_by_text('Approaching the workbench…').wait_for()
            page.get_by_text(expected,exact=False).wait_for(timeout=70000)
            assert page.evaluate('window.micTrack.readyState') == 'ended'
            if expected.startswith('Arrived'):
                assert float(page.locator('#distance').inner_text().split()[0]) <= .25
                assert page.locator('#speed').inner_text() == '0.00 m/s'
            else:
                assert page.locator('#distance').inner_text() == '3.00 m to workbench'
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
    from server import workbench_command
    assert workbench_command('Mick, go to the work bench.') == 'mick go to the workbench'
    assert workbench_command('Mick, go to workbench!') == 'mick go to workbench'
    assert workbench_command('Nick, go to the work bench.') is None
    assert workbench_command('Mick, do not go to the work bench.') is None
    assert workbench_command('Mick, go to the work bench then turn.') is None
    assert workbench_command('Mick, [do not] go to the work bench.') is None

    assert workbench_command('Mick, go to the workbench 2') is None
    assert workbench_command('Mick, go to workbench2') is None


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
            # The dedicated process group contains the server and its four Rust
            # services. Signal just the server and verify the entire group exits.
            processes = subprocess.check_output(['ps', '-eo', 'pgid='], text=True)
            assert processes.split().count(str(proc.pid)) == 5
            proc.send_signal(stop_signal)
            assert proc.wait(timeout=8) == 0
            with pytest.raises(ProcessLookupError):
                os.killpg(proc.pid, 0)
