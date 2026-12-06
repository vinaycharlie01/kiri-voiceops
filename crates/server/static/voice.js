// Kiri VoiceOps web dashboard: talk to Kiri from the browser.
// The microphone streams as 16 kHz PCM16 over a WebSocket to the agent;
// Kiri's audio comes back as PCM16 frames (4-byte sample rate, then
// samples) and plays in order; it stops at once when you talk over Kiri.
(() => {
  const mic = document.getElementById('mic');
  const status = document.getElementById('voice-status');
  const transcript = document.getElementById('transcript');
  const lvlYou = document.getElementById('lvl-you');
  const lvlKiri = document.getElementById('lvl-kiri');
  const approvals = document.getElementById('approvals');
  if (!mic) return;

  let ws = null, capture = null, stream = null, proc = null, player = null;
  let playAt = 0, playing = [];

  const say = (cls, text) => {
    const first = transcript.querySelector('p.note');
    if (first) first.remove();
    const div = document.createElement('div');
    div.className = 'msg ' + cls;
    div.textContent = text;
    transcript.appendChild(div);
    transcript.scrollTop = transcript.scrollHeight;
  };
  const level = (el, v) => {
    el.style.opacity = String(0.35 + Math.min(1, v * 6) * 0.65);
    el.style.height = (4 + Math.min(1, v * 6) * 26) + 'px';
  };

  function clearPlayback() {
    for (const s of playing) { try { s.stop(); } catch (_) {} }
    playing = [];
    playAt = 0;
    level(lvlKiri, 0);
  }

  function play(buf) {
    const view = new DataView(buf);
    const rate = view.getUint32(0, true);
    const pcm = new Int16Array(buf, 4);
    if (!player || pcm.length === 0) return;
    const audio = player.createBuffer(1, pcm.length, rate);
    const ch = audio.getChannelData(0);
    let sum = 0;
    for (let i = 0; i < pcm.length; i++) { ch[i] = pcm[i] / 32768; sum += ch[i] * ch[i]; }
    level(lvlKiri, Math.sqrt(sum / pcm.length));
    const src = player.createBufferSource();
    src.buffer = audio;
    src.connect(player.destination);
    const at = Math.max(playAt, player.currentTime + 0.05);
    src.start(at);
    playAt = at + audio.duration;
    playing.push(src);
    src.onended = () => { playing = playing.filter(s => s !== src); if (!playing.length) level(lvlKiri, 0); };
  }

  function stop(reason) {
    if (ws) { try { ws.close(); } catch (_) {} ws = null; }
    if (proc) { proc.disconnect(); proc = null; }
    if (stream) { stream.getTracks().forEach(t => t.stop()); stream = null; }
    if (capture) { capture.close(); capture = null; }
    clearPlayback();
    if (player) { player.close(); player = null; }
    mic.classList.remove('live');
    level(lvlYou, 0);
    status.textContent = reason || 'Tap to talk to Kiri';
  }

  async function start() {
    try {
      stream = await navigator.mediaDevices.getUserMedia({
        audio: { channelCount: 1, echoCancellation: true, noiseSuppression: true },
      });
    } catch (e) {
      status.textContent = 'Microphone not allowed: ' + e.message;
      return;
    }
    capture = new AudioContext();
    player = new AudioContext();
    const proto = location.protocol === 'https:' ? 'wss' : 'ws';
    ws = new WebSocket(proto + '://' + location.host + '/voice/ws');
    ws.binaryType = 'arraybuffer';
    status.textContent = 'Connecting…';
    mic.classList.add('live');

    ws.onmessage = (e) => {
      if (typeof e.data !== 'string') { play(e.data); return; }
      const m = JSON.parse(e.data);
      if (m.type === 'state') status.textContent = m.state;
      else if (m.type === 'clear') clearPlayback();
      else if (m.type === 'transcript') say(m.speaker, m.text);
      else if (m.type === 'end') setTimeout(() => stop('Kiri ended the conversation'), Math.max(0, (playAt - (player ? player.currentTime : 0)) * 1000) + 300);
      else if (m.type === 'closed') stop(m.error ? 'Ended: ' + m.error : 'Conversation ended');
    };
    ws.onclose = () => { if (ws) stop('Conversation ended'); };

    const source = capture.createMediaStreamSource(stream);
    proc = capture.createScriptProcessor(2048, 1, 1);
    proc.onaudioprocess = (ev) => {
      // Resample the microphone's rate to 16 kHz (linear interpolation).
      const f = ev.inputBuffer.getChannelData(0);
      const ratio = capture.sampleRate / 16000;
      const n = Math.floor(f.length / ratio);
      const pcm = new Int16Array(n);
      let sum = 0;
      for (let i = 0; i < n; i++) {
        const x = i * ratio, j = Math.floor(x), t = x - j;
        const v = j + 1 < f.length ? f[j] * (1 - t) + f[j + 1] * t : f[j];
        const s = Math.max(-1, Math.min(1, v));
        pcm[i] = s < 0 ? s * 32768 : s * 32767;
        sum += s * s;
      }
      level(lvlYou, Math.sqrt(sum / Math.max(1, n)));
      if (ws && ws.readyState === WebSocket.OPEN) ws.send(pcm.buffer);
    };
    source.connect(proc);
    proc.connect(capture.destination);
  }

  mic.addEventListener('click', () => (ws ? stop() : start()));

  // Pending approvals: refreshed in place (no page reload, so the call stays up).
  async function refreshApprovals() {
    try {
      const r = await fetch('/voice/approvals', { cache: 'no-store' });
      if (r.ok) approvals.innerHTML = await r.text();
    } catch (_) {}
  }
  approvals.addEventListener('click', async (e) => {
    const id = e.target.dataset.approve || e.target.dataset.deny;
    if (!id) return;
    const verb = e.target.dataset.approve ? 'approve' : 'deny';
    await fetch('/approvals/' + encodeURIComponent(id) + '/' + verb, { method: 'POST' });
    refreshApprovals();
  });
  setInterval(refreshApprovals, 2000);
})();
