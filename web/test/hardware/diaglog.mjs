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
// Percentiles of a latency, for the ones judged by their tail as well as their middle.
const spread = (xs) => ({
  n: xs.length, p50: round(percentile(xs, 50)), p95: round(percentile(xs, 95)), p99: round(percentile(xs, 99)),
  max: xs.length ? round(xs.reduce((a, b) => Math.max(a, b))) : null,
});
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

// Breaks of the capture that dxgi_lost and capture_error don't show, in the window [from, to). A resize
// that finds the GPU or display gone, or whose duplication doesn't open again, writes only a
// capture_resize line saying so (`inResize`). `recoveries` are the capture_recovered lines of outages
// that touch the window, so one that began before it, or without any line, is seen too; its `ms` says
// when it began.
export function captureBreaks(entries, from, to) {
  const inResize = cutWindow(entries, from, to).filter((e) => e.kind === 'capture_resize' && (e.f.later === 'true' || 'dup_failed' in e.f));
  const recoveries = entries.filter((e) => e.kind === 'capture_recovered' && e.wall >= from && e.wall - (num(e.f.ms) ?? 0) < to);
  return { inResize: inResize.length, recoveries: recoveries.map((e) => ({ why: e.f.why ?? '?', ms: num(e.f.ms) })) };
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

// A frame's submit_at_us comes this soon after the gpu_time line's slot_cpu_us of the same frame, us.
// Not with in_slot=true, where the frame can be held in between.
const SUBMIT_US = 50000;
// The parts of a frame's time up to submit_at_us, and how far off their sum can be, us: each is
// rounded to 0.01 ms.
const TO_SUBMIT = ['held_ms', 'pre_ms', 'slot_ms', 'submit_ms'];
const SUM_US = 50;
// How far around a frame to look for the quickest starts of a slot copy, us: long enough for some of
// them to find the GPU free, short enough that the two clocks drift apart at a steady rate.
const CLOCK_US = 5e6;
// Two starts further apart than this, us, were read on different GPUs' clocks.
const OTHER_CLOCK_US = 1e6;

// What the GPU did in the window [from, to) against how long its frames took (A1, A2), from the
// sampled `gpu_time` lines (crates/capture/src/win/gputime.rs). All in ms:
//   copy, blt, slot, work: the passes, and the three together
//   wait: between the end of the Blt and the start of the slot copy, on the GPU's clock (about 0
//     with in_slot=true: the Blt wrote into the slot, and there is no copy)
//   total: capture to encoded (held + pre + slot + submit + event + bits), of the same frames
//   notWork: total - work, the part these passes can't explain
//   queue: from handing over the slot copy to the GPU starting it, beyond the quickest of the frames
//     within CLOCK_US. The clocks of the GPU and the CPU have no common zero, so only the difference
//     between frames is known: a wait that every frame has does not show. They don't run at quite the
//     same rate either (50 ppm is 0.25 ms in 5 s), so a frame is held against the lowest line from
//     one before it to one after it. No steady drift can lift that line above the starts that didn't
//     wait, so queue is never too high. A frame with none on one side gets 0. It
//     includes a Blt still running from the same frame. With in_slot=true it is the wait of the
//     first pass instead, as they are all handed over together.
//   encode: from the end of the slot copy to the completion event: the encoder, with any wait for it
//     and the quickest start above. With in_slot=true the picture can be ready long before the frame
//     goes into the encoder (it is held for pacing), so from that if it is later.
// `unmatched` counts the samples with no `frame` line, `disjoint` those whose clock changed. Frames
// are matched by index and time, since each capture pipeline counts from 0.
export function gpuTimes(entries, from, to) {
  const lines = cutWindow(entries, from, to).filter((e) => e.kind === 'gpu_time');
  const timed = lines.filter((e) => num(e.f.work_us) != null).map((e) => {
    const s = {
      idx: e.f.idx, inSlot: e.f.in_slot === 'true',
      work: num(e.f.work_us), wait: num(e.f.wait_us), copy: num(e.f.copy_us), blt: num(e.f.blt_us), slot: num(e.f.slot_us),
      at: num(e.f.slot_cpu_us),
    };
    // What was handed over at `at`: the slot copy, or every pass. How long that took, and when it
    // started, on the GPU's clock less the host's.
    const before = s.inSlot ? s.copy + s.blt + s.wait : 0;
    s.took = before + s.slot;
    s.start = num(e.f.slot_gpu_us) - before - s.at;
    return s;
  }).sort((a, b) => a.at - b.at);

  const wanted = new Set(timed.map((s) => s.idx));
  const frames = new Map();
  for (const e of entries) {
    if (e.kind !== 'frame' || !wanted.has(e.f.idx)) continue;
    if (!frames.has(e.f.idx)) frames.set(e.f.idx, []);
    frames.get(e.f.idx).push(e);
  }
  const us = (e, keys) => 1000 * keys.reduce((sum, k) => sum + (num(e.f[k]) ?? 0), 0);
  timed.forEach((s, i) => {
    // The samples on one side of this one, on the same clock.
    const near = (step) => {
      const out = [];
      for (let j = i + step; timed[j] && Math.abs(timed[j].at - s.at) <= CLOCK_US; j += step) {
        if (timed[j].at !== s.at && Math.abs(timed[j].start - s.start) <= OTHER_CLOCK_US) out.push(timed[j]);
      }
      return out;
    };
    const later = near(1);
    let quickest = s.start;
    for (const a of near(-1)) {
      for (const b of later) quickest = Math.min(quickest, a.start + (b.start - a.start) * (s.at - a.at) / (b.at - a.at));
    }
    s.queue = s.start - quickest;
    const after = (e) => num(e.f.submit_at_us) - s.at;
    // An image converted into the slot was captured just before that, however long it was held then.
    const fits = (e) => (s.inSlot ? after(e) <= us(e, TO_SUBMIT) + SUM_US : after(e) <= SUBMIT_US);
    const frame = (frames.get(s.idx) ?? []).filter((e) => num(e.f.submit_at_us) != null && after(e) >= 0 && fits(e))
      .sort((a, b) => after(a) - after(b))[0];
    if (!frame) return;
    s.total = us(frame, [...TO_SUBMIT, 'event_ms', 'bits_ms']);
    s.notWork = s.total - s.work;
    const ready = s.at + s.queue + s.took;
    const into = num(frame.f.submit_at_us) - us(frame, ['submit_ms']);
    s.encode = num(frame.f.completed_at_us) - (s.inSlot ? Math.max(ready, into) : ready);
  });
  const ms = (key) => spread(timed.map((s) => s[key]).filter((v) => v != null).map((v) => v / 1000));
  return {
    n: timed.length,
    unmatched: timed.filter((s) => s.total == null).length,
    disjoint: lines.filter((e) => e.f.disjoint === 'true').length,
    copyMs: ms('copy'), bltMs: ms('blt'), slotMs: ms('slot'), workMs: ms('work'), waitMs: ms('wait'),
    totalMs: ms('total'), notWorkMs: ms('notWork'), queueMs: ms('queue'), encodeMs: ms('encode'),
  };
}

// A drawn position is looked for among the sends of the last second; both logs' times are cut to
// whole ms, so a send can look up to 1 ms later than the drawing it led to.
const DRAWN_WITHIN_MS = 1000;
const ROUNDING_MS = 1;

// Cursor latency in relative mode (A11), from the read of the pointer that saw it move to the
// browser drawing it, in the window [from, to). `host` and `browser` are parseLog of the host's log
// and of the one the page saves with ?diag. A position is matched to the last time the host sent it
// before it was drawn, by wall-clock time, so both must run on one machine or have synced clocks.
// host: read to sent; network: sent to received; draw: received to the overlay being moved (the
// screen shows it with that frame, about one refresh later). `unmatched` counts drawn positions with
// no send, or whose send was an old reading (cursor_send why=target or retry).
export function cursorLatency(host, browser, from, to) {
  const sends = new Map();
  for (const e of host) {
    if (e.kind !== 'cursor_send') continue;
    const key = `${e.f.x},${e.f.y}`;
    if (!sends.has(key)) sends.set(key, []);
    sends.get(key).push(e);
  }
  const matched = [];
  let unmatched = 0;
  for (const e of cutWindow(browser, from, to)) {
    if (e.kind !== 'cursor_draw') continue;
    let d;
    try { d = JSON.parse(e.rest); } catch { continue; } // a line cut short
    const sent = sends.get(`${d.x},${d.y}`)?.findLast((s) => s.wall <= e.wall + ROUNDING_MS);
    if (!sent || sent.f.why !== 'poll' || e.wall - sent.wall > DRAWN_WITHIN_MS) {
      unmatched++;
      continue;
    }
    const read = num(sent.f.since_poll_ms);
    matched.push({ total: e.wall - sent.wall + read, host: read, network: e.wall - sent.wall - d.recvToDrawMs, draw: d.recvToDrawMs });
  }
  const ms = (key) => spread(matched.map((m) => m[key]));
  return { n: matched.length, unmatched, totalMs: ms('total'), hostMs: ms('host'), networkMs: ms('network'), drawMs: ms('draw') };
}

// The encoder's target below this, kb/s, is a spell of a stream that is hardly one (G-D37).
export const LOW_KBPS = 1000;
// A fall is over when the target is back at this share of what it was, which is its highest in this long, ms,
// before the fall: long, because a target that is still low from the fall before is soon back at that.
const BACK_SHARE = 0.8;
const BEFORE_MS = 60000;

// What the main stream's encoder was asked for over the window [from, to), from the encoder_bitrate lines,
// which every host has. The host leaves out changes too small to matter. Null without any figure.
//   meanKbps, minKbps: the mean over time, and the lowest
//   lowSeconds, lowSpells, longestLowSeconds: below LOW_KBPS; a spell that began before the window or goes
//     on after it counts with its part inside
//   restarts: the bwe_restart lines, one for each restart of the bandwidth estimator; 0 with a host that has none
//   falls: every fall below LOW_KBPS in the window: when (Unix ms), the target before (`fromKbps`), and
//     how long until it was back at BACK_SHARE of that (`backSeconds`, null if it was not in the window; a second
//     dip before that is the same fall). With them the transport's own figures from the once-a-second reports
//     in that time: the lowest estimate, and the longest round trip and highest loss, which say whether
//     the link was at fault.
//   starved: only with `wanted`, see starvedTarget
export function encoderTarget(entries, from, to, wanted = null) {
  const changes = entries.filter((e) => e.kind === 'encoder_bitrate' && num(e.f.kbps) != null && e.wall < to);
  const inside = changes.filter((e) => e.wall >= from);
  // What held when the window began. A host that never changed it says so in its frames only.
  const first = num(changes.findLast((e) => e.wall < from)?.f.kbps ?? inside[0]?.f.from
    ?? cutWindow(entries, from, to).find((e) => e.kind === 'frame' && num(e.f.kbps) != null)?.f.kbps);
  if (first == null) return null;
  const steps = [{ t: from, kbps: first }, ...inside.map((e) => ({ t: e.wall, kbps: num(e.f.kbps) }))];
  const end = (i) => steps[i + 1]?.t ?? to;
  const low = (i) => steps[i]?.kbps < LOW_KBPS;

  const spells = [];
  steps.forEach((s, i) => {
    if (low(i) && low(i - 1)) spells[spells.length - 1] += end(i) - s.t;
    else if (low(i)) spells.push(end(i) - s.t);
  });

  const reports = cutWindow(entries, from, to).filter((e) => e.kind === 'transport_stats');
  // The highest target held in the BEFORE_MS before `t`, the ones from before the window included.
  const held = [...changes.filter((e) => e.wall < from).map((e) => ({ t: e.wall, kbps: num(e.f.kbps) })), ...steps];
  const best = (t) => held.reduce((max, s, i) => (s.t < t && (held[i + 1]?.t ?? to) > t - BEFORE_MS ? Math.max(max, s.kbps) : max), 0);
  const falls = [];
  for (let i = 1; i < steps.length; i++) {
    if (!low(i) || low(i - 1)) continue;
    const { t } = steps[i];
    const before = best(t);
    let back = i + 1;
    while (back < steps.length && steps[back].kbps < BACK_SHARE * before) back++;
    const until = steps[back]?.t ?? to;
    const during = (key) => reports.filter((e) => e.wall >= t && e.wall < until).map((e) => num(e.f[key])).filter((v) => v != null);
    const worst = (key, pick) => { const xs = during(key); return xs.length ? pick(...xs) : null; };
    const bwe = worst('bwe', Math.min);
    falls.push({
      t, fromKbps: before, backSeconds: back < steps.length ? round((until - t) / 1000) : null,
      bweKbps: bwe == null ? null : round(bwe / 1000, 0), rttMs: worst('rtt_ms', Math.max), loss: worst('loss', Math.max),
    });
    i = back - 1;
  }

  return {
    meanKbps: round(steps.reduce((sum, s, i) => sum + s.kbps * (end(i) - s.t), 0) / (to - from), 0),
    minKbps: Math.min(...steps.map((s) => s.kbps)),
    lowSeconds: round(spells.reduce((a, b) => a + b, 0) / 1000),
    lowSpells: spells.length,
    longestLowSeconds: round(Math.max(0, ...spells) / 1000),
    restarts: cutWindow(entries, from, to).filter((e) => e.kind === 'bwe_restart').length,
    falls,
    ...(wanted ? { starved: starvedTarget(steps, wanted, cutWindow(entries, from, to).filter((e) => e.kind === 'frame'), to) } : {}),
  };
}

// How long a target was low while more was wanted and the link had it. A low target does no harm while the
// picture stands still, and is right on a link that carries no more, so neither may count as a collapse.
// `steps` is the target over time ({ t, kbps }); `wanted` says from when on which target counts as low
// ({ t, lowKbps, quarterKbps }, 0 for none does; soak.mjs wantedTargets makes it); `frames` are the host's frame lines.
//   wantedSeconds: how long more than 0 was wanted
//   seconds, spells, longestSeconds: below lowKbps in that time. A spell goes on through a pause in which
//     nothing is wanted, unless the target was up again in it, but the pause does not count
//   quarterSeconds: under quarterKbps in that time, a quarter of what there was: a collapse that stops short
//     of lowKbps
//   usedShare: what the encoder made in those seconds, as a share of what it was allowed. Near 1 it did
//     want more; far below it something else kept the picture small, and the seconds mean nothing
export function starvedTarget(steps, wanted, frames, to) {
  const at = (list, t) => list.findLast((s) => s.t <= t);
  const start = steps[0].t;
  const times = [...new Set([start, ...steps.map((s) => s.t), ...wanted.map((w) => w.t)])].filter((t) => t >= start && t < to).sort((a, b) => a - b);
  const spells = [];
  const starved = [];
  let open = false;
  let wantedMs = 0;
  let quarterMs = 0;
  let allowed = 0;
  times.forEach((t, i) => {
    const ms = (times[i + 1] ?? to) - t;
    const { kbps } = at(steps, t);
    const { lowKbps = 0, quarterKbps = 0 } = at(wanted, t) ?? {};
    if (!(lowKbps > 0)) {
      if (kbps >= LOW_KBPS) open = false;
      return;
    }
    wantedMs += ms;
    if (kbps < quarterKbps) quarterMs += ms;
    if (kbps >= lowKbps) {
      open = false;
      return;
    }
    if (!open) spells.push(0);
    open = true;
    spells[spells.length - 1] += ms;
    starved.push([t, t + ms]);
    allowed += kbps * ms; // bits
  });
  const made = frames.filter((e) => starved.some(([a, b]) => e.wall >= a && e.wall < b)).reduce((sum, e) => sum + 8 * (num(e.f.bytes) ?? 0), 0);
  return {
    wantedSeconds: round(wantedMs / 1000),
    seconds: round(spells.reduce((a, b) => a + b, 0) / 1000),
    spells: spells.length,
    longestSeconds: round(Math.max(0, ...spells) / 1000),
    quarterSeconds: round(quarterMs / 1000),
    usedShare: allowed ? round(made / allowed) : null,
  };
}

// The host-side figures for the window [from, to): what the encoder made, what the transport dropped
// or held back, what the browser asked for, and what the bandwidth estimate did. Kinds and fields:
// crates/capture/src/session.rs (frame), win/pipeline.rs (hold, dxgi, dxgi_lost, capture_resize,
// capture_error, capture_recovered, cap_cmd), win/gputime.rs (gpu_time), crates/host/src/cursor.rs (cursor_send), crates/transport/src/session.rs (late_drop, broken_drop, bwe,
// video_egress, browser_keyframe_request), crates/transport/src/lib.rs (send, transport_stats,
// keyframe_needed, frames_lost, video_queue_drop, send_drop, loop_timer_late), crates/host/src/
// media.rs (media_event, autoscale, bottleneck, encoder_bitrate, media_slow_event). bwe_restart is the
// transport's too, and only in hosts that restart the estimator. `wanted`: see starvedTarget.
export function hostCounters(entries, from, to, wanted = null) {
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
    target: encoderTarget(entries, from, to, wanted),
    // How long each new desktop image was up before capture had it (A7); -1 is one without a time.
    presentToAcquireMs: spread(of('dxgi').map((e) => num(e.f.present_ms)).filter((v) => v != null && v >= 0)),
    // The host's part of the cursor latency (A11); cursorLatency has the rest.
    cursorSendMs: spread(of('cursor_send').filter((e) => e.f.why === 'poll').map((e) => num(e.f.since_poll_ms)).filter((v) => v != null)),
    gpu: gpuTimes(entries, from, to),
    dxgiLost: of('dxgi_lost').length,
    captureErrors: of('capture_error').length,
    captureBreaks: captureBreaks(entries, from, to),
    loopTimerLate: { n: timerLate.length, max: timerLate.length ? Math.max(...timerLate) : null },
    mediaSlowEvents: { n: slowEvents.length, max: slowEvents.length ? Math.max(...slowEvents) : null },
  };
}
