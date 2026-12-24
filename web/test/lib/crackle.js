// Finds damage in a recording of a known signal: clicks, gaps, samples skipped or repeated, and how
// bad its worst 10 ms is. Every fault is counted where it is; nothing is averaged over the run,
// which would hide a few bad windows among many good ones.
export const RATE = 48000;
const WINDOW = RATE / 100;

// Noise in the signal, to line the recording up by.
const MARKER_S = 2;
const MARKER_LEN = 9600;
const MARKER_LEVEL = 0.3;
// Where the marker is looked for: a recording starts up to this long before its signal.
const START_SEARCH = 10 * RATE;

// Two low tones a channel, slowly bent. Their sharp differences are tiny, so any click stands out,
// and with the bends no stretch of the signal looks like another. [Hz, level, bends a second]
const TONES = [
  [[220, 0.2, 0.13], [547, 0.08, 0.19]],
  [[331, 0.2, 0.17], [773, 0.08, 0.23]],
];
const BEND = 0.03;
const NOISE = 0.0002;

// A clean window matches at least this well: Opus alone gives 30 dB or more at the bitrates the host
// uses (the encoder's step in crackle.mjs shows it), so below this something else happened.
const GOOD_DB = 20;
// One offset beats another by this much before it is believed: less is coding noise.
const BETTER_DB = 3;
const SEARCH = 4800;
// Searched every so often while nothing nearby matches.
const WIDE_SEARCH = 2 * RATE;
const WIDE_EVERY = 10;

// Size of the fourth difference that counts as a click. A step of `x` gives 3x; this signal through
// Opus stays under 0.004.
const CLICK = 0.015;
// Discontinuities closer than this are one click.
const CLICK_SPACING = RATE / 500;
// Both channels under this for over a millisecond is a gap: the signal crosses it in microseconds.
const SILENCE = 0.001;
const GAP = RATE / 1000;

function noise(seed = 1) {
  let s = seed;
  return () => ((s = (s * 48271) % 2147483647) / 2147483647) * 2 - 1;
}

// Interleaved stereo; the tones run through the lead too, so the receiver has settled when it ends.
export function testSignal(seconds) {
  const random = noise();
  const frames = Math.round(seconds * RATE);
  const out = new Float32Array(frames * 2);
  const marker = MARKER_S * RATE;
  for (let i = 0; i < frames; i++) {
    const t = i / RATE;
    for (let ch = 0; ch < 2; ch++) {
      let v = NOISE * random();
      for (const [hz, level, bends] of TONES[ch]) {
        v += level * Math.sin(2 * Math.PI * hz * t + ((BEND * hz) / bends) * Math.sin(2 * Math.PI * bends * t));
      }
      out[2 * i + ch] = v;
    }
    if (i >= marker && i < marker + MARKER_LEN) out[2 * i] = out[2 * i + 1] = MARKER_LEVEL * random();
  }
  return out;
}

// How far into the recording (compared with the signal) the marker is. Any part of it may be damaged,
// so excerpts are tried until one is found nearly whole.
function locate(sent, got) {
  const best = { offset: 0, match: 0 };
  for (let k = 0; k < MARKER_LEN && best.match < 0.9; k += WINDOW) {
    const at = MARKER_S * RATE + k;
    let wanted = 0;
    for (let i = at; i < at + WINDOW; i++) wanted += sent[2 * i] ** 2;
    const last = Math.min(START_SEARCH, got.length / 2 - at - WINDOW);
    // The noise is unlike itself a sample away, so every offset is tried.
    for (let offset = -at; offset <= last && best.match < 0.98; offset++) {
      let dot = 0;
      let power = 0;
      for (let i = at; i < at + WINDOW; i++) {
        const g = got[2 * (i + offset)];
        dot += sent[2 * i] * g;
        power += g * g;
      }
      const match = dot / Math.sqrt(wanted * power || 1);
      if (match > best.match) Object.assign(best, { offset, match });
    }
  }
  if (best.match < 0.5) throw new Error(`the marker is not in the recording (best match ${best.match.toFixed(2)})`);
  return best.offset;
}

// SNR in dB of the window of the recording at `at`, taken as the signal `offset` before it.
function snr(sent, got, at, offset, stride = 1) {
  let wanted = 0;
  let error = 0;
  for (let i = at; i < at + WINDOW; i += stride) {
    for (let ch = 0; ch < 2; ch++) {
      const s = sent[2 * (i - offset) + ch] ?? 0;
      wanted += s * s;
      error += (s - (got[2 * i + ch] ?? 0)) ** 2;
    }
  }
  return 10 * Math.log10((wanted || 1e-20) / (error || 1e-20));
}

function bestOffset(sent, got, at, around, reach) {
  const search = (from, to, stride) => {
    let best = { offset: around, db: -Infinity };
    for (let offset = from; offset <= to; offset++) {
      const db = snr(sent, got, at, offset, stride);
      if (db > best.db) best = { offset, db };
    }
    return best;
  };
  const rough = search(around - reach, around + reach, 8);
  return search(rough.offset - 4, rough.offset + 4, 1);
}

function findClicks(got, from, to) {
  const clicks = [];
  // Where the recording stops is not a click.
  for (let i = from; i < Math.min(to, got.length / 2 - 2); i++) {
    let size = 0;
    for (let ch = 0; ch < 2; ch++) {
      const g = (k) => got[2 * (i + k) + ch] ?? 0;
      size = Math.max(size, Math.abs(g(-2) - 4 * g(-1) + 6 * g(0) - 4 * g(1) + g(2)));
    }
    if (size <= CLICK) continue;
    const last = clicks.at(-1);
    if (last && i - last.end <= CLICK_SPACING) {
      last.end = i;
      last.size = Math.max(last.size, size);
    } else {
      clicks.push({ start: i, end: i, size });
    }
  }
  return clicks;
}

function findGaps(got, from, to) {
  const gaps = [];
  let start = null;
  for (let i = from; i <= to; i++) {
    const silent = i < to && Math.abs(got[2 * i]) < SILENCE && Math.abs(got[2 * i + 1]) < SILENCE;
    if (silent) start ??= i;
    else if (start != null) {
      if (i - start > GAP) gaps.push({ start, frames: i - start });
      start = null;
    }
  }
  return gaps;
}

// Scores `got` against `sent` (both interleaved stereo) between `from` and `to` seconds of the
// signal. Times in the result are seconds into the signal, sizes samples per channel. Where hardly
// anything is left undamaged there is nothing to line up by: `badWindows` then says how much, and
// the moves are only a rough guide.
export function score(sent, got, { from, to = sent.length / 2 / RATE }) {
  let offset = locate(sent, got);
  const first = Math.round(from * RATE);
  const last = Math.round(to * RATE);
  // The marker is before the scored part: line up again where that starts.
  const near = bestOffset(sent, got, first + offset, offset, SEARCH);
  if (near.db >= GOOD_DB) offset = near.offset;
  const begin = first + offset;
  const seconds = (at) => Number(((at - offset) / RATE).toFixed(4));

  const clicks = [];
  const offsets = [];
  const moves = [];
  const bad = [];
  let worst = { db: Infinity, at: null };
  let windows = 0;
  let missed = 0;
  let at = begin;
  for (; at - offset + WINDOW <= last && 2 * (at + WINDOW) <= got.length; at += WINDOW) {
    let db = snr(sent, got, at, offset);
    const beside = Math.max(snr(sent, got, at, offset - 1), snr(sent, got, at, offset + 1));
    if (db < GOOD_DB || beside > db + BETTER_DB) {
      const wide = missed % WIDE_EVERY === WIDE_EVERY - 1;
      const found = bestOffset(sent, got, at, offset, wide ? WIDE_SEARCH : SEARCH);
      if (found.offset !== offset && found.db >= GOOD_DB && found.db > db + BETTER_DB) {
        moves.push({ at: seconds(at), by: found.offset - offset });
        offset = found.offset;
        db = found.db;
      }
    }
    windows++;
    offsets.push(offset);
    missed = db < GOOD_DB ? missed + 1 : 0;
    if (db < GOOD_DB) bad.push(seconds(at));
    if (db < worst.db) worst = { db: Number(db.toFixed(1)), at: seconds(at) };
    for (const c of findClicks(got, at, at + WINDOW)) {
      const before = clicks.at(-1);
      if (before && c.start - before.end <= CLICK_SPACING) {
        before.end = c.end;
        before.size = Math.max(before.size, c.size);
      } else clicks.push({ ...c, at: seconds(c.start) });
    }
  }
  // Over the whole stretch at once: a gap may cross windows.
  const gaps = findGaps(got, begin, at).map(({ start, frames }) => ({
    at: Number(((start - offsets[Math.floor((start - begin) / WINDOW)]) / RATE).toFixed(4)),
    ms: Number(((frames * 1000) / RATE).toFixed(2)),
  }));
  const total = (sign) => moves.reduce((n, m) => n + Math.max(0, sign * m.by), 0);
  return {
    seconds: (windows * WINDOW) / RATE,
    // A recording that ends early would otherwise pass for a clean one.
    reached: seconds(at),
    complete: seconds(at) >= to - WINDOW / RATE - 0.0002,
    clicks: clicks.map(({ at, size }) => ({ at, size: Number(size.toFixed(4)) })),
    gaps,
    moves,
    repeated: total(1),
    skipped: total(-1),
    badWindows: bad.length,
    bad,
    worst,
  };
}

// A recorder's blocks are stamped as they are delivered, give or take a millisecond or two, which is
// too rough to place samples by but plenty to see a lost one: the next is stamped a block late.
const JUMP_MS = 2;
// Half a block. Anything over it may be a block missing, so nothing after it can be trusted.
const LOST_MS = 5;
// Blocks bunch up as the track starts. The marker comes later, so nothing scored spans this.
const START_UP_S = 1;

// Whether the `track` recorder's `blocks` (audio.js) follow on from each other. Times are seconds into
// the recording.
export function scoreBlocks(blocks) {
  const jumps = [];
  let frames = 0;
  for (const [i, [ts, size]] of blocks.entries()) {
    if (i) {
      const [before, last] = blocks[i - 1];
      const ms = (ts - before) / 1000 - (1000 * last) / RATE;
      if (Math.abs(ms) > JUMP_MS) jumps.push({ at: Number((frames / RATE).toFixed(3)), ms: Number(ms.toFixed(2)) });
    }
    frames += size;
  }
  return {
    seconds: frames / RATE,
    jumps,
    broken: jumps.filter((j) => j.at >= START_UP_S && Math.abs(j.ms) > LOST_MS).length,
    otherRate: blocks.filter(([, , rate]) => rate !== RATE).length,
  };
}

// Why a run's numbers cannot be used; empty when they can.
export function problems({ encoder, browser, recorder }) {
  const out = [];
  for (const [name, s] of Object.entries({ encoder, browser })) {
    if (!s.complete) out.push(`${name} audio ends at ${s.reached} s`);
  }
  if (recorder.broken) out.push(`${recorder.broken} breaks in the recording`);
  if (recorder.otherRate) out.push('recorded at another sample rate');
  return out;
}

const unwrap = (value, last, size) => {
  const step = (((value - last) % size) + size) % size;
  return last + (step < size / 2 ? step : step - size);
};

// What the host put in its RTP headers after the first `skip` audio packets, from the relay's log:
// how each timestamp step compares with the `samples` in a frame, and sequence numbers missing.
export function scoreWire(wire, { skip, samples }) {
  const packets = [];
  let seq = 0;
  let ts = 0;
  for (const [i, p] of wire.entries()) {
    seq = i ? unwrap(p.seq, seq, 2 ** 16) : p.seq;
    ts = i ? unwrap(p.ts, ts, 2 ** 32) : p.ts;
    packets.push({ seq, ts, at: p.at });
  }
  const scored = packets.slice(skip).sort((a, b) => a.seq - b.seq);
  const errors = [];
  const between = [];
  let missing = 0;
  for (let i = 1; i < scored.length; i++) {
    const [a, b] = [scored[i - 1], scored[i]];
    if (b.seq === a.seq) continue;
    missing += b.seq - a.seq - 1;
    errors.push(b.ts - a.ts - samples * (b.seq - a.seq));
    between.push(b.at - a.at);
  }
  const sorted = (list) => [...list].sort((a, b) => a - b);
  const e = sorted(errors);
  const size = sorted(errors.map(Math.abs));
  const t = sorted(between);
  const pick = (list, q) => list[Math.min(list.length - 1, Math.floor(q * list.length))] ?? null;
  return {
    packets: scored.length,
    missing,
    steps: errors.length,
    irregular: errors.filter((x) => x !== 0).length,
    errorSamples: { min: pick(e, 0), median: pick(e, 0.5), max: pick(e, 1), p95Size: pick(size, 0.95), p99Size: pick(size, 0.99) },
    arrivalMs: { p99: pick(t, 0.99), max: pick(t, 1) },
  };
}

const COUNTERS = ['concealedSamples', 'silentConcealedSamples', 'concealmentEvents', 'insertedSamplesForDeceleration',
  'removedSamplesForAcceleration', 'packetsDiscarded', 'packetsLost', 'fecPacketsReceived'];

// The receiver's inbound-rtp statistics since the lead ended.
export function statsDelta(atLead, stats) {
  const delta = (name) => (stats[name] ?? 0) - (atLead[name] ?? 0);
  const out = Object.fromEntries(COUNTERS.map((name) => [name, delta(name)]));
  const emitted = delta('jitterBufferEmittedCount');
  out.jitterBufferMs = emitted ? (1000 * delta('jitterBufferDelay')) / emitted : null;
  return out;
}

const TRACED = ['concealedSamples', 'concealmentEvents', 'insertedSamplesForDeceleration', 'removedSamplesForAcceleration',
  'packetsReceived', 'packetsDiscarded'];

// What the receiver did between one look at its statistics and the next, beside how the packets reached
// the relay in that time. `samples` are inbound-rtp statistics with `at`, when they were read, on the
// clock of `wire` and `startedAt`. Times come out as seconds since sending began, the signal's own but
// for the delay to the listener. A buffer that ran empty shows as a late packet (`gapMs` far over the
// frame) in or just before the row whose `concealmentEvents` is not 0.
export function trace(samples, wire, startedAt) {
  const time = (at) => Number(((at - startedAt) / 1000).toFixed(3));
  const rows = [];
  let next = 1;
  for (let i = 1; i < samples.length; i++) {
    const [a, b] = [samples[i - 1], samples[i]];
    const delta = (name) => (b[name] ?? 0) - (a[name] ?? 0);
    const emitted = delta('jitterBufferEmittedCount');
    const average = (name) => (emitted > 0 ? Number(((1000 * delta(name)) / emitted).toFixed(1)) : null);
    while (next < wire.length && wire[next].at <= a.at) next++;
    let longest = { gapMs: null, gapAt: null };
    for (; next < wire.length && wire[next].at <= b.at; next++) {
      const gapMs = Number((wire[next].at - wire[next - 1].at).toFixed(1));
      if (gapMs > (longest.gapMs ?? -1)) longest = { gapMs, gapAt: time(wire[next].at) };
    }
    rows.push({
      from: time(a.at),
      to: time(b.at),
      ...Object.fromEntries(TRACED.map((name) => [name, delta(name)])),
      bufferMs: average('jitterBufferDelay'),
      targetMs: average('jitterBufferTargetDelay'),
      ...longest,
    });
  }
  return rows;
}
