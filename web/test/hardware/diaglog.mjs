// Reads the host's diagnostic log (WS_DIAG=<file>, crates/diag) and counts what happened inside a
// measured window, for the hardware harnesses (soak.mjs). Pure functions: no files, no processes, so
// test/unit/diaglog.test.js covers them on a small inline sample.
//
//   import { parseLog, hostCounters } from './diaglog.mjs';
//   const counters = hostCounters(parseLog(text), from, to); // from/to: wall-clock Unix ms
//
// Every line is "<unix ms> <ms since start> <kind> key=value ...", written by crates/diag. The values
// are Rust Display or Debug output, so a value can be `Some(2)`, `None`, or a struct with spaces in
// it (`trouble=Trouble { late_frames: 0, ... }`, `config=VideoConfig { ... }`). The parser takes the
// first whitespace-free run after each `key=` and leaves the rest alone, so a field the host adds
// later never breaks it; a struct is read on demand by name (parseStruct). Some kinds start with a
// bare word instead of a key (`hold start ...`, `media_event keyframe_needed ...`): that word is `_`.
//
// The writer thread also writes "- - diag_dropped lines=N" when its queue overflowed. It carries no
// time, so it takes the previous line's: it is written at about that moment, and a run whose counts
// may be short says so (diagDropped) instead of looking clean.
import { percentile } from '../lib/metrics.js';

// One line, or null for a blank or foreign one. { wall, mono, kind, rest, f }.
export function parseLine(line) {
  const m = /^(\d+|-) (\d+(?:\.\d+)?|-) (\w+) ?(.*)$/.exec(line.trimEnd());
  if (!m) return null;
  return {
    wall: m[1] === '-' ? null : Number(m[1]),
    mono: m[2] === '-' ? null : Number(m[2]),
    kind: m[3],
    rest: m[4],
    f: parseFields(m[4]),
  };
}

// key=value pairs; `Some(...)` is kept whole even with a space inside. The first bare word is `_`.
export function parseFields(rest) {
  const f = {};
  const bare = /^([A-Za-z_][\w-]*)(?:\s|$)/.exec(rest);
  if (bare && !rest.startsWith(`${bare[1]}=`)) f._ = bare[1];
  for (const m of rest.matchAll(/(?:^|\s)(\w+)=(Some\([^)]*\)|\S*)/g)) {
    if (!(m[1] in f)) f[m[1]] = m[2];
  }
  return f;
}

// A number from `2`, `2.5`, `Some(2)` or `Some(0.0)`; null for `None`, `-`, missing or not a number.
export function num(v) {
  if (v == null) return null;
  const m = /^Some\((.*)\)$/.exec(v);
  const s = m ? m[1] : v;
  if (s === '' || s === 'None' || s === '-') return null;
  const n = Number(s);
  return Number.isFinite(n) ? n : null;
}

// The numeric fields of a Debug struct in the line, e.g. parseStruct(rest, 'Trouble') ->
// { browser_keyframe_requests: 0, late_frames: 1, ... }; null when the line has none.
export function parseStruct(rest, name) {
  const at = rest.indexOf(`${name} {`);
  if (at < 0) return null;
  const end = rest.indexOf('}', at);
  const body = rest.slice(at + name.length + 2, end < 0 ? undefined : end);
  const out = {};
  for (const m of body.matchAll(/(\w+): (-?\d+(?:\.\d+)?)/g)) out[m[1]] = Number(m[2]);
  return out;
}

// Every line of a log, in order, with a time for each (see diag_dropped above).
export function parseLog(text) {
  const out = [];
  let last = null;
  for (const line of text.split(/\r?\n/)) {
    const e = parseLine(line);
    if (!e) continue;
    if (e.wall == null) e.wall = last;
    else last = e.wall;
    if (e.wall == null) continue; // before any timed line: nowhere to put it
    out.push(e);
  }
  return out;
}

// The lines with from <= wall < to (wall-clock Unix ms, the same clock a page's
// performance.timeOrigin + now() reads on this machine).
export function cutWindow(entries, from, to) {
  return entries.filter((e) => e.wall >= from && e.wall < to);
}

// How much a cumulative counter (one the host reports as a running total, like video_egress's
// nacks) grew over the window: from its last value before `from` (or its first inside, when it
// only starts inside) to its last value inside. A drop to a lower value is a restart (a new stream)
// and counts from 0 again, so a restart never subtracts.
export function counterDelta(entries, from, to, kind, key) {
  let prev = null;
  let total = 0;
  let seen = false;
  for (const e of entries) {
    if (e.kind !== kind || e.wall >= to) continue;
    const v = num(e.f[key]);
    if (v == null) continue;
    if (e.wall < from) {
      prev = v;
      continue;
    }
    seen = true;
    if (prev == null) prev = v;
    else {
      total += v >= prev ? v - prev : v;
      prev = v;
    }
  }
  return seen ? total : null;
}

const round = (v, d = 2) => (v == null ? null : Math.round(v * 10 ** d) / 10 ** d);
const stats = (xs) => ({ n: xs.length, min: xs.length ? Math.min(...xs) : null, p50: percentile(xs, 50), max: xs.length ? Math.max(...xs) : null });
const tally = (xs) => xs.reduce((o, k) => ((o[k] = (o[k] ?? 0) + 1), o), {});

// The IDRs in the window that start a new picture size, display or stream (the first frame after a
// capture_resize, capture_switch or streaming line) rather than repair a loss: a resolution step
// makes one without anything having gone wrong, so it must not count as a recovery.
export function restartIdrs(entries, from, to) {
  let pending = false;
  let n = 0;
  for (const e of entries) {
    if (e.wall >= to) break;
    if (e.kind === 'capture_resize' || e.kind === 'capture_switch' || e.kind === 'streaming') pending = true;
    else if (e.kind === 'frame') {
      if (pending && e.f.idr === 'true' && e.wall >= from) n++;
      pending = false;
    }
  }
  return n;
}

// How long after the connection the opening lasts: the start rate, the first keyframe and the
// estimate's ramp. No longer than soak.mjs's default --lead, so there it is over before the window.
export const OPENING_MS = 15000;

// The opening of the connection a window belongs to: [connected, connected + OPENING_MS), cut short
// at the window so no frame is in both. The transport asks for lane 0's keyframe as it connects
// (crates/transport/src/lib.rs), and that line is the connection's time; the last one before the
// window counts, since an earlier one is a connection that was replaced. Null without one.
export function openingOf(entries, from) {
  const connected = entries.findLast((e) => e.kind === 'keyframe_needed' && e.f.cause === 'connected' && e.wall <= from);
  return connected ? [connected.wall, Math.min(connected.wall + OPENING_MS, from)] : null;
}

// A size step undone within this long is a reversal (C7).
export const FLAP_MS = 60000;

// The main stream's changes of height in the window [from, to), and how many of them went back on
// an earlier one (C7). Read from the `streaming` lines (a new stream's config, or resized=), which
// carry the size really streamed: the larger of the two controllers' steps (scale.rs, bottleneck.rs),
// where an `autoscale` line is only one controller's wish. A reversal is a step the other way within
// FLAP_MS of the one before; one of those is right when the link itself recovered. A flap is two in a
// row (down, up, down again) with all three inside FLAP_MS: the size didn't hold. Steps before the
// window are not counted, but the first ones in it are judged against them.
export function sizeSteps(entries, from, to) {
  const all = [];
  let height = null;
  for (const e of entries) {
    if (e.wall >= to) break;
    if (e.kind !== 'streaming' || e.f._ === 'second') continue; // the second monitor's own stream
    const h = Number(/^\d+x(\d+)$/.exec(e.f.resized ?? '')?.[1] ?? parseStruct(e.rest, 'VideoConfig')?.height);
    if (!h) continue;
    if (height != null && h !== height) all.push({ t: e.wall, from: height, to: h });
    height = h;
  }
  const up = (s) => s.to > s.from;
  // Whether step i goes the other way from the one before it.
  const turns = (i) => i > 0 && up(all[i]) !== up(all[i - 1]);
  const count = (hit) => all.filter((s, i) => s.t >= from && hit(s, i)).length;
  return {
    down: count((s) => !up(s)),
    up: count(up),
    reversals: count((s, i) => turns(i) && s.t - all[i - 1].t <= FLAP_MS),
    flaps: count((s, i) => turns(i) && turns(i - 1) && s.t - all[i - 2].t <= FLAP_MS),
    steps: all.filter((s) => s.t >= from),
  };
}

// Percentiles of the pacer queue's age when each frame of `entries` was sent (A6).
function pacerAge(entries) {
  const ages = entries.filter((e) => e.kind === 'send').map((e) => num(e.f.pacer_age_ms)).filter((v) => v != null);
  return { p50: percentile(ages, 50), p95: percentile(ages, 95), p99: percentile(ages, 99), max: ages.length ? Math.max(...ages) : null };
}

// The host-side figures for the window [from, to): what the encoder made, what the transport dropped
// or held back, what the browser asked for, and what the bandwidth estimate did. Kinds and fields:
// crates/capture/src/session.rs (frame), win/pipeline.rs (hold, dxgi_lost, capture_resize,
// capture_error, cap_cmd), crates/transport/src/session.rs (late_drop, broken_drop, bwe,
// video_egress, browser_keyframe_request), crates/transport/src/lib.rs (send, transport_stats,
// keyframe_needed, frames_lost, video_queue_drop, send_drop, loop_timer_late), crates/host/src/
// media.rs (media_event, autoscale, bottleneck, encoder_bitrate, media_slow_event).
export function hostCounters(entries, from, to) {
  const w = cutWindow(entries, from, to);
  const of = (kind) => w.filter((e) => e.kind === kind);

  const frames = of('frame');
  const sent = frames.filter((e) => e.f.out === 'sent');
  const idrs = frames.filter((e) => e.f.idr === 'true');
  const kbps = frames.map((e) => num(e.f.kbps)).filter((v) => v != null);
  const restarts = restartIdrs(entries, from, to);

  // Holds: the capture pipeline waiting for the transport to drain (backpressure). A chained
  // MAX_HOLD hold writes no second start, so the ends are counted too.
  const holds = of('hold');
  const holdEnds = holds.filter((e) => e.f._ === 'end');
  const holdMs = holdEnds.map((e) => num(e.f.after_ms)).filter((v) => v != null);
  const holdHow = tally(holdEnds.map((e) => e.rest.split(/\s+/)[1] ?? '?'));

  // transport_stats' Trouble counters are taken (reset) at every report, so the window's count is
  // the sum of the reports inside it, not last minus first. A report covers the interval before it,
  // so the first one inside the window also counts up to one report interval from before it.
  const trouble = {};
  const bwe = [];
  const rtt = [];
  for (const e of of('transport_stats')) {
    for (const [k, v] of Object.entries(parseStruct(e.rest, 'Trouble') ?? {})) trouble[k] = (trouble[k] ?? 0) + v;
    const b = num(e.f.bwe);
    if (b != null) bwe.push(b / 1000);
    const r = num(e.f.rtt_ms);
    if (r != null) rtt.push(r);
  }

  const sends = of('send');
  const sinceEnc = sends.map((e) => num(e.f.since_enc_ms)).filter((v) => v != null);
  const timerLate = of('loop_timer_late').map((e) => num(e.f.ms)).filter((v) => v != null);
  const slowEvents = of('media_slow_event').map((e) => num(e.f.ms)).filter((v) => v != null);
  const egress = (key) => counterDelta(entries, from, to, 'video_egress', key);
  const sum = (xs) => xs.reduce((a, b) => a + b, 0);
  const opening = openingOf(entries, from);

  return {
    lines: w.length,
    // Lines the diag writer could not keep: when > 0, every count here may be short.
    diagDropped: sum(of('diag_dropped').map((e) => num(e.f.lines) ?? 0)),
    frames: {
      total: frames.length,
      encoded: sent.length,
      // The encoder's output channel was full: the frame was thrown away before the transport.
      outFull: frames.filter((e) => e.f.out === 'full').length,
      repeats: frames.filter((e) => e.f.repeat === 'true').length,
      idr: idrs.length,
      idrByWhy: tally(idrs.map((e) => e.f.why ?? '-')),
      // IDRs after a size, display or stream change, and the rest: the recoveries.
      idrRestart: restarts,
      idrRecovery: idrs.length - restarts,
      intra: frames.filter((e) => e.f.intra === 'true').length,
      repair: frames.filter((e) => e.f.repair === 'true').length,
      kbpsP50: percentile(kbps, 50),
      bytesP50: percentile(frames.map((e) => num(e.f.bytes)).filter((v) => v != null), 50),
    },
    lateDrops: of('late_drop').length,
    brokenDrops: of('broken_drop').length,
    queueDrops: of('video_queue_drop').length,
    framesLost: tally(of('frames_lost').map((e) => e.f.why ?? '?')),
    sendDrops: of('send_drop').length,
    holds: {
      starts: holds.filter((e) => e.f._ === 'start').length,
      ends: holdEnds.length,
      endedBy: holdHow,
      ms: round(sum(holdMs)),
      maxMs: holdMs.length ? Math.max(...holdMs) : 0,
    },
    keyframeNeeded: tally(of('keyframe_needed').map((e) => `${e.f.cause ?? '?'}${e.f.suppressed === 'true' ? ':suppressed' : ''}`)),
    browserKeyframeRequests: tally(of('browser_keyframe_request').map((e) => e.f.kind ?? '?')),
    mediaEvents: tally(of('media_event').map((e) => e.f._ ?? '?')),
    recover: of('cap_cmd').filter((e) => e.f._ === 'recover').length,
    lostCmd: of('cap_cmd').filter((e) => e.f._ === 'lost').length,
    trouble,
    egress: { nacks: egress('nacks'), plis: egress('plis'), firs: egress('firs'), packets: egress('packets'), bytes: egress('bytes') },
    bweKbps: { n: bwe.length, min: bwe.length ? round(Math.min(...bwe), 0) : null, p50: round(percentile(bwe, 50), 0) },
    rttMs: stats(rtt),
    pacerAgeMs: pacerAge(sends),
    // The one figure here from outside the window: a connection's first seconds queue in the pacer
    // for their own reasons, and one p99 over both would hide which of the two it came from.
    pacerAgeOpeningMs: opening && { seconds: round((opening[1] - opening[0]) / 1000), ...pacerAge(cutWindow(entries, ...opening)) },
    sinceEncP50: percentile(sinceEnc, 50),
    sends: sends.length,
    sendResults: tally(sends.map((e) => e.f.result ?? '?')),
    captureResizes: of('capture_resize').filter((e) => e.f.size).map((e) => e.f.size),
    sizeSteps: sizeSteps(entries, from, to),
    autoscale: of('autoscale').map((e) => `${e.f.step}:${e.f.size}`),
    bottlenecks: tally(of('bottleneck').map((e) => e.f.limiter ?? '?')),
    encoderBitrateChanges: of('encoder_bitrate').length,
    dxgiLost: of('dxgi_lost').length,
    captureErrors: of('capture_error').length,
    loopTimerLate: { n: timerLate.length, max: timerLate.length ? Math.max(...timerLate) : null },
    mediaSlowEvents: { n: slowEvents.length, max: slowEvents.length ? Math.max(...slowEvents) : null },
  };
}
