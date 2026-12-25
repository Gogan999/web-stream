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
// The highest it gets.
const PEAK = 0.28 + NOISE;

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
// Opus stays under 0.004. Both that and what can be heard beside the signal grow with its level.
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

// How loud the signal is at sample `i`, from 0 in the `pause` to 1.
function loudness(i, pause) {
  const away = pause ? Math.max(pause.from * RATE - i, i - pause.to * RATE) : FADE;
  if (away < 0) return 0;
  return away < FADE ? 0.5 - 0.5 * Math.cos((Math.PI * away) / FADE) : 1;
}

// Interleaved stereo; the tones run through the lead too, so the receiver has settled when it ends.
// It is digital silence in the `pauses`, [{ from, to }] in seconds, and `level` times as loud as it
// is by itself. The marker is not: it only has to be found.
export function testSignal(seconds, pauses = [], level = 1) {
  const random = noise();
  const frames = Math.round(seconds * RATE);
  const out = new Float32Array(frames * 2);
  const marker = MARKER_S * RATE;
  let next = 0;
  for (let i = 0; i < frames; i++) {
    const t = i / RATE;
    // One at a time: ten minutes hold ninety of them, too many to look through for every sample.
    while (next < pauses.length && i >= pauses[next].to * RATE + FADE) next++;
    const loud = level * loudness(i, pauses[next]);
    for (let ch = 0; ch < 2; ch++) {
      let v = NOISE * random();
      for (const [hz, level, bends] of TONES[ch]) {
        v += level * Math.sin(2 * Math.PI * hz * t + ((BEND * hz) / bends) * Math.sin(2 * Math.PI * bends * t));
      }
      out[2 * i + ch] = v * loud;
    }
    if (i >= marker && i < marker + MARKER_LEN) out[2 * i] = out[2 * i + 1] = MARKER_LEVEL * random();
  }
  return out;
}

// `signal` as it is once it was decoded to integers, as a browser does: they end at 1, and Opus bends
// each half wave that goes over that until it fits (opus_pcm_soft_clip) in place of cutting its top
// off. The same array if nothing goes over.
export function softClip(signal) {
  if (signal.every((v) => Math.abs(v) <= 1)) return signal;
  // All that the bend can take; Opus cuts there first.
  const out = signal.map((v) => Math.max(-2, Math.min(2, v)));
  for (let ch = 0; ch < 2; ch++) {
    for (let from = ch, to; from < out.length; from = to) {
      const up = out[from] >= 0;
      let peak = 0;
      for (to = from; to < out.length && out[to] >= 0 === up; to += 2) peak = Math.max(peak, Math.abs(out[to]));
      if (peak <= 1) continue;
      const bend = ((up ? -1 : 1) * (peak - 1)) / peak ** 2;
      for (let i = from; i < to; i += 2) out[i] += bend * out[i] ** 2;
    }
  }
  return out;
}

// Windows turns down whatever would go over full scale before anyone can capture it, by an amount that
// changes as the sound does. This is the least that may be left of the signal at `level`; 1 where it
// has no reason to.
export const limiterGain = (level) => Math.min(1, 0.95 / (PEAK * level));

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

// What the window at `at` was turned down by, from `least` to 1.
function gainOf(sent, got, at, offset, least, stride) {
  let power = 0;
  let dot = 0;
  for (let i = 2 * at; i < 2 * (at + WINDOW); i += 2 * stride) {
    for (let k = i; k < i + 2; k++) {
      const s = sent[k - 2 * offset] ?? 0;
      power += s * s;
      dot += s * (got[k] ?? 0);
    }
  }
  return Math.min(1, Math.max(least, dot / (power || 1)));
}

// SNR in dB of the window of the recording at `at`, taken as the signal `offset` before it, which may
// have been turned down to `least`.
function snr(sent, got, at, offset, least, stride = 1) {
  const gain = least < 1 ? gainOf(sent, got, at, offset, least, stride) : 1;
  let wanted = 0;
  let error = 0;
  for (let i = at; i < at + WINDOW; i += stride) {
    for (let ch = 0; ch < 2; ch++) {
      const s = gain * (sent[2 * (i - offset) + ch] ?? 0);
      wanted += s * s;
      error += (s - (got[2 * i + ch] ?? 0)) ** 2;
    }
  }
  return 10 * Math.log10((wanted || 1e-20) / (error || 1e-20));
}

function bestOffset(sent, got, at, around, reach, least) {
  const search = (from, to, stride) => {
    let best = { offset: around, db: -Infinity };
    for (let offset = from; offset <= to; offset++) {
      const db = snr(sent, got, at, offset, least, stride);
      if (db > best.db) best = { offset, db };
    }
    return best;
  };
  const rough = search(around - reach, around + reach, 8);
  return search(rough.offset - 4, rough.offset + 4, 1);
}

function findClicks(got, from, to, smallest) {
  const clicks = [];
  // Where the recording stops is not a click.
  for (let i = from; i < Math.min(to, got.length / 2 - 2); i++) {
    let size = 0;
    for (let ch = 0; ch < 2; ch++) {
      const g = (k) => got[2 * (i + k) + ch] ?? 0;
      size = Math.max(size, Math.abs(g(-2) - 4 * g(-1) + 6 * g(0) - 4 * g(1) + g(2)));
    }
    if (size <= smallest) continue;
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
//
// `sent` is what a chain without a fault gives: `level` is what it was made with, and `leastGain` how
// far something on the way may have turned it down (`limiterGain`). The delay may change as often as
// it likes, as it does where two clocks differ: `moved` is by how many samples it did in all, pauses
// included.
export function score(sent, got, { from, to = sent.length / 2 / RATE, pauses = [], level = 1, leastGain = 1 }) {
  let offset = locate(sent, got);
  const first = Math.round(from * RATE);
  const last = Math.round(to * RATE);
  // The marker is before the scored part: line up again where that starts.
  const near = bestOffset(sent, got, first + offset, offset, SEARCH, leastGain);
  if (near.db >= GOOD_DB) offset = near.offset;
  const begin = first + offset;
  const offsetAtFirst = offset;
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
    const found = bestOffset(sent, got, at, offset, SEARCH, leastGain);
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
    let db = snr(sent, got, at, offset, leastGain);
    const beside = Math.max(snr(sent, got, at, offset - 1, leastGain), snr(sent, got, at, offset + 1, leastGain));
    if (db < GOOD_DB || beside > db + BETTER_DB) {
      const wide = missed % WIDE_EVERY === WIDE_EVERY - 1;
      const found = bestOffset(sent, got, at, offset, wide ? WIDE_SEARCH : SEARCH, leastGain);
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
    for (const c of findClicks(got, at, at + WINDOW, CLICK * level)) {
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
    moved: offset - offsetAtFirst,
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

// Why a run's numbers cannot be used; empty when they can. `underruns` is how often the player that a
// capture listened to had nothing to play, and `redNever` that audio was to go out twice and did not.
export function problems({ encoder, browser, recorder, underruns = 0, redNever = false, silent = 0 }) {
  const out = [];
  for (const [name, s] of Object.entries({ encoder, browser })) {
    if (!s.complete) out.push(`${name} audio ends at ${s.reached} s`);
  }
  if (recorder.broken) out.push(`${recorder.broken} breaks in the recording`);
  if (recorder.otherRate) out.push('recorded at another sample rate');
  if (underruns) out.push(`the player ran dry ${underruns} times`);
  if (redNever) out.push('audio never went out twice');
  // One is the silence a session starts with. Otherwise it is not known where on the wire the scored
  // part begins.
  if (silent < 0 || silent > 1) out.push(`${silent} packets more than were encoded`);
  return out;
}

const unwrap = (value, last, size) => {
  const step = (((value - last) % size) + size) % size;
  return last + (step < size / 2 ? step : step - size);
};

// How long a pause lasts before Opus DTX leaves packets out of it, in seconds (DTX_AFTER in encode.rs,
// and libopus takes 0.2 more).
const DTX_AFTER_S = 2;

// Whether a packet that came at second `at` may have unsent silence after it.
export const dtxMayFollow = (pauses) => (at) => pauses.some((p) => at >= p.from + DTX_AFTER_S && at < p.to + CAPTURED_S);

// The largest datagram an Opus DTX packet comes in: 1 byte of its own, the rest is RTP and SRTP. And
// the most Opus leaves out before it sends a full packet, in samples.
const DTX_DATAGRAM = 64;
const DTX_MAX = 0.4 * RATE;

// How many whole frames of `samples` were not sent between packets `a` and `b` of the relay's log.
function unsentFrames(a, b, samples) {
  const gap = unwrap(b.ts, a.ts, 2 ** 32) - a.ts - samples * (unwrap(b.seq, a.seq, 2 ** 16) - a.seq);
  return a.bytes <= DTX_DATAGRAM && gap > 0 && gap <= DTX_MAX && gap % samples === 0 ? gap / samples : 0;
}

// What the host put in its RTP headers after the first `skip` audio packets, from the relay's log:
// how each timestamp step compares with the `samples` in a frame, and sequence numbers missing. Whole
// frames that DTX did not send, where `mayLeaveOut` accepts it by the arrival in ms, are `leftOut`.
export function scoreWire(wire, { skip, samples, mayLeaveOut = () => false }) {
  const packets = [];
  let seq = 0;
  let ts = 0;
  for (const [i, p] of wire.entries()) {
    seq = i ? unwrap(p.seq, seq, 2 ** 16) : p.seq;
    ts = i ? unwrap(p.ts, ts, 2 ** 32) : p.ts;
    packets.push({ seq, ts, at: p.at, bytes: p.bytes });
  }
  const scored = packets.slice(skip).sort((a, b) => a.seq - b.seq);
  const errors = [];
  const between = [];
  let missing = 0;
  let leftOut = 0;
  for (let i = 1; i < scored.length; i++) {
    const [a, b] = [scored[i - 1], scored[i]];
    if (b.seq === a.seq) continue;
    missing += b.seq - a.seq - 1;
    const unsent = mayLeaveOut(a.at) ? unsentFrames(a, b, samples) : 0;
    leftOut += unsent;
    errors.push(b.ts - a.ts - samples * (b.seq - a.seq + unsent));
    if (!unsent) between.push(b.at - a.at);
  }
  const sorted = (list) => [...list].sort((a, b) => a - b);
  const e = sorted(errors);
  const size = sorted(errors.map(Math.abs));
  const t = sorted(between);
  const pick = (list, q) => list[Math.min(list.length - 1, Math.floor(q * list.length))] ?? null;
  return {
    packets: scored.length,
    missing,
    leftOut,
    steps: errors.length,
    irregular: errors.filter((x) => x !== 0).length,
    errorSamples: { min: pick(e, 0), median: pick(e, 0.5), max: pick(e, 1), p95Size: pick(size, 0.95), p99Size: pick(size, 0.99) },
    arrivalMs: { p99: pick(t, 0.99), max: pick(t, 1) },
  };
}

// The payload type of audio that goes out twice (RFC 2198 RED), as the host offers it.
export const RED_PT = 63;
// How far from a change of that a click may be and still be put down to it, in seconds.
const NEAR_CHANGE_S = 0.5;

// When audio began and stopped going out twice, going by the packets themselves, as [{ at, on }] in
// seconds since sending began; and how many of `clicks` are near one of these. A frame too big to go
// out twice in one packet goes out once, so at 510 kb/s, until the encoder has heard of the change and
// keeps them smaller, it may seem to go on and off.
export function redundancy(wire, clicks, startedAt) {
  const changes = [];
  for (const p of wire) {
    const on = p.pt === RED_PT;
    if (on !== (changes.at(-1)?.on ?? false)) changes.push({ at: Number(((p.at - startedAt) / 1000).toFixed(3)), on });
  }
  const near = clicks.filter((c) => changes.some(({ at }) => Math.abs(c.at - at) <= NEAR_CHANGE_S));
  return { changes, clicksNear: near.length };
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
// The clock of a sound card is taken as the PC's for this long, in seconds.
const ONE_CLOCK_S = 10;
// How long after a pause the first packets of the sound may take to come out of a capture, in seconds.
const CAPTURED_S = 0.1;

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
// A packet is due a frame after the one before; the promptest of all sets the clock, or of those that
// `clockAt` gives the same answer for, asked with their second. It leaves out those it gives null for.
export function lateness(wire, resends, { skip, frameMs, startedAt, time = 'at', clockAt = () => 0 }) {
  let seq = 0;
  const packets = wire.map((p, i) => {
    seq = i ? unwrap(p.seq, seq, 2 ** 16) : p.seq;
    return { at: p[time], delay: p[time] - seq * frameMs, dropped: p.dropped, clock: clockAt((p[time] - startedAt) / 1000) };
  }).slice(skip).filter((p) => !p.dropped && p.clock !== null);
  const least = new Map();
  for (const p of packets) least.set(p.clock, Math.min(least.get(p.clock) ?? Infinity, p.delay));
  const bursts = findBursts(resends, time);
  const late = packets.filter((p) => p.delay - least.get(p.clock) > LATE_MS).map((p) => {
    const ms = p.delay - least.get(p.clock);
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

// `clockAt` for sound from a sound card, a real or a made up one. It drifts, and in the `pauses` the
// host puts that right by leaving out packets or adding some, so each sound has its own clock, a new
// one every so often, and the packets of the silence say nothing. The pauses are where the signal has
// them, which a clock that is `ppm` fast comes to that much sooner.
export const cardClock = (pauses, ppm = 0) => (at) => {
  const second = at * (1 + ppm / 1e6);
  if (pauses.some((p) => second >= p.from && second < p.to + CAPTURED_S)) return null;
  return `${pauses.filter((p) => p.to <= second).length} ${Math.floor(second / ONE_CLOCK_S)}`;
};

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
// first got slower. With `endAt`, when the run ended, later estimates don't count, and there is also
// `watchedS`: how long it went on after the moment `recoverS` counts from, so the least a video took that
// never came back, and never less than one that did.
export function linkTimes({ targets, reported }, rate, { videoAt, videoKbps, endAt }) {
  const until = (from, good) => {
    const before = targets.findLast((t) => t.at <= from);
    if (before && good(before.bps)) return 0;
    const then = targets.find((t) => t.at > from && t.at <= (endAt ?? Infinity) && good(t.bps));
    return then ? Number((then.at - from).toFixed(2)) : null;
  };
  const link = rate.findLast(([at]) => at <= videoAt)?.[1];
  const faster = rate.findLast(([, kbps], i) => i && (!kbps || kbps > rate[i - 1][1]));
  const slower = rate.find(([, kbps], i) => i && kbps && (!rate[i - 1][1] || kbps < rate[i - 1][1]));
  const since = (list) => list.filter((t, i) => (list[i + 1]?.at ?? Infinity) > slower[0]).map((t) => t.bps);
  return {
    cutS: link ? until(videoAt, (bps) => bps <= link * 1000) : null,
    recoverS: faster && videoKbps ? until(Math.max(faster[0], videoAt), (bps) => bps * HEADROOM >= 0.9 * videoKbps * 1000) : null,
    ...(endAt != null && faster ? { watchedS: Number(Math.max(0, endAt - Math.max(faster[0], videoAt)).toFixed(2)) } : {}),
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
// frame) in or just before the row whose `concealmentEvents` is not 0. Silence that was not sent, in
// frames of `frameMs`, is no gap.
export function trace(samples, wire, startedAt, frameMs = 10) {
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
      if (unsentFrames(wire[next - 1], wire[next], (RATE / 1000) * frameMs)) continue;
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
