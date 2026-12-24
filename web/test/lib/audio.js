// Plays a signal through the real audio path (crates/transport/examples/audio_path.rs, or as the
// Windows service has it in two processes, crates/host/examples/split-audio.rs) into a headless
// Chromium and returns the PCM the page decoded, with the receiver's statistics. Nothing is heard:
// the browser runs headless and muted.
//
//   cargo build -p ws-transport --example audio_path
//   cargo build -p ws-host --example split-audio
import { spawn } from 'node:child_process';
import dgram from 'node:dgram';
import { createServer } from 'node:net';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';
import { RED_PT } from './crackle.js';
import { createShaper, rateAt } from './impair.js';

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const RATE = 48000;
// Chunks of the recording read out of the page at once.
const PIECE = 2000;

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
const AUDIO_PTS = [111, RED_PT];
// Resends of AV1, which the sender's video is. The transport's bandwidth probes go out as these too.
const RESEND_PT = 46;

// Which packets are lost: each on its own, or with `burst` above 1 in runs of that mean length (a
// two-state Gilbert chain), at the same overall rate. Seeded, so two runs lose the same ones. `rate`
// may be a function of the second, which the pattern is then asked with.
export function lossPattern(rate, burst = 1, seed = 1) {
  let s = seed;
  const random = () => {
    s = (s + 0x6d2b79f5) | 0;
    let t = Math.imul(s ^ (s >>> 15), 1 | s);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
  let lost = false;
  return (second) => {
    const now = typeof rate === 'function' ? rate(second) : rate;
    if (burst <= 1) lost = random() < now;
    else if (lost) lost = random() >= 1 / burst;
    else lost = random() < now / (burst * (1 - now));
    return lost;
  };
}

// Whether an audio packet is from after the lead, told by its RTP timestamp. Counting packets
// (a packet every 10 ms) would not do: under DTX the silent lead sends a few packets a second,
// so a count ends seconds into what follows it. The timestamps keep following the sample count
// through a DTX gap (crates/audio/src/encode.rs), and nothing is sent before the lead's first
// frame, which DTX always sends (it codes the first 200 ms of silence normally): so the lead ends
// `leadMs` of 48 kHz ticks after the first audio packet's timestamp. Half a 10 ms frame short of
// that, so rounding in the sender's clock cannot move the last lead frame across it. With a host that
// starts with 10 ms of silence that is one packet early.
function afterLead(leadMs) {
  let first = null;
  return (ts) => {
    first ??= ts;
    return ((ts - first) >>> 0) >= leadMs * 48 - 240;
  };
}

// Sends each packet when it is due, in order. A timer is up to 16 ms late on Windows, as much as the
// jitter it is to make, so while anything waits this spins between the relay's other events, and keeps
// a core busy with it.
function sendWhenDue() {
  const waiting = [];
  let closed = false;
  const pump = () => {
    if (closed) return;
    while (waiting.length && waiting[0].at <= performance.now()) waiting.shift().send();
    if (waiting.length) setImmediate(pump);
  };
  return {
    push(at, send) {
      waiting.push({ at, send });
      if (waiting.length === 1) pump();
    },
    close() { closed = true; },
  };
}

// Relays UDP between the browser and the host, dropping audio on its way to the browser once
// `afterLead` says the lead is over. Everything else passes, so feedback reaches the host. `wire`
// logs every audio packet as the host sent it, dropped or not: its RTP header is not encrypted.
// `resends` logs the video resends and padding, bandwidth probes among them.
//
// With `link` ({ jitterMs, rate, seed }) everything is held up at random for 0 to `jitterMs`, both
// ways and in order, and on its way to the browser goes through a link of `rate` (`parseRate` in
// impair.js, its seconds counted from `start`) that drops what would wait over 200 ms. `at` is when a
// packet came, `out` when it went on, and `stats.overdueMs` the most this was behind its time.
async function lossyRelay(hostPort, afterLead, lose, link = null) {
  const stats = { packets: 0, bytes: 0, dropped: 0, queueDrops: 0, audioQueueDrops: 0, overdueMs: 0 };
  const wire = [];
  const resends = [];
  const front = dgram.createSocket('udp4');
  await new Promise((r) => front.bind(0, '127.0.0.1', r));
  const back = new Map();
  let startedAt = Infinity;
  const shaper = link && createShaper(link.seed);
  const lanes = { up: sendWhenDue(), down: sendWhenDue() };
  // Sends it on, now or later; false if the link has no room for it. Without a link nothing waits.
  const forward = (dir, size, now, send) => {
    if (!shaper) {
      send();
      return true;
    }
    const half = (link.jitterMs ?? 0) / 2;
    const rateKbps = link.rate ? rateAt(link.rate, Math.max(0, (now - startedAt) / 1000)) : 0;
    shaper.set({ delayMs: half, jitterMs: half, rateKbps });
    const { at, drop } = shaper.decide(dir, size, now);
    if (drop) return false;
    lanes[dir].push(at, () => {
      stats.overdueMs = Math.max(stats.overdueMs, performance.now() - at);
      send();
    });
    return true;
  };
  front.on('message', (msg, from) => {
    const key = `${from.address}:${from.port}`;
    let socket = back.get(key);
    if (!socket) {
      socket = dgram.createSocket('udp4');
      back.set(key, socket);
      socket.on('message', (m) => {
        const now = performance.now();
        const pt = m.length > 12 && (m[0] & 0xc0) === 0x80 ? m[1] & 0x7f : null;
        const isAudio = AUDIO_PTS.includes(pt);
        const packet = { at: now, out: now, dropped: false, bytes: m.length };
        if (pt === RESEND_PT) resends.push(packet);
        if (isAudio) {
          Object.assign(packet, { seq: m.readUInt16BE(2), ts: m.readUInt32BE(4), pt });
          wire.push(packet);
          if (afterLead(packet.ts)) {
            stats.packets++;
            stats.bytes += m.length;
            if (lose((now - startedAt) / 1000)) {
              stats.dropped++;
              packet.dropped = true;
              return;
            }
          }
        }
        const sent = forward('down', m.length, now, () => {
          packet.out = performance.now();
          front.send(m, from.port, from.address);
        });
        if (!sent) {
          stats.queueDrops++;
          if (isAudio) stats.audioQueueDrops++;
          packet.dropped = true;
        }
      });
      socket.on('error', () => {});
    }
    forward('up', msg.length, performance.now(), () => socket.send(msg, hostPort, '127.0.0.1'));
  });
  front.on('error', () => {});
  return {
    port: front.address().port,
    stats,
    wire,
    resends,
    start(at) { startedAt = at; },
    close() {
      lanes.up.close();
      lanes.down.close();
      for (const socket of back.values()) socket.close();
      front.close();
    },
  };
}

// Pairs, connects and records the received audio track from then on: through an AudioContext (`tap`),
// or as the receiver hands it over (`track`). An AudioContext runs on a clock of its own and now and
// then makes up the difference with a block of silence that no listener's receiver put there.
async function receive({ bufferMs, recorder }) {
  const json = { 'Content-Type': 'application/json' };
  const { pairing_id } = await (await fetch('/api/pair/start', { method: 'POST', headers: json, body: JSON.stringify({ device_name: 'audio' }) })).json();
  window.confirmPair = async (code) => (await fetch('/api/pair/confirm', { method: 'POST', headers: json, body: JSON.stringify({ pairing_id, code }) })).status;

  window.chunks = [];
  // One [timestamp in us, frames, sample rate] for each chunk of the `track` recorder.
  window.blocks = [];
  let record;
  if (recorder === 'track') {
    record = async (track) => {
      // Room for a page that is held up: the default drops what is not read at once.
      const reader = new MediaStreamTrackProcessor({ track, maxBufferSize: 1000 }).readable.getReader();
      for (;;) {
        const { done, value } = await reader.read();
        if (done) return;
        const plane = (planeIndex) => {
          const samples = new Float32Array(value.numberOfFrames);
          value.copyTo(samples, { planeIndex, format: 'f32-planar' });
          return samples;
        };
        const left = plane(0);
        window.chunks.push([left, value.numberOfChannels > 1 ? plane(1) : left]);
        window.blocks.push([value.timestamp, value.numberOfFrames, value.sampleRate]);
        value.close();
      }
    };
  } else {
    const audio = new AudioContext({ sampleRate: 48000 });
    await audio.audioWorklet.addModule('/tap.js');
    const tap = new AudioWorkletNode(audio, 'tap', { channelCount: 2, channelCountMode: 'explicit' });
    const silent = new GainNode(audio, { gain: 0 });
    tap.connect(silent).connect(audio.destination);
    tap.port.onmessage = (e) => window.chunks.push(e.data);
    await audio.resume();
    record = (_, stream) => audio.createMediaStreamSource(stream).connect(tap);
  }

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
          record(ev.track, stream);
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

  // The chunks from `from` on, interleaved f32le in base64: a piece at a time, as a long recording is
  // too much for one string.
  window.recording = (from, count) => {
    const chunks = window.chunks.slice(from, from + count);
    const frames = chunks.reduce((n, c) => n + c[0].length, 0);
    const all = new Float32Array(frames * 2);
    let at = 0;
    for (const [l, r] of chunks) {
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
// the jitter buffer to the browser.
//
// `mode` is how the sender treats redundancy (audio_path.rs). With `loss` ({ rate, burst, seed })
// the media goes through a relay that drops audio packets after the lead (`lossPattern`, its seconds
// counted from `startedAt`); `relayed` counts them.
// `relay` puts another relay there instead, made as `lossyRelay` is from the sender's port and a
// function telling from its RTP timestamp whether an audio packet is after the lead (`afterLead`), and
// `cleanRelay` puts one there that loses nothing. Either way `wire` is every audio packet the host
// sent, in order of arrival at the relay (ms): { seq, ts, pt, at, out, dropped, bytes }, and `resends` the video resends and probes. `link` makes that relay's link a bad one (see
// `lossyRelay`), its seconds counted from `startedAt`. `packetsFile` is where the sender writes its
// packets as encoded. `videoKbps` adds the sender's synthetic video, a still picture for the first
// `stillMs`; `ceilingBps` is what it probes the bandwidth up to, 0 for its own choice. `source` is
// where the sender has the sound from, if not from the signal as it is: `ppm:<n>`, or
// `capture:<device>`, where `leadMs` starts with the player and is in frames of `frameMs`. A sender
// from before any of these is refused when it is asked for one.
// `onSample` is given the inbound audio statistics every second.
// With `tailMs` the end's statistics are read that long before the signal ends, so that they leave
// out the browser running dry after the last packet; audio still in its buffer then is not in them
// either. `startedAt` is when sending began, on the clock
// of `wire`. `recorder: 'track'` records what the receiver decoded with nothing in between, and returns
// each block's [timestamp in us, frames, sample rate] as `blocks` (see `receive`).
export async function playThroughBrowser(bin, signal, { kbps, frameMs, leadMs, bufferMs = 500, mode = 'plain', loss = null, link = null, relay: makeRelay = null, cleanRelay = false, packetsFile = null, videoKbps = 0, ceilingBps = 0, stillMs = 0, source = null, tailMs = 0, recorder = 'tap', onSample = null }) {
  const dir = await mkdtemp(join(tmpdir(), 'ws-audio-'));
  const file = join(dir, 'signal.f32');
  await writeFile(file, Buffer.from(signal.buffer, signal.byteOffset, signal.byteLength));
  const port = await freePort();
  const root = fileURLToPath(new URL('./audio-page', import.meta.url));
  const proc = spawn(bin, [String(port), root, file, String(kbps), String(frameMs), String(leadMs), mode, String(videoKbps), String(ceilingBps), String(stillMs), ...(source ? [source] : [])], {
    stdio: ['pipe', 'pipe', 'pipe'],
    env: packetsFile ? { ...process.env, WS_AUDIO_PACKETS: packetsFile } : process.env,
  });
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
  // Not for the whole of it if the sender has given up.
  const playing = async (ms) => {
    for (const end = performance.now() + ms; performance.now() < end;) {
      if (proc.exitCode != null || /FAILED/.test(out)) throw new Error(`the sender stopped:\n${out.slice(-3000)}`);
      await sleep(Math.min(1000, end - performance.now()));
    }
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
    await page.evaluate(receive, { bufferMs, recorder });
    const [, code] = await says(/PAIRING_CODE (\d+)/);
    const status = await page.evaluate((code) => window.confirmPair(code), code);
    if (status !== 200) throw new Error(`pairing: ${status}`);
    if (makeRelay) relay = await makeRelay(port, afterLead(leadMs));
    else if (loss) relay = await lossyRelay(port, afterLead(leadMs), lossPattern(loss.rate, loss.burst, loss.seed), link);
    else if (cleanRelay || link) relay = await lossyRelay(port, afterLead(leadMs), () => false, link);
    await page.evaluate((relayPort) => window.connect(relayPort), relay?.port ?? null);
    await says(/CONNECTED/);
    // It ignores arguments it does not know, and the run would pass for one with them.
    const ceiling = out.match(/CEILING (\w+)/)?.[1];
    if (ceilingBps ? ceiling !== String(ceilingBps) : stillMs && !ceiling) {
      throw new Error(`${bin} is too old: it does not take a bandwidth ceiling or a still picture`);
    }
    if (source && !out.split(/\r?\n/).includes(`SOURCE ${source}`)) {
      throw new Error(`${bin} is too old: it does not take a source of the sound`);
    }
    await sleep(500);
    proc.stdin.write('play\n');
    let started = performance.now();
    // Opening the capture and the player takes a moment.
    if (source?.startsWith('capture:')) started += Number((await says(/SOUND after_ms=(\d+)/))[1]);
    relay?.start?.(started);
    if (onSample) sampler = setInterval(() => page.evaluate(() => window.stats()).then(onSample, () => {}), 1000);
    const seconds = signal.length / 2 / RATE;
    await playing(leadMs + (bufferMs ?? 100));
    const atLead = await page.evaluate(() => window.stats());
    let beforeEnd = null;
    if (tailMs) {
      await playing(seconds * 1000 - tailMs - (performance.now() - started));
      beforeEnd = await page.evaluate(() => window.stats());
    }
    const [, packets, largest] = await says(/SENT packets=(\d+) largest=(\d+)/, seconds * 1000 + 20000);
    // Read at once: after the last packet the browser counts its wait for more as concealment.
    const stats = beforeEnd ?? await page.evaluate(() => window.stats());
    await sleep(500);
    const [chunks, blocks] = await page.evaluate(() => [window.chunks.length, window.blocks]);
    const pieces = [];
    for (let from = 0; from < chunks; from += PIECE) {
      pieces.push(Buffer.from(await page.evaluate(([from, count]) => window.recording(from, count), [from, Math.min(PIECE, chunks - from)]), 'base64'));
    }
    const bytes = Buffer.concat(pieces);
    const recording = new Float32Array(bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.length));
    return { recording, blocks, startedAt: started, atLead, stats, sent: { packets: Number(packets), largest: Number(largest) }, relayed: relay?.stats, wire: relay?.wire, resends: relay?.resends, log: out, chrome: browser.version() };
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
