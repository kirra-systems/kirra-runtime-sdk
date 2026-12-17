"""Opt-in browser + real Whisper + governed R2 integration tests (Linux)."""
import os
from pathlib import Path
import re
import subprocess
import sys
import time

import pytest

HERE = Path(__file__).resolve().parent


@pytest.fixture(scope='module')
def demo(tmp_path_factory):
    model = os.environ.get('KIRRA_SIM_WHISPER_MODEL')
    if not model:
        pytest.skip('set KIRRA_SIM_WHISPER_MODEL to run the browser microphone tests')
    log = tmp_path_factory.mktemp('mic') / 'sim.log'
    with log.open('w') as output, subprocess.Popen(
            [sys.executable, str(HERE/'server.py'), '--port', '0', '--model', model],
            stdout=output, stderr=output) as proc:
        try:
            deadline = time.monotonic() + 25
            while time.monotonic() < deadline:
                match = re.search(r'Open (http://localhost:\d+/#\S+)', log.read_text())
                if match:
                    yield match[1]
                    return
                assert proc.poll() is None, log.read_text()
                time.sleep(.1)
            pytest.fail('simulator did not start')
        finally:
            proc.terminate()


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
