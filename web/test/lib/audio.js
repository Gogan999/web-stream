// Plays a signal through the real audio path (crates/transport/examples/audio_path.rs) into a
// headless Chromium and returns the PCM the page decoded, with the receiver's statistics. Nothing
// is heard: the browser runs headless and muted.
//
//   cargo build -p ws-transport --example audio_path
import { spawn } from 'node:child_process';
import { createServer } from 'node:net';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const RATE = 48000;

const freePort = () => new Promise((resolve, reject) => {
  const server = createServer().listen(0, '127.0.0.1', () => {
    const { port } = server.address();
    server.close(() => resolve(port));
  });
  server.on('error', reject);
});

// Pairs, connects and records the received audio track from then on.
async function receive(bufferMs) {
  const json = { 'Content-Type': 'application/json' };
  const { pairing_id } = await (await fetch('/api/pair/start', { method: 'POST', headers: json, body: JSON.stringify({ device_name: 'audio' }) })).json();
  window.confirmPair = async (code) => (await fetch('/api/pair/confirm', { method: 'POST', headers: json, body: JSON.stringify({ pairing_id, code }) })).status;

  const audio = new AudioContext({ sampleRate: 48000 });
  await audio.audioWorklet.addModule('/tap.js');
  const tap = new AudioWorkletNode(audio, 'tap', { channelCount: 2, channelCountMode: 'explicit' });
  const silent = new GainNode(audio, { gain: 0 });
  tap.connect(silent).connect(audio.destination);
  window.chunks = [];
  tap.port.onmessage = (e) => window.chunks.push(e.data);
  await audio.resume();

  window.connect = () => {
    const ws = new WebSocket(`wss://${location.host}/ws`);
    ws.onmessage = async (e) => {
      const msg = JSON.parse(e.data);
      if (msg.type === 'welcome') {
        const pc = new RTCPeerConnection({ iceServers: msg.ice_servers });
        window.pc = pc;
        pc.ontrack = (ev) => {
          if (ev.track.kind !== 'audio') return;
          // A deep jitter buffer rides out a sender running late on a busy machine; a shallow one
          // answers by stretching time, which would be measured instead of the audio path.
          ev.receiver.jitterBufferTarget = bufferMs;
          const stream = new MediaStream([ev.track]);
          // Chrome decodes a remote track only while a media element plays it.
          const el = new Audio();
          el.muted = true;
          el.srcObject = stream;
          el.play();
          window.element = el;
          audio.createMediaStreamSource(stream).connect(tap);
        };
        pc.onicecandidate = (ev) => {
          if (ev.candidate) ws.send(JSON.stringify({ type: 'candidate', candidate: ev.candidate.candidate, sdpMid: ev.candidate.sdpMid, sdpMLineIndex: ev.candidate.sdpMLineIndex }));
        };
      } else if (msg.type === 'offer') {
        await window.pc.setRemoteDescription({ type: 'offer', sdp: msg.sdp });
        const answer = await window.pc.createAnswer();
        // As the client does (withStereoOpus in js/session.js).
        const sdp = answer.sdp.replace(/^(a=fmtp:\d+ .*useinbandfec=1.*?)(\r?)$/m, '$1;stereo=1;sprop-stereo=1$2');
        await window.pc.setLocalDescription({ type: 'answer', sdp });
        ws.send(JSON.stringify({ type: 'answer', sdp }));
      }
    };
  };

  window.stats = async () => {
    const all = [...(await window.pc.getStats()).values()];
    const inbound = all.find((s) => s.type === 'inbound-rtp' && s.kind === 'audio');
    return { ...inbound, srtpCipher: all.find((s) => s.type === 'transport')?.srtpCipher };
  };

  // Interleaved f32le, base64.
  window.recording = () => {
    const frames = window.chunks.reduce((n, c) => n + c[0].length, 0);
    const all = new Float32Array(frames * 2);
    let at = 0;
    for (const [l, r] of window.chunks) {
      for (let i = 0; i < l.length; i++) { all[at++] = l[i]; all[at++] = r[i]; }
    }
    const bytes = new Uint8Array(all.buffer);
    let binary = '';
    for (let i = 0; i < bytes.length; i += 0x8000) binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
    return btoa(binary);
  };
}

// `signal` is a Float32Array of interleaved stereo at 48 kHz whose first `leadMs` are sent at
// 128 kb/s in 10 ms frames; the rest at `kbps` and `frameMs`. Resolves to the recording (same
// layout, starting when the page connected), the inbound-rtp statistics when the lead ended
// (`atLead`) and at the end (`stats`), and what the sender says it sent.
export async function playThroughBrowser(bin, signal, { kbps, frameMs, leadMs, bufferMs = 500 }) {
  const dir = await mkdtemp(join(tmpdir(), 'ws-audio-'));
  const file = join(dir, 'signal.f32');
  await writeFile(file, Buffer.from(signal.buffer, signal.byteOffset, signal.byteLength));
  const port = await freePort();
  const root = fileURLToPath(new URL('./audio-page', import.meta.url));
  const proc = spawn(bin, [String(port), root, file, String(kbps), String(frameMs), String(leadMs)], { stdio: ['pipe', 'pipe', 'pipe'] });
  let out = '';
  proc.stdout.on('data', (d) => { out += d; });
  proc.stderr.on('data', (d) => { out += d; });
  const says = async (re, timeoutMs = 20000) => {
    for (const end = Date.now() + timeoutMs; Date.now() < end;) {
      const m = out.match(re);
      if (m) return m;
      if (proc.exitCode != null || /FAILED/.test(out)) break;
      await sleep(50);
    }
    throw new Error(`the sender never said ${re}:\n${out.slice(-3000)}`);
  };
  let browser;
  try {
    await says(/LISTENING/);
    browser = await chromium.launch({
      ...(process.env.CHROME_PATH ? { executablePath: process.env.CHROME_PATH } : {}),
      args: ['--mute-audio', '--no-proxy-server', '--autoplay-policy=no-user-gesture-required',
        '--disable-background-timer-throttling', '--disable-renderer-backgrounding'],
    });
    const page = await (await browser.newContext({ ignoreHTTPSErrors: true })).newPage();
    await page.goto(`https://127.0.0.1:${port}/`);
    await page.evaluate(receive, bufferMs);
    const [, code] = await says(/PAIRING_CODE (\d+)/);
    const status = await page.evaluate((code) => window.confirmPair(code), code);
    if (status !== 200) throw new Error(`pairing: ${status}`);
    await page.evaluate(() => window.connect());
    await says(/CONNECTED/);
    await sleep(500);
    proc.stdin.write('play\n');
    const seconds = signal.length / 2 / RATE;
    await sleep(leadMs + bufferMs);
    const atLead = await page.evaluate(() => window.stats());
    const [, packets, largest] = await says(/SENT packets=(\d+) largest=(\d+)/, seconds * 1000 + 20000);
    await sleep(500);
    const stats = await page.evaluate(() => window.stats());
    const bytes = Buffer.from(await page.evaluate(() => window.recording()), 'base64');
    const recording = new Float32Array(bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.length));
    return { recording, atLead, stats, sent: { packets: Number(packets), largest: Number(largest) }, chrome: browser.version() };
  } finally {
    await browser?.close();
    proc.kill();
    await rm(dir, { recursive: true, force: true });
  }
}
