const listen = document.querySelector('#listen');
const micState = document.querySelector('#mic-state');
const status = document.querySelector('#status');
const canvas = document.querySelector('canvas');
const ctx = canvas.getContext('2d');
const token = location.hash.slice(1);
let active;
let startKey = '';
let trail = [];
let places, destination;
let wideView = false;
const scale = () => wideView ? 76 : 155;
const mapX = x => (wideView ? 255 : 100) + x * scale();
const mapY = y => (wideView ? 308 : 223) - (y - 4) * scale();

function render(x, y, yaw, speed, blocked) {
  const px = mapX(x), py = mapY(y);
  ctx.clearRect(0, 0, canvas.width, canvas.height);
  ctx.strokeStyle = '#2b4540'; ctx.lineWidth = 1;
  for (let i = 0; i < 900; i += 46) { ctx.beginPath(); ctx.moveTo(i, 0); ctx.lineTo(i, 360); ctx.stroke(); }
  for (let i = 0; i < 360; i += 46) { ctx.beginPath(); ctx.moveTo(0, i); ctx.lineTo(900, i); ctx.stroke(); }
  ctx.font = '24px system-ui';
  for (const [key, place] of Object.entries(places)) {
    const gx = mapX(place.x_m), gy = mapY(place.y_m);
    const selected = key === destination;
    ctx.strokeStyle = selected ? '#80efb8' : '#8ba79c';
    ctx.fillStyle = selected ? '#325948' : '#233b34';
    ctx.lineWidth = selected ? 3 : 1;
    ctx.beginPath(); ctx.arc(gx, gy, .25 * scale(), 0, Math.PI*2); ctx.fill(); ctx.stroke();
    ctx.fillStyle = '#dce9e1'; ctx.beginPath(); ctx.arc(gx, gy, 4, 0, Math.PI*2); ctx.fill();
    ctx.textAlign = 'center';
    ctx.fillText(place.name, gx, gy - .25 * scale() - 12);
  }
  ctx.textAlign = 'start';
  if (blocked) { ctx.fillStyle = '#e6aa63'; ctx.fillRect(mapX(.22), mapY(4)-26, 8, 54); }
  ctx.strokeStyle = '#6bbb98'; ctx.lineWidth = 3; ctx.beginPath();
  trail.forEach(([tx, ty], i) => i ? ctx.lineTo(tx, ty) : ctx.moveTo(tx, ty)); ctx.stroke();
  ctx.save(); ctx.translate(px, py); ctx.rotate(-yaw);
  ctx.fillStyle = '#78eab0'; ctx.fillRect(-24, -16, 48, 32);
  ctx.fillStyle = '#113428'; ctx.fillRect(10, -10, 7, 20);
  ctx.strokeStyle = '#a8cbb9'; ctx.lineWidth = 5;
  for (const wheel of [-19, 19]) { ctx.beginPath(); ctx.moveTo(-18,wheel); ctx.lineTo(16,wheel); ctx.stroke(); }
  ctx.restore(); ctx.fillStyle = '#dbede2'; ctx.fillText('R2', px-16, Math.min(py+54, canvas.height-8));
  const goal = places[destination];
  document.querySelector('#distance').textContent = Math.hypot(goal.x_m-x, goal.y_m-y).toFixed(2)+' m to '+destination;
  document.querySelector('#speed').textContent = speed.toFixed(2)+' m/s';
}


async function withMicrophone(signal, useMic) {
  if (!navigator.mediaDevices?.getUserMedia || !window.AudioContext)
    throw Error('Open the printed localhost or HTTPS link in a browser with microphone access.');
  const audio = new AudioContext({sampleRate:16000});
  let stream, node;
  try {
    await audio.resume();
    if (audio.sampleRate !== 16000) throw Error('This browser could not open a 16 kHz audio stream.');
    signal.throwIfAborted();
    await audio.audioWorklet.addModule('/capture.js');
    signal.throwIfAborted();
    node = new AudioWorkletNode(audio,'kirra-capture');
    stream = await new Promise((resolve, reject) => {
      const cancel = () => reject(Error('Canceled.'));
      signal.addEventListener('abort', cancel, {once:true});
      navigator.mediaDevices.getUserMedia({audio:{channelCount:1,echoCancellation:true}})
        .then(granted => {
          if (signal.aborted) granted.getTracks().forEach(track => track.stop());
          else resolve(granted);
        }, reject)
        .finally(() => signal.removeEventListener('abort', cancel));
    });
    signal.throwIfAborted();
    audio.createMediaStreamSource(stream).connect(node);
    // The worklet emits microphone data to the page and silence to the output.
    node.connect(audio.destination);
    listen.textContent = 'End session';
    micState.textContent = 'Mic on';
    status.textContent = 'Pause before speaking…';
    const pauseFrames = .9 * audio.sampleRate;
    let quietFrames = 0, firstPause = true, captureBlock;
    // Track speech even while decoding or retiring a trip. A listener that
    // attaches mid-utterance must discard its suffix through the next pause.
    node.port.onmessage = ({data}) => {
      let energy = 0;
      for (const sample of data) energy += sample * sample;
      const voiced = Math.sqrt(energy / data.length) >= .009;
      const afterPause = quietFrames >= pauseFrames;
      quietFrames = voiced ? 0 : Math.min(pauseFrames, quietFrames + data.length);
      if (firstPause && quietFrames >= pauseFrames) {
        firstPause = false;
        status.textContent = 'Listening. Say the full phrase.';
      }
      captureBlock?.(data, voiced, afterPause);
    };
    // Keep this same device open across the trip so the user can interrupt it.
    const nextClip = clipSignal => new Promise((resolve, reject) => {
      clipSignal.throwIfAborted();
      const pre = [], chunks = [];
      let started=false, frames=0, oversized=false;
      const finish = (value, error) => {
        captureBlock = null;
        clipSignal.removeEventListener('abort', cancel);
        track.removeEventListener('ended', disconnected);
        if (error) reject(error); else resolve(value);
      };
      const cancel = () => finish(null, Error('Canceled.'));
      const disconnected = () => finish(null, Error('Microphone disconnected.'));
      const track = stream.getAudioTracks()[0];
      if (track.readyState === 'ended') return disconnected();
      clipSignal.addEventListener('abort', cancel, {once:true});
      track.addEventListener('ended', disconnected, {once:true});
      captureBlock = (data, voiced, afterPause) => {
        if (!started && !voiced) { pre.push(data); if(pre.length>4)pre.shift(); return; }
        if (!started && !afterPause) return;
        if (!started) { started=true; chunks.push(...pre); frames=pre.length*1024; }
        frames+=data.length;
        if (frames > 8*16000) oversized=true;
        if (!oversized) chunks.push(data);
        if (quietFrames >= pauseFrames) {
          // Discard a long utterance through its trailing silence. A suffix
          // of that same utterance must never become a fresh command.
          if (oversized) { finish(null); return; }
          const pcm = new DataView(new ArrayBuffer(frames*2));
          let i=0;
          for(const chunk of chunks) for(const s of chunk) pcm.setInt16(2*i++,Math.round(Math.max(-1,Math.min(1,s))*32767),true);
          finish(pcm.buffer);
        }
      };
    });
    async function playReply(encoded) {
      const bytes = Uint8Array.from(atob(encoded), c => c.charCodeAt(0));
      const buffer = await audio.decodeAudioData(bytes.buffer);
      signal.throwIfAborted();
      const source = audio.createBufferSource();
      source.buffer = buffer;
      source.connect(audio.destination);
      const stop = () => source.stop();
      try {
        await new Promise(resolve => {
          source.onended = resolve;
          signal.addEventListener('abort', stop, {once:true});
          source.start();
        });
        signal.throwIfAborted();
      } finally {
        signal.removeEventListener('abort', stop);
        source.disconnect();
      }
    }
    return await useMic(nextClip, playReply);
  } finally {
    if (node) { node.port.onmessage=null; node.disconnect(); }
    stream?.getTracks().forEach(t=>t.stop());
    await audio.close();
  }
}

async function listenForStop(trip, nextClip, signal) {
  while (!signal.aborted) {
    const pcm = await nextClip(signal);
    if (!pcm) continue;
    const res = await fetch('/stop', {method:'POST', signal, body:pcm, headers:{
      'Content-Type':'application/octet-stream', 'X-Kirra-Session':token, 'X-Kirra-Trip':trip}});
    if (res.status === 429) continue;
    if (res.status === 409) return; // Trip finished during recognition.
    if (!res.ok) throw Error('Stop listener lost the simulator connection.');
    if ((await res.json()).matched) return;
    micState.textContent='Mic on. Stop not recognized. Say “Mick, stop” again.';
  }
}

async function drive(pcm, signal, onAccepted, onParked, playReply) {
  const res = await fetch('/listen',{method:'POST',headers:{'Content-Type':'application/octet-stream',
    'X-Kirra-Session':token,'X-Kirra-Start':startKey},body:pcm,signal});
  if (!res.ok) throw Error(res.status===409?'Trip state changed. Reload to see the current position.':
    res.status===403?'Open the complete link printed by the simulator.':'Simulator unavailable. Try again.');
  const reader = res.body.getReader(), decoder = new TextDecoder();
  let buffer='', outcome;
  for (;;) {
    const {value,done} = await reader.read();
    if(done) break;
    buffer+=decoder.decode(value,{stream:true});
    let cut;
    while((cut=buffer.indexOf('\n'))>=0) {
      const e=JSON.parse(buffer.slice(0,cut)); buffer=buffer.slice(cut+1);
      if(e.state==='recognizing') status.textContent='Recognizing speech…';
      if(e.state==='unmatched') {status.textContent='Wake word and command didn’t match. R2 stayed parked.'; outcome=e.state;}
      if(e.state==='sighting') document.querySelector('#camera').textContent='Camera saw the '+e.label+'.';
      if(e.state==='answer') {
        document.querySelector('#answer').textContent=e.text;
        status.textContent='Mick is answering…';
        try {
          if (!e.wav) throw Error('No reply audio.');
          await playReply(e.wav);
          status.textContent='Parked. Listening for a new Mick command.';
        } catch {
          signal.throwIfAborted();
          status.textContent='Audio unavailable. Read Mick’s answer below. Still listening.';
        }
        outcome=e.state;
      }
      if(e.state==='accepted') {
        if (e.inspecting || !e.held) {
          trail=[]; wideView=Boolean(e.inspecting);
        }
        if (e.inspecting) {
          document.querySelector('#answer').textContent='';
          document.querySelector('#camera').textContent='Returning to check the '+e.inspecting+'.';
        }
        destination=e.destination;
        trail.push([mapX(e.pose[0]), mapY(e.pose[1])]);
        render(...e.pose,0,false); onAccepted(e.trip);
        status.textContent='Heard Mick. Starting the simulator…';
      }
      if(e.state==='pose') {
        trail.push([mapX(e.x),mapY(e.y)]);
        render(e.x,e.y,e.yaw,e.speed,e.blocked);
        status.textContent=e.stopping?'Stopping. Holding position…':e.blocked?'Waiting for the barrier to clear…':'Approaching the '+destination+'…';
      }
      if(e.state==='arrived' || e.state==='stopped') onParked();
      if(e.state==='inspection') document.querySelector('#camera').textContent=
        e.visible ? 'Camera confirms the '+e.label+'.' : 'The '+e.label+' is out of view here.';
      if(e.state==='stopped') {
        startKey=e.key; outcome=e.state;
      }
      if(e.state==='arrived') {startKey=e.key;status.textContent='Arrived and stopped '+Math.round(e.distance*100)+' cm from the '+destination+'. Listening for your question.'; outcome=e.state;}
      if(e.state==='failed') throw Error('Simulation stopped before arrival. Try again.');
    }
  }
  if(!outcome) throw Error('Lost the simulator connection before the trip finished.');
  return outcome;
}

listen.onclick=async()=>{
  if(active) {active.abort();return;}
  const control=new AbortController(); active=control;
  listen.textContent='Cancel'; status.textContent='Opening microphone…';
  try {
    await withMicrophone(control.signal, async (nextClip, playReply) => {
      for (;;) {
        const pcm=await nextClip(control.signal);
        if (!pcm) continue;
        const stopListener = new AbortController();
        let listening, outcome, listenerError;
        try {
          outcome=await drive(pcm, control.signal, trip => {
            micState.textContent='Mic on. Listening for “Mick, stop”';
            listening=listenForStop(trip, nextClip, stopListener.signal).catch(error => {
              if (!stopListener.signal.aborted) { listenerError=error; control.abort(error); }
            });
          }, () => stopListener.abort(), playReply);
        } finally {
          stopListener.abort();
          await listening;
          if (listenerError) throw listenerError;
        }
        micState.textContent='Mic on';
        // The trip response is closed and its stop listener has released the worklet.
        // Only now capture a new utterance using the post-stop start key.
        if (outcome==='stopped') status.textContent='Stopped. Listening for a new Mick command.';
      }
    });
  } catch(e) {
    status.textContent=control.signal.aborted && control.signal.reason?.name==='AbortError'?'Canceled.':e.name==='NotAllowedError'?
      'Microphone permission was denied. Allow it in your browser and try again.':
      e.name==='NotFoundError'?'No microphone found. Connect one and try again.':e.message;
  } finally {
    micState.textContent='Mic off';
    listen.disabled=true;
    listen.textContent='Turn on microphone';
    // Closing an in-flight stream retires its trip and rotates the start key.
    if (control.signal.aborted) {
      const failureMessage=control.signal.reason?.name==='AbortError' ? '' : status.textContent;
      await loadParkedState({waitForIdle:true, failureMessage});
    } else listen.disabled=false;
    active=null;
  }
};
async function loadParkedState({waitForIdle=false, failureMessage=''}={}) {
  listen.disabled=true;
  if (!token) { status.textContent='Open the complete link printed by the simulator.'; return; }
  try {
    let state;
    const deadline=performance.now()+10000;
    do {
      const res=await fetch('/state',{headers:{'X-Kirra-Session':token}});
      if (!res.ok) throw Error();
      state=await res.json();
      if (!waitForIdle || !state.busy) break;
      if (performance.now()>deadline) throw Error();
      await new Promise(resolve => setTimeout(resolve, 150));
    } while (true);
    const {key,pose,held}=state;
    places=state.places; destination=state.destination;
    if (mapY(pose[1]) < 45 || mapX(pose[0]) > 840) wideView=true;
    startKey=key; render(...pose,0,false);
    if (state.arrived && !failureMessage) status.textContent='Parked at the '+destination+'.';
    if (held && !failureMessage) status.textContent='Stopped. Turn on the microphone to give a new command.';
    listen.disabled=false;
  } catch {
    status.textContent=[failureMessage, 'Could not open the simulator. Use the full link and reload.']
      .filter(Boolean).join(' ');
  }
}
loadParkedState();
window.addEventListener('pagehide',()=>active?.abort());
