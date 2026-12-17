const listen = document.querySelector('#listen');
const status = document.querySelector('#status');
const canvas = document.querySelector('canvas');
const ctx = canvas.getContext('2d');
const token = location.hash.slice(1);
let active;
let startKey = '';
let trail = [];
let places, destination;
const scale = 155;
const mapX = x => 100 + x * scale;
const mapY = y => 223 - (y - 4) * scale;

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
    ctx.beginPath(); ctx.arc(gx, gy, .25 * scale, 0, Math.PI*2); ctx.fill(); ctx.stroke();
    ctx.fillStyle = '#dce9e1'; ctx.beginPath(); ctx.arc(gx, gy, 4, 0, Math.PI*2); ctx.fill();
    ctx.textAlign = 'center';
    ctx.fillText(place.name, gx, gy - .25 * scale - 12);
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
  ctx.restore(); ctx.fillStyle = '#dbede2'; ctx.fillText('R2', px-16, py+54);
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
    status.textContent = 'Listening. Say the full phrase.';
    // Keep this same device open across the trip so the user can interrupt it.
    const nextClip = (clipSignal, initial) => new Promise((resolve, reject) => {
      clipSignal.throwIfAborted();
      const pre = [], chunks = [];
      let started=false, quiet=0, frames=0, timer;
      const finish = (value, error) => {
        clearTimeout(timer);
        node.port.onmessage = null;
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
      if (initial) timer = setTimeout(() => finish(null, Error('No complete phrase heard. Try again.')), 14000);
      node.port.onmessage = ({data}) => {
        let energy=0;
        for (const s of data) energy += s*s;
        const voiced = Math.sqrt(energy/data.length) >= .009;
        if (!started && !voiced) { pre.push(data); if(pre.length>4)pre.shift(); return; }
        if (!started) { started=true; chunks.push(...pre); frames=pre.length*1024; }
        chunks.push(data); frames+=data.length;
        quiet = voiced ? 0 : quiet+data.length;
        if (frames > 8*16000) { finish(null, initial ? Error('Phrase was too long. Try one short command.') : null); return; }
        if (quiet >= .9*16000) {
          const pcm = new DataView(new ArrayBuffer(frames*2));
          let i=0;
          for(const chunk of chunks) for(const s of chunk) pcm.setInt16(2*i++,Math.round(Math.max(-1,Math.min(1,s))*32767),true);
          finish(pcm.buffer);
        }
      };
    });
    return await useMic(nextClip);
  } finally {
    if (node) { node.port.onmessage=null; node.disconnect(); }
    stream?.getTracks().forEach(t=>t.stop());
    await audio.close();
  }
}

async function listenForStop(trip, nextClip, signal) {
  while (!signal.aborted) {
    const pcm = await nextClip(signal, false);
    if (!pcm) continue;
    const res = await fetch('/stop', {method:'POST', signal, body:pcm, headers:{
      'Content-Type':'application/octet-stream', 'X-Kirra-Session':token, 'X-Kirra-Trip':trip}});
    if (res.status === 429) continue;
    if (res.status === 409) return; // Trip finished during recognition.
    if (!res.ok) throw Error('Stop listener lost the simulator connection.');
    if ((await res.json()).matched) return;
    listen.textContent='Stop not recognized. Say “Mick, stop” again.';
  }
}

async function drive(pcm, signal, onAccepted) {
  const res = await fetch('/listen',{method:'POST',headers:{'Content-Type':'application/octet-stream',
    'X-Kirra-Session':token,'X-Kirra-Start':startKey},body:pcm,signal});
  if (!res.ok) throw Error(res.status===409?'Trip state changed. Reload to see the current position.':
    res.status===403?'Open the complete link printed by the simulator.':'Simulator unavailable. Try again.');
  const reader = res.body.getReader(), decoder = new TextDecoder();
  let buffer='', finished=false;
  for (;;) {
    const {value,done} = await reader.read();
    if(done) break;
    buffer+=decoder.decode(value,{stream:true});
    let cut;
    while((cut=buffer.indexOf('\n'))>=0) {
      const e=JSON.parse(buffer.slice(0,cut)); buffer=buffer.slice(cut+1);
      if(e.state==='recognizing') status.textContent='Recognizing speech…';
      if(e.state==='unmatched') {status.textContent='Wake word and command didn’t match. R2 stayed parked.'; finished=true;}
      if(e.state==='accepted') {
        if (!e.held) trail=[];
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
      if(e.state==='stopped') {
        startKey=e.key; finished=true;
        status.textContent='Stopped. Turn on the microphone to give a new command.';
      }
      if(e.state==='arrived') {startKey=e.key;status.textContent='Arrived and stopped '+Math.round(e.distance*100)+' cm from the '+destination+'.'; finished=true;}
      if(e.state==='failed') throw Error('Simulation stopped before arrival. Try again.');
    }
  }
  if(!finished) throw Error('Lost the simulator connection before the trip finished.');
}

listen.onclick=async()=>{
  if(active) {active.abort();return;}
  const control=new AbortController(); active=control;
  listen.textContent='Cancel'; status.textContent='Opening microphone…';
  try {
    await withMicrophone(control.signal, async nextClip => {
      const pcm=await nextClip(control.signal, true);
      control.signal.throwIfAborted();
      listen.disabled=true; listen.textContent='Listening for “Mick, stop”';
      status.textContent='Recognizing speech…';
      const stopListener = new AbortController();
      let listenerError, listening;
      try {
        await drive(pcm, control.signal, trip => {
          listening = listenForStop(trip, nextClip, stopListener.signal).catch(error => {
            if (!stopListener.signal.aborted) { listenerError=error; control.abort(error); }
          });
        });
      } finally {
        stopListener.abort();
        await listening;
        if (listenerError) throw listenerError;
      }
    });
  } catch(e) {
    status.textContent=control.signal.aborted && control.signal.reason !== e?'Canceled.':e.name==='NotAllowedError'?
      'Microphone permission was denied. Allow it in your browser and try again.':
      e.name==='NotFoundError'?'No microphone found. Connect one and try again.':e.message;
  } finally {active=null;listen.disabled=false;listen.textContent='Turn on microphone';}
};
async function loadParkedState() {
  listen.disabled=true;
  if (!token) { status.textContent='Open the complete link printed by the simulator.'; return; }
  try {
    const res=await fetch('/state',{headers:{'X-Kirra-Session':token}});
    if (!res.ok) throw Error();
    const state=await res.json();
    const {key,pose,held}=state;
    places=state.places; destination=state.destination;
    startKey=key; render(...pose,0,false);
    if (held) status.textContent='Stopped. Turn on the microphone to give a new command.';
    listen.disabled=false;
  } catch { status.textContent='Could not open the simulator. Use the full link and reload.'; }
}
loadParkedState();
window.addEventListener('pagehide',()=>active?.abort());
