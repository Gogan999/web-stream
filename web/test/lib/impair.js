// A UDP proxy between the browser and the host's media port that delays, jitters, drops and
// rate-limits packets, for testing the stream on a bad network without root or tc netem: works
// on any machine Node runs on, the same way every time (seeded). probe.js points the browser at
// it by rewriting the host's candidates.
//
//   const net = await startImpairment({ port: hostMediaPort });
//   net.set({ delayMs: 20, jitterMs: 5, loss: 0.02, rateKbps: 4000, queueMs: 200 });
//   net.set({ outage: true });   // every packet dropped, both ways
//   net.set({});                 // a clean link again
//   const stop = playCapacity(net, { delayMs: 20 }, parseCapacity('2000@20,8000@50'));
//   net.set({ delayMs: 20, swell: parseSwell('50/400/12') });   // the delay rises and falls again
//   net.set({ delayMs: 20, queueMs: 2000, drift: parseDrift('2000/24000/4') });   // a rate that wanders
//
// Delay, jitter, loss and outage apply both ways; the rate limit only from the host to the browser
// (the stream's direction), as a bottleneck with a queue: a packet that would wait longer than
// queueMs behind it is dropped, like a router's buffer filling. recordQueue() tells how long that queue was.
// A swell is towards the browser only too, but it comes after the bottleneck: it delays and never drops.
// A drift takes the place of the rate limit. Under both, and with exact: true, packets go out within a
// fraction of a ms of when they are due and strictly in order, which keeps a core busy; otherwise by timers,
// which are up to 16 ms late on Windows.
import dgram from 'node:dgram';

// Delay swells, as a mobile link has them without losing any of its rate: "height/rise/interval" in
// ms, ms and s. "50/400/12" -> { heightMs: 50, riseMs: 400, everyS: 12 }; createSwell plays them.
export function parseSwell(s) {
  const m = /^(\d+(?:\.\d+)?)\/(\d+(?:\.\d+)?)\/(\d+(?:\.\d+)?)$/.exec(s.trim());
  const [heightMs, riseMs, everyS] = (m ?? []).slice(1).map(Number);
  if (!(heightMs > 0 && riseMs > 0 && everyS > 0)) throw new Error(`swell: "${s}" is not height/rise/interval (ms/ms/s)`);
  // The slowest one, up and down, in the shortest interval.
  if (2 * 1.625 * riseMs >= 0.75 * everyS * 1000) throw new Error(`swell: with a rise of ${riseMs} ms every ${everyS} s they would run into each other`);
  return { heightMs, riseMs, everyS };
}

// The extra delay (ms) at each moment (ms since the start) of such swells, asked in order of time. Each
// is a straight rise and an equal fall. No two are alike: the height is 0.6 to 1.4 times the one given,
// the rise 0.625 to 1.625 times, and the time from one start to the next (or to the first) 0.75 to 1.25
// times, all from `random`, so a seed gives the same ones each time.
export function createSwell({ heightMs, riseMs, everyS }, random) {
  const after = (from) => ({
    at: from + everyS * 1000 * (0.75 + 0.5 * random()),
    height: heightMs * (0.6 + 0.8 * random()),
    rise: riseMs * (0.625 + random()),
  });
  let s = after(0);
  return (ms) => {
    while (ms >= s.at + 2 * s.rise) s = after(s.at);
    return ms <= s.at ? 0 : s.height * (1 - Math.abs(ms - s.at - s.rise) / s.rise);
  };
}

// A rate that wanders, as a phone's does while it moves: "low/high/every" in kb/s, kb/s and s.
// "2000/24000/4" -> { lowKbps: 2000, highKbps: 24000, everyS: 4 }; createDrift plays it.
export function parseDrift(s) {
  const m = /^(\d+(?:\.\d+)?)\/(\d+(?:\.\d+)?)\/(\d+(?:\.\d+)?)$/.exec(s.trim());
  const [lowKbps, highKbps, everyS] = (m ?? []).slice(1).map(Number);
  if (!(lowKbps > 0 && highKbps > lowKbps && everyS > 0)) throw new Error(`drift: "${s}" is not low/high/every (kb/s, kb/s, s), low first`);
  return { lowKbps, highKbps, everyS };
}

// The rate (kb/s) at each moment (ms since the start) of such a drift, asked in order of time. It goes
// smoothly from one rate to the next, 0.5 to 1.5 times `everyS` later. The rates are drawn evenly over the
// logarithm, so half of them are under the geometric mean: a mobile link's rate changes by factors.
export function createDrift({ lowKbps, highKbps, everyS }, random) {
  const [low, high] = [Math.log(lowKbps), Math.log(highKbps)];
  const draw = () => low + (high - low) * random();
  let from = { at: 0, log: draw() };
  let to = { at: everyS * 1000 * (0.5 + random()), log: draw() };
  return (ms) => {
    while (ms >= to.at) [from, to] = [to, { at: to.at + everyS * 1000 * (0.5 + random()), log: draw() }];
    const share = Math.max(0, ms - from.at) / (to.at - from.at);
    return Math.exp(from.log + (to.log - from.log) * share);
  };
}

// A link whose capacity changes on a script, "kbps@seconds,...": from that many seconds after the
// script starts, the link carries that much (0 is unlimited), until the next entry.
// "2000@20,8000@50" -> [{ atS: 20, rateKbps: 2000 }, { atS: 50, rateKbps: 8000 }].
export function parseCapacity(s) {
  const steps = s.split(',').map((p) => p.trim()).filter(Boolean).map((p) => {
    const m = /^(\d+(?:\.\d+)?)@(\d+(?:\.\d+)?)$/.exec(p);
    if (!m) throw new Error(`capacity: "${p}" is not kbps@seconds`);
    return { atS: Number(m[2]), rateKbps: Number(m[1]) };
  });
  if (!steps.length) throw new Error('capacity: the list is empty');
  if (steps.some((step, i) => i > 0 && step.atS <= steps[i - 1].atS)) throw new Error(`capacity: the times in "${s}" must go up`);
  return steps;
}

// Plays such a script on `net` (startImpairment's), over `profile`: only its rate changes, and that
// rate holds until the first entry. `onStep` gets each rate as it is applied, the profile's own
// included, as { t (Unix ms), atS, rateKbps }, so what follows can be measured from when the link
// really changed. Returns a function that stops the script.
export function playCapacity(net, profile, steps, onStep = () => {}) {
  const apply = ({ atS, rateKbps }) => {
    net.set({ ...profile, rateKbps });
    onStep({ t: Date.now(), atS, rateKbps });
  };
  if (steps[0]?.atS !== 0) apply({ atS: 0, rateKbps: profile.rateKbps ?? 0 });
  const timers = [];
  for (const step of steps) {
    if (step.atS === 0) apply(step);
    else timers.push(setTimeout(apply, step.atS * 1000, step));
  }
  return () => timers.forEach(clearTimeout);
}

function rng(seed) {
  return () => {
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

// The impairment itself, without sockets: when (or whether) a packet of `size` bytes arriving at
// `now` (ms) going `dir` ('down' to the browser, 'up' to the host) leaves.
// Returns { at } or { drop: 'loss' | 'queue' }; to the browser also `queuedMs`, what the bottleneck took:
// the wait behind the packets before it and its own time on the link, 0 without a rate limit.
export function createShaper(seed = 1) {
  const random = rng(seed);
  let profile = {};
  // Swells and drift have random numbers of their own, so the packets lost are the same with and without them.
  let swell = null;
  let drift = null;
  // Per direction: when the bottleneck is next free, and the last packet's send time (order kept).
  const lane = { down: { freeAt: 0, last: 0 }, up: { freeAt: 0, last: 0 } };
  // They go on through a change of something else, such as a step of playCapacity.
  const goOn = (was, options, start) => {
    const key = options ? JSON.stringify(options) : null;
    return key === (was?.key ?? null) ? was : key && { key, at: start(), from: null };
  };
  // When `size` bytes that begin to go out at `start` are out, on a link whose rate drifts. A queue that was
  // filled at a low rate so empties at the higher one that follows, as a real one does. The rate counts as
  // steady for a ms at a time.
  const driftedOut = (start, size) => {
    let bits = size * 8;
    for (let t = start; ; t++) {
      const kbps = drift.at(t - drift.from);
      if (bits <= kbps) return t + bits / kbps;
      bits -= kbps;
    }
  };
  return {
    set(p) {
      swell = goOn(swell, p.swell, () => createSwell(p.swell, rng(seed ^ 0x5357454c)));
      const wander = () => createDrift(p.drift, rng(seed ^ 0x44524946));
      drift = goOn(drift, p.drift, wander);
      // The queue has asked for rates ahead of now, and a drift can't be asked backwards.
      if (drift) drift.seen ??= wander();
      profile = { ...p };
    },
    // What the link to the browser carries at `now`, kb/s; 0 is unlimited.
    linkKbps: (now) => (drift ? drift.seen(now - (drift.from ?? now)) : profile.rateKbps || 0),
    decide(dir, size, now) {
      const p = profile;
      if (p.outage || (p.loss && random() < p.loss)) return { drop: 'loss' };
      const l = lane[dir];
      let at = now;
      let queuedMs = 0;
      if (dir === 'down' && (p.rateKbps || drift)) {
        const start = Math.max(now, l.freeAt);
        if (start - now > (p.queueMs ?? 200)) return { drop: 'queue' };
        if (drift) drift.from ??= now;
        l.freeAt = drift ? driftedOut(start, size) : start + (size * 8) / p.rateKbps;
        at = l.freeAt;
        queuedMs = at - now;
      }
      at += (p.delayMs || 0) + (p.jitterMs ? (random() * 2 - 1) * p.jitterMs : 0);
      if (dir === 'down' && swell) at += swell.at(now - (swell.from ??= now));
      at = Math.max(at, l.last);
      l.last = at;
      return dir === 'down' ? { at, queuedMs } : { at };
    },
  };
}

// A link rate that changes: `60000/68:8000/98:60000` is 60 Mb/s, 8 from second 68 and 60 again from
// second 98. 0 is no limit. As [[second, kb/s], ...].
export function parseRate(text) {
  const steps = text.split('/').map((step, i) => {
    const [at, kbps] = i ? step.split(':').map(Number) : [0, Number(step)];
    return [at, kbps];
  });
  if (steps.some(([at, kbps], i) => !(kbps >= 0) || (i && !(at > steps[i - 1][0])))) throw new Error(`no such rate: ${text}`);
  return steps;
}

export const rateAt = (steps, second) => steps.findLast(([at]) => at <= second)?.[1] ?? steps[0][1];

// Sends each packet when it is due, in order. A timer is up to 16 ms late on Windows, as much as the
// jitter it is to make, so while anything waits this spins between the relay's other events, and keeps
// a core busy with it.
export function sendWhenDue() {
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
    get empty() { return !waiting.length; },
    close() { closed = true; },
  };
}

export async function startImpairment({ port, host = '127.0.0.1', seed = 1 }) {
  const shaper = createShaper(seed);
  const stats = { down: { sent: 0, lost: 0, queueDrops: 0 }, up: { sent: 0, lost: 0, queueDrops: 0 } };
  const front = dgram.createSocket('udp4');
  await new Promise((r) => front.bind(0, '127.0.0.1', r));
  const clients = new Map(); // browser address -> socket towards the host
  const timers = new Set();
  // Under a swell or a drift the wait changes from packet to packet, and timers of different lengths can go
  // off in the wrong order, so the packets then go through these instead.
  let exact = false;
  const lanes = { down: sendWhenDue(), up: sendWhenDue() };
  let queued = null; // what recordQueue() notes, while it does

  function forward(dir, msg, send) {
    const st = stats[dir];
    const now = performance.now();
    const d = shaper.decide(dir, msg.length, now);
    if (d.drop) {
      st[d.drop === 'queue' ? 'queueDrops' : 'lost']++;
      return;
    }
    st.sent++;
    if (dir === 'down') queued?.push(d.queuedMs);
    if (exact || !lanes[dir].empty) return lanes[dir].push(d.at, () => send(msg));
    const wait = d.at - now;
    if (wait <= 0.5) return send(msg);
    const t = setTimeout(() => {
      timers.delete(t);
      send(msg);
    }, wait);
    timers.add(t);
  }

  front.on('message', (msg, from) => {
    const key = `${from.address}:${from.port}`;
    let back = clients.get(key);
    if (!back) {
      const socket = dgram.createSocket('udp4');
      back = { socket, ready: false, pending: [] };
      clients.set(key, back);
      socket.on('message', (m) => forward('down', m, (x) => front.send(x, from.port, from.address)));
      socket.on('error', () => {});
      socket.bind(0, '127.0.0.1', () => {
        back.ready = true;
        for (const m of back.pending.splice(0)) socket.send(m, port, host);
      });
    }
    const b = back;
    forward('up', msg, (x) => (b.ready ? b.socket.send(x, port, host) : b.pending.push(x)));
  });
  front.on('error', () => {});

  return {
    port: front.address().port,
    set(p) {
      exact = !!(p.exact || p.swell || p.drift);
      shaper.set(p);
    },
    // What the link to the browser carries at this moment, kb/s; 0 is unlimited.
    linkKbps: () => shaper.linkKbps(performance.now()),
    stats: () => structuredClone(stats),
    // Notes from now on the queuedMs of each packet sent on to the browser. Returns a function that stops
    // and gives them. A packet the full queue dropped is only in stats().
    recordQueue() {
      const record = queued = [];
      return () => {
        queued = null;
        return record;
      };
    },
    close() {
      for (const t of timers) clearTimeout(t);
      lanes.down.close();
      lanes.up.close();
      for (const c of clients.values()) c.socket.close();
      front.close();
    },
  };
}
