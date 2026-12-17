const listen = document.querySelector('#listen');
const status = document.querySelector('#status');
const canvas = document.querySelector('canvas');
const ctx = canvas.getContext('2d');
const token = location.hash.slice(1);
let active;
let trail = [];

function render(x, y, yaw, speed, blocked) {
  const px = 145 + x * 185, py = 190 - (y - 4) * 185;
  ctx.clearRect(0, 0, canvas.width, canvas.height);
  ctx.strokeStyle = '#2b4540'; ctx.lineWidth = 1;
  for (let i = 0; i < 900; i += 46) { ctx.beginPath(); ctx.moveTo(i, 0); ctx.lineTo(i, 360); ctx.stroke(); }
  for (let i = 0; i < 360; i += 46) { ctx.beginPath(); ctx.moveTo(0, i); ctx.lineTo(900, i); ctx.stroke(); }
  ctx.fillStyle = '#325948'; ctx.beginPath(); ctx.arc(700, 190, .25*185, 0, Math.PI*2); ctx.fill();
  ctx.fillStyle = '#a98156'; ctx.fillRect(675, 88, 130, 38);
  ctx.font = '24px system-ui'; ctx.fillStyle = '#dce9e1'; ctx.fillText('Workbench', 652, 73);
  ctx.fillStyle = '#b7e2c6'; ctx.beginPath(); ctx.arc(700, 190, 5, 0, Math.PI*2); ctx.fill();
  if (blocked) { ctx.fillStyle = '#e6aa63'; ctx.fillRect(193, 163, 8, 54); }
  ctx.strokeStyle = '#6bbb98'; ctx.lineWidth = 3; ctx.beginPath();
  trail.forEach(([tx, ty], i) => i ? ctx.lineTo(tx, ty) : ctx.moveTo(tx, ty)); ctx.stroke();
  ctx.save(); ctx.translate(px, py); ctx.rotate(-yaw);
  ctx.fillStyle = '#78eab0'; ctx.fillRect(-24, -16, 48, 32);
  ctx.fillStyle = '#113428'; ctx.fillRect(10, -10, 7, 20);
  ctx.strokeStyle = '#a8cbb9'; ctx.lineWidth = 5;
  for (const wheel of [-19, 19]) { ctx.beginPath(); ctx.moveTo(-18,wheel); ctx.lineTo(16,wheel); ctx.stroke(); }
  ctx.restore(); ctx.fillStyle = '#dbede2'; ctx.fillText('R2', px-16, py+54);
  document.querySelector('#distance').textContent = Math.hypot(3-x, 4-y).toFixed(2)+' m to workbench';
  document.querySelector('#speed').textContent = speed.toFixed(2)+' m/s';
}
render(0,4,.1,0,false);

async function record(signal) {
  if (!navigator.mediaDevices?.getUserMedia || !window.AudioContext)
    throw Error('Open the printed localhost or HTTPS link in a browser with microphone access.');
  const audio = new AudioContext({sampleRate:16000});
  let stream, node, timer;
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
    return await new Promise((resolve,reject) => {
      const pre = [], chunks = [];
      let started=false, quiet=0, frames=0;
      signal.addEventListener('abort', () => reject(Error('Canceled.')), {once:true});
      stream.getAudioTracks()[0].onended = () => reject(Error('Microphone disconnected.'));
      timer = setTimeout(() => reject(Error('No complete phrase heard. Try again.')), 14000);
      node.port.onmessage = ({data}) => {
        let energy=0;
        for (const s of data) energy += s*s;
        const voiced = Math.sqrt(energy/data.length) >= .009;
        if (!started && !voiced) { pre.push(data); if(pre.length>4)pre.shift(); return; }
        if (!started) { started=true; chunks.push(...pre); frames=pre.length*1024; }
        chunks.push(data); frames+=data.length;
        quiet = voiced ? 0 : quiet+data.length;
        if (frames > 8*16000) { reject(Error('Phrase was too long. Try one short command.')); return; }
        if (quiet >= .9*16000) {
          const pcm = new DataView(new ArrayBuffer(frames*2));
          let i=0;
          for(const chunk of chunks) for(const s of chunk) pcm.setInt16(2*i++,Math.round(Math.max(-1,Math.min(1,s))*32767),true);
          resolve(pcm.buffer);
        }
      };
    });
  } finally {
    clearTimeout(timer);
    if (node) { node.port.onmessage=null; node.disconnect(); }
    stream?.getTracks().forEach(t=>t.stop());
    await audio.close();
  }
}

async function drive(pcm, signal) {
  const res = await fetch('/listen',{method:'POST',headers:{'Content-Type':'application/octet-stream',
    'X-Kirra-Session':token},body:pcm,signal});
  if (!res.ok) throw Error(res.status===409?'A trip is already running.':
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
      if(e.state==='accepted') {trail=[];render(0,4,.1,0,false);status.textContent='Heard Mick. Starting the simulator…';}
      if(e.state==='pose') {
        trail.push([145+e.x*185,190-(e.y-4)*185]);
        render(e.x,e.y,e.yaw,e.speed,e.blocked);
        status.textContent=e.blocked?'Waiting for the barrier to clear…':'Approaching the workbench…';
      }
      if(e.state==='arrived') {status.textContent='Arrived and stopped '+Math.round(e.distance*100)+' cm from the target.'; finished=true;}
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
    const pcm=await record(control.signal);
    control.signal.throwIfAborted(); listen.disabled=true; listen.textContent='Trip in progress';
    status.textContent='Recognizing speech…';
    await drive(pcm,control.signal);
  } catch(e) {
    status.textContent=control.signal.aborted?'Canceled.':e.name==='NotAllowedError'?
      'Microphone permission was denied. Allow it in your browser and try again.':
      e.name==='NotFoundError'?'No microphone found. Connect one and try again.':e.message;
  } finally {active=null;listen.disabled=false;listen.textContent='Turn on microphone';}
};
if(!token) {listen.disabled=true; status.textContent='Open the complete link printed by the simulator.';}
window.addEventListener('pagehide',()=>active?.abort());
