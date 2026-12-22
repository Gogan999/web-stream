// Game audio through the real encoder, transport and a real browser at the highest bitrate, where a
// frame once outgrew one RTP packet: str0m split it and Chrome played noise.
//
//   cargo build -p ws-transport --example audio_path
//   WS_AUDIO_PATH_BIN=../target/debug/examples/audio_path npm run test:media
import test from 'node:test';
import assert from 'node:assert/strict';
import { playThroughBrowser } from '../lib/audio.js';

const bin = process.env.WS_AUDIO_PATH_BIN;
const RATE = 48000;
const LEAD_S = 3;
const SECONDS = 9;
// A noise burst in the lead, to line the recording up by.
const MARKER = [2 * RATE, 2 * RATE + 9600];
const WINDOW = RATE / 2;
const PROBE = 4800;
// Deep enough for a busy machine, shallow enough to have filled before the audio that is scored.
const BUFFER_MS = 100;

function signal(seconds = SECONDS) {
  let seed = 1;
  const noise = () => ((seed = (seed * 48271) % 2147483647) / 2147483647) * 2 - 1;
  const out = new Float32Array(seconds * RATE * 2);
  for (let i = 0; i < seconds * RATE; i++) {
    let l = 0;
    let r = 0;
    if (i >= MARKER[0] && i < MARKER[1]) {
      l = r = 0.4 * noise();
    } else if (i >= LEAD_S * RATE) {
      const tone = (hz) => Math.sin((2 * Math.PI * hz * i) / RATE);
      l = 0.2 * tone(220) + 0.1 * tone(1307) + 0.002 * noise();
      r = 0.2 * tone(331) + 0.1 * tone(2011) + 0.002 * noise();
    }
    out[2 * i] = l;
    out[2 * i + 1] = r;
  }
  return out;
}

// Frames either side of the last offset searched for the next one.
const SEARCH = 4000;

// How far into `got` (compared with `sent`) the excerpt of `sent` at `at` is found, and the SNR of
// what is there.
function find(sent, got, at, length, from, to) {
  let best = { offset: from, match: 0 };
  for (let offset = from; offset <= to; offset++) {
    let dot = 0;
    let power = 0;
    // Both channels: their tones differ, so an offset that repeats one does not repeat the other.
    for (let i = 2 * at; i < 2 * (at + length); i++) {
      const g = got[i + 2 * offset] ?? 0;
      dot += sent[i] * g;
      power += g * g;
    }
    const match = dot / Math.sqrt(power || 1);
    if (match > best.match) best = { offset, match };
  }
  return best.offset;
}

function snr(sent, got, at, length, offset) {
  let wanted = 0;
  let error = 0;
  for (let i = 2 * at; i < 2 * (at + length); i++) {
    wanted += sent[i] ** 2;
    error += (sent[i] - (got[i + 2 * offset] ?? 0)) ** 2;
  }
  return 10 * Math.log10(wanted / (error || 1e-20));
}

test('game audio at the highest bitrate plays as sent', { skip: !bin && 'WS_AUDIO_PATH_BIN not set', timeout: 90000 }, async (t) => {
  const sent = signal();
  const { recording, stats, sent: packets } = await playThroughBrowser(bin, sent, { kbps: 510, frameMs: 20, leadMs: LEAD_S * 1000, bufferMs: BUFFER_MS });

  // Still the case worth testing: frames this large are only held to one packet by the cap.
  assert.ok(packets.largest > 1000 && packets.largest <= 1120, `largest frame ${packets.largest} bytes`);
  assert.equal(stats.packetsDiscarded, 0, 'the browser threw packets away');

  let offset = find(sent, recording, MARKER[0], MARKER[1] - MARKER[0], -MARKER[0], recording.length / 2 - MARKER[0]);
  const windows = [];
  for (let at = (LEAD_S + 1) * RATE; at + WINDOW <= (SECONDS - 0.5) * RATE; at += WINDOW) {
    // The jitter buffer may have stretched time since the last window.
    offset = find(sent, recording, at, PROBE, offset - SEARCH, offset + SEARCH);
    windows.push(snr(sent, recording, at, WINDOW, offset));
  }
  windows.sort((a, b) => a - b);
  // The median, so that a window the jitter buffer stretched on a busy machine does not count.
  const median = windows[Math.floor(windows.length / 2)];
  t.diagnostic(`median SNR ${median.toFixed(1)} dB over ${windows.length} windows, largest frame ${packets.largest} bytes`);
  assert.ok(median > 20, `median SNR ${median.toFixed(1)} dB`);
});

test('lost packets are made up once the host sends audio twice', { skip: !bin && 'WS_AUDIO_PATH_BIN not set', timeout: 240000 }, async (t) => {
  // Long enough that the few seconds before redundancy comes on are a small part of it: a session's
  // first reports do not count.
  const sent = signal(40);
  const play = (mode, rate) => playThroughBrowser(bin, sent, { kbps: 192, frameMs: 10, leadMs: LEAD_S * 1000, bufferMs: BUFFER_MS, mode, loss: { rate, seed: 5 } });
  const events = (r) => r.stats.concealmentEvents - r.atLead.concealmentEvents;
  const wire = (r) => r.relayed.bytes / r.relayed.packets;

  const clean = await play('auto', 0);
  assert.ok(!clean.log.includes('redundant=true'), 'redundancy came on with nothing lost');
  const plain = await play('plain', 0.05);
  const protectedRun = await play('auto', 0.05);
  t.diagnostic(`concealment events: ${events(plain)} plain, ${events(protectedRun)} with redundancy; ` +
    `bytes a packet: ${wire(clean).toFixed(0)} clean, ${wire(protectedRun).toFixed(0)} with redundancy`);
  assert.ok(protectedRun.log.includes('redundant=true'), 'the loss never turned redundancy on');
  assert.ok(wire(protectedRun) > 1.5 * wire(clean), 'the packets did not carry a second frame');
  assert.ok(events(plain) > 20, `only ${events(plain)} concealment events to make up`);
  assert.ok(events(protectedRun) < events(plain) / 2, `${events(protectedRun)} of ${events(plain)} left`);
});
