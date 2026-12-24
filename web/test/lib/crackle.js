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
// How long the signal takes to fade out before a pause and in after it: a hard edge would be a click.
const FADE = RATE / 200;
// The longest it may take to line up with the sound after a pause.
const RETURN = RATE / 5;
// Both channels under this for over a millisecond is a gap: the signal crosses it in microseconds.
const SILENCE = 0.001;
const GAP = RATE / 1000;

function noise(seed = 1) {
  let s = seed;
  return () => ((s = (s * 48271) % 2147483647) / 2147483647) * 2 - 1;
}

// Silences of several lengths between `from` and `to` seconds, over and over, each with enough sound
// before it for the receiver to settle.
const PAUSES_S = [0.3, 1, 3, 10];
const SOUND_S = 3;
export function pausePattern(from, to) {
  const pauses = [];
  for (let at = from + SOUND_S; ; at += SOUND_S) {
    const end = at + PAUSES_S[pauses.length % PAUSES_S.length];
    if (end + 1 > to) return pauses;
    pauses.push({ from: at, to: end });
    at = end;
  }
}

// How loud the signal is at sample `i`, from 0 in a pause to 1.
function loudness(i, pauses) {
  for (const p of pauses) {
    const away = Math.max(p.from * RATE - i, i - p.to * RATE);
    if (away < 0) return 0;
    if (away < FADE) return 0.5 - 0.5 * Math.cos((Math.PI * away) / FADE);
  }
  return 1;
}

// Interleaved stereo; the tones run through the lead too, so the receiver has settled when it ends.
// It is digital silence in the `pauses`, [{ from, to }] in seconds.
export function testSignal(seconds, pauses = []) {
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
      out[2 * i + ch] = v * loudness(i, pauses);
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
//
// In the signal's `pauses` only clicks count. `returns` has how the sound came back after each: `byMs`
// is how much more delay there is than before it, which nobody hears as a move, and `cleanMs` how long
// it took from its start to the first undamaged window, 0 to 10 at best. Both are null if it took
// over 200 ms.
export function score(sent, got, { from, to = sent.length / 2 / RATE, pauses = [] }) {
  let offset = locate(sent, got);
  const first = Math.round(from * RATE);
  const last = Math.round(to * RATE);
  // The marker is before the scored part: line up again where that starts.
  const near = bestOffset(sent, got, first + offset, offset, SEARCH);
  if (near.db >= GOOD_DB) offset = near.offset;
  const begin = first + offset;
  const seconds = (at) => Number(((at - offset) / RATE).toFixed(4));

  const quiet = pauses.map((p) => ({ from: Math.round(p.from * RATE) - FADE, to: Math.round(p.to * RATE) + FADE }));
  const returns = [];
  const clicks = [];
  const offsets = [];
  const moves = [];
  const bad = [];
  let worst = { db: Infinity, at: null };
  let windows = 0;
  let missed = 0;
  let at = begin;
  // Lines up with the sound after `pause`, if the window at `at` has any; false if not yet.
  const lineUp = (pause) => {
    const found = bestOffset(sent, got, at, offset, SEARCH);
    // Not by the fade: so little sound fits nearly as well some samples away.
    const matches = found.db >= GOOD_DB && at - found.offset >= pause.to;
    if (!matches && at - offset < pause.to + RETURN) return false;
    const ms = (samples) => (matches ? Number(((1000 * samples) / RATE).toFixed(1)) : null);
    returns.push({
      at: pause.to / RATE,
      pauseS: Number(((pause.to - pause.from) / RATE).toFixed(1)),
      byMs: ms(found.offset - offset),
      cleanMs: ms(at - found.offset - pause.to),
    });
    if (matches) offset = found.offset;
    return true;
  };
  const scoreWindow = () => {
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
    missed = db < GOOD_DB ? missed + 1 : 0;
    if (db < GOOD_DB) bad.push(seconds(at));
    if (db < worst.db) worst = { db: Number(db.toFixed(1)), at: seconds(at) };
  };
  for (; at - offset + WINDOW <= last && 2 * (at + WINDOW) <= got.length; at += WINDOW) {
    const pause = quiet[returns.length];
    const t = at - offset;
    if (!pause || t + WINDOW <= pause.from) scoreWindow();
    // The sound may be back sooner than the delay before the pause has it.
    else if (t + SEARCH >= pause.to && lineUp(pause)) scoreWindow();
    offsets.push(offset);
    for (const c of findClicks(got, at, at + WINDOW)) {
      const before = clicks.at(-1);
      if (before && c.start - before.end <= CLICK_SPACING) {
        before.end = c.end;
        before.size = Math.max(before.size, c.size);
      } else clicks.push({ ...c, at: seconds(c.start) });
    }
  }
  // Over the whole stretch at once: a gap may cross windows.
  const gaps = findGaps(got, begin, at)
    .map(({ start, frames }) => ({ start: start - offsets[Math.floor((start - begin) / WINDOW)], frames }))
    .filter(({ start, frames }) => !quiet.some((q) => start < q.to && start + frames > q.from))
    .map(({ start, frames }) => ({
      at: Number((start / RATE).toFixed(4)),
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
    returns,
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

// Padding and resends closer together than this, and at least this many, are a burst: the transport
// probes the bandwidth with one of 80 packets or more, 2 ms at a time.
const BURST_GAP_MS = 5;
const BURST_PACKETS = 20;
// Not counting packets up to this size: a quiet stream is padded with small ones every 5 ms.
const KEEP_ALIVE_BYTES = 120;
// What waited behind a burst comes this long after its end at the latest.
const BURST_WAKE_MS = 15;
// This much later than the promptest packet is late.
const LATE_MS = 1;

export function findBursts(resends, time = 'at') {
  const bursts = [];
  for (const p of resends) {
    if (p.dropped || p.bytes <= KEEP_ALIVE_BYTES) continue;
    const last = bursts.at(-1);
    if (last && p[time] - last.to < BURST_GAP_MS) Object.assign(last, { to: p[time], packets: last.packets + 1, bytes: last.bytes + p.bytes });
    else bursts.push({ from: p[time], to: p[time], packets: 1, bytes: p.bytes });
  }
  return bursts.filter((b) => b.packets >= BURST_PACKETS);
}

// Which audio packets after the first `skip` were late, and which of them during or just after a burst
// of `resends`. By `time` 'at' that is where they reached the relay, so the sender's doing (and the
// relay's own: Node takes a burst in more slowly than it is sent); by 'out', where they left its link.
// A packet is due a frame after the one before; the promptest of all sets the clock.
export function lateness(wire, resends, { skip, frameMs, startedAt, time = 'at' }) {
  let seq = 0;
  const packets = wire.map((p, i) => {
    seq = i ? unwrap(p.seq, seq, 2 ** 16) : p.seq;
    return { at: p[time], delay: p[time] - seq * frameMs, dropped: p.dropped };
  }).slice(skip).filter((p) => !p.dropped);
  const least = packets.reduce((min, p) => Math.min(min, p.delay), Infinity);
  const bursts = findBursts(resends, time);
  const late = packets.filter((p) => p.delay - least > LATE_MS).map((p) => {
    const ms = p.delay - least;
    return {
      at: Number(((p.at - startedAt) / 1000).toFixed(3)),
      ms: Number(ms.toFixed(1)),
      burst: bursts.some((b) => p.at > b.from && p.at - ms < b.to + BURST_WAKE_MS),
    };
  });
  return {
    late: late.length,
    afterBurst: late.filter((p) => p.burst).length,
    maxMs: late.reduce((max, p) => Math.max(max, p.ms), 0),
    // A bad link makes most of them late; the counts say so.
    packets: late.slice(0, 50),
    bursts: bursts.map((b) => ({ at: Number(((b.from - startedAt) / 1000).toFixed(3)), ms: Number((b.to - b.from).toFixed(1)), packets: b.packets, bytes: b.bytes })),
  };
}

// The bandwidth estimates the sender had, as [{ at, bps }] in seconds since sending began: `targets`,
// averaged over 3 s, which the host's encoder follows, and `reported`, as they were once a second.
export function estimates(log) {
  const play = Number(log.match(/PLAY t=([\d.]+)/)?.[1]);
  const read = (line) => [...log.matchAll(line)].map(([, t, bps]) => ({ at: Number((t - play).toFixed(2)), bps: Number(bps) }));
  return { targets: read(/TARGET t=([\d.]+) bps=(\d+)/g), reported: read(/STATS t=([\d.]+) .*?bwe=Some\((\d+)\)/g) };
}

// The host gives its encoder this share of the estimate (BWE_HEADROOM in media.rs).
const HEADROOM = 0.75;

// How a changing link was followed, in seconds; null where that never happened. `cutS`: from
// `videoAt`, when the picture starts to move, until the estimate is down to what the link has.
// `recoverS`: from the last time the link got faster, or from `videoAt` if that is later, until the
// estimate lets the video have 90% of `videoKbps`. `lowestBps` is the lowest estimate since the link
// first got slower.
export function linkTimes({ targets, reported }, rate, { videoAt, videoKbps }) {
  const until = (from, good) => {
    const before = targets.findLast((t) => t.at <= from);
    if (before && good(before.bps)) return 0;
    const then = targets.find((t) => t.at > from && good(t.bps));
    return then ? Number((then.at - from).toFixed(2)) : null;
  };
  const link = rate.findLast(([at]) => at <= videoAt)?.[1];
  const faster = rate.findLast(([, kbps], i) => i && (!kbps || kbps > rate[i - 1][1]));
  const slower = rate.find(([, kbps], i) => i && kbps && (!rate[i - 1][1] || kbps < rate[i - 1][1]));
  const since = (list) => list.filter((t, i) => (list[i + 1]?.at ?? Infinity) > slower[0]).map((t) => t.bps);
  return {
    cutS: link ? until(videoAt, (bps) => bps <= link * 1000) : null,
    recoverS: faster && videoKbps ? until(Math.max(faster[0], videoAt), (bps) => bps * HEADROOM >= 0.9 * videoKbps * 1000) : null,
    lowestBps: slower ? [...since(targets), ...since(reported)].reduce((min, bps) => Math.min(min ?? bps, bps), null) : null,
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
  out.targetMs = emitted ? (1000 * delta('jitterBufferTargetDelay')) / emitted : null;
  // Their difference would hide speeding up that slowing down made good.
  out.stretchedSamples = out.insertedSamplesForDeceleration + out.removedSamplesForAcceleration;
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

// When the receiver played faster or slower than the sound was made, from the rows of `trace`.
export function stretches(rows, { from, to }) {
  return rows
    .filter((r) => r.to > from && r.from < to && r.insertedSamplesForDeceleration + r.removedSamplesForAcceleration > 0)
    .map((r) => ({ from: r.from, to: r.to, inserted: r.insertedSamplesForDeceleration, removed: r.removedSamplesForAcceleration }));
}
