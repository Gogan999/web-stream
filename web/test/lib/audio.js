// Plays a signal through the real audio path (crates/transport/examples/audio_path.rs) into a
// headless Chromium and returns the PCM the page decoded, with the receiver's statistics. Nothing
// is heard: the browser runs headless and muted.
//
//   cargo build -p ws-transport --example audio_path
import { spawn } from 'node:child_process';
import dgram from 'node:dgram';
import { createServer } from 'node:net';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const RATE = 48000;

// A port free for both the sender's signaling (TCP) and its media (UDP): Windows reserves ranges of
// one that are open to the other.
async function freePort() {
  for (;;) {
    const port = await new Promise((resolve, reject) => {
      const server = createServer().listen(0, '127.0.0.1', () => {
        const { port } = server.address();
        server.close(() => resolve(port));
      });
      server.on('error', reject);
    });
    const udp = dgram.createSocket('udp4');
    const free = await new Promise((resolve) => {
      udp.once('error', () => resolve(false));
      udp.bind(port, '127.0.0.1', () => resolve(true));
    });
    udp.close();
    if (free) return port;
  }
}

// Opus and RED, as the host offers them.
const AUDIO_PTS = [111, 63];

// Which packets are lost: each on its own, or with `burst` above 1 in runs of that mean length (a
// two-state Gilbert chain), at the same overall rate. Seeded, so two runs lose the same ones.
export function lossPattern(rate, burst = 1, seed = 1) {
  let s = seed;
  const random = () => {
    s = (s + 0x6d2b79f5) | 0;
    let t = Math.imul(s ^ (s >>> 15), 1 | s);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
  let lost = false;
  return () => {
    if (burst <= 1) lost = random() < rate;
    else if (lost) lost = random() >= 1 / burst;
    else lost = random() < rate / (burst * (1 - rate));
    return lost;
  };
}

// Whether an RTP packet is audio after the lead, told by its RTP timestamp. Counting packets
// (a packet every 10 ms) would not do: under DTX the silent lead sends a few packets a second,
// so a count ends seconds into what follows it. The timestamps keep following the sample count
// through a DTX gap (crates/audio/src/encode.rs), and nothing is sent before the lead's first
// frame, which DTX always sends (it codes the first 200 ms of silence normally): so the lead ends
// `leadMs` of 48 kHz ticks after the first audio packet's timestamp. Half a 10 ms frame short of
// that, so rounding in the sender's clock cannot move the last lead frame across it.
function afterLead(leadMs) {
  let first = null;
  return (m) => {
    if (!(m.length > 12 && (m[0] & 0xc0) === 0x80 && AUDIO_PTS.includes(m[1] & 0x7f))) return false;
    const ts = m.readUInt32BE(4);
    first ??= ts;
    return ((ts - first) >>> 0) >= leadMs * 48 - 240;
  };
}

// Relays UDP between the browser and the host, dropping audio on its way to the browser once
// `afterLead` says the lead is over. Everything else passes, so feedback reaches the host.
async function lossyRelay(hostPort, afterLead, lose) {
  const stats = { packets: 0, bytes: 0, dropped: 0 };
  const front = dgram.createSocket('udp4');
  await new Promise((r) => front.bind(0, '127.0.0.1', r));
  const back = new Map();
  front.on('message', (msg, from) => {
    const key = `${from.address}:${from.port}`;
    let socket = back.get(key);
    if (!socket) {
      socket = dgram.createSocket('udp4');
      back.set(key, socket);
      socket.on('message', (m) => {
        if (afterLead(m)) {
          stats.packets++;
          stats.bytes += m.length;
          if (lose()) {
            stats.dropped++;
            return;
          }
        }
        front.send(m, from.port, from.address);
      });
      socket.on('error', () => {});
    }
    socket.send(msg, hostPort, '127.0.0.1');
  });
  front.on('error', () => {});
  return {
    port: front.address().port,
    stats,
    close() {
      for (const socket of back.values()) socket.close();
      front.close();
    },
  };
}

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

  window.connect = (relayPort) => {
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
          if (bufferMs != null) ev.receiver.jitterBufferTarget = bufferMs;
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
        const offer = relayPort ? msg.sdp.replace(/^(a=candidate:(?:\S+ ){5})\d+/gm, `$1${relayPort}`) : msg.sdp;
        await window.pc.setRemoteDescription({ type: 'offer', sdp: offer });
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
// (`atLead`) and at the end (`stats`), and what the sender says it sent. A null `bufferMs` leaves
// the jitter buffer as the client does.
//
// `mode` is how the sender treats redundancy (audio_path.rs). With `loss` ({ rate, burst, seed })
// the media goes through a relay that drops audio packets after the lead; `relayed` counts them.
// `relay` puts another relay there instead, made as `lossyRelay` is from the sender's port and a
// function telling which packets are audio after the lead (`afterLead`). `videoKbps` adds the
// sender's synthetic video, and `onSample` is given the inbound audio statistics every second.
export async function playThroughBrowser(bin, signal, { kbps, frameMs, leadMs, bufferMs = 500, mode = 'plain', loss = null, relay: makeRelay = null, videoKbps = 0, onSample = null }) {
  const dir = await mkdtemp(join(tmpdir(), 'ws-audio-'));
  const file = join(dir, 'signal.f32');
  await writeFile(file, Buffer.from(signal.buffer, signal.byteOffset, signal.byteLength));
  const port = await freePort();
  const root = fileURLToPath(new URL('./audio-page', import.meta.url));
  const proc = spawn(bin, [String(port), root, file, String(kbps), String(frameMs), String(leadMs), mode, String(videoKbps)], { stdio: ['pipe', 'pipe', 'pipe'] });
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
  let relay;
  let sampler;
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
    if (makeRelay) relay = await makeRelay(port, afterLead(leadMs));
    else if (loss) relay = await lossyRelay(port, afterLead(leadMs), lossPattern(loss.rate, loss.burst, loss.seed));
    await page.evaluate((relayPort) => window.connect(relayPort), relay?.port ?? null);
    await says(/CONNECTED/);
    await sleep(500);
    proc.stdin.write('play\n');
    if (onSample) sampler = setInterval(() => page.evaluate(() => window.stats()).then(onSample, () => {}), 1000);
    const seconds = signal.length / 2 / RATE;
    await sleep(leadMs + (bufferMs ?? 100));
    const atLead = await page.evaluate(() => window.stats());
    const [, packets, largest] = await says(/SENT packets=(\d+) largest=(\d+)/, seconds * 1000 + 20000);
    // Read at once: after the last packet the browser counts its wait for more as concealment.
    const stats = await page.evaluate(() => window.stats());
    await sleep(500);
    const bytes = Buffer.from(await page.evaluate(() => window.recording()), 'base64');
    const recording = new Float32Array(bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.length));
    return { recording, atLead, stats, sent: { packets: Number(packets), largest: Number(largest) }, relayed: relay?.stats, log: out, chrome: browser.version() };
  } finally {
    clearInterval(sampler);
    relay?.close();
    await browser?.close();
    // Closing its input lets the sender clean up after itself.
    if (proc.exitCode == null) {
      proc.stdin.end();
      const exited = await Promise.race([new Promise((r) => proc.once('exit', () => r(true))), sleep(3000)]);
      if (!exited) proc.kill();
    }
    await rm(dir, { recursive: true, force: true });
  }
}
