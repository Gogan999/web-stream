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
//
// Delay, jitter, loss and outage apply both ways; the rate limit only from the host to the browser
// (the stream's direction), as a bottleneck with a queue: a packet that would wait longer than
// queueMs behind it is dropped, like a router's buffer filling. recordQueue() tells how long that queue was.
import dgram from 'node:dgram';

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
  // Per direction: when the bottleneck is next free, and the last packet's send time (order kept).
  const lane = { down: { freeAt: 0, last: 0 }, up: { freeAt: 0, last: 0 } };
  return {
    set(p) {
      profile = { ...p };
    },
    decide(dir, size, now) {
      const p = profile;
      if (p.outage || (p.loss && random() < p.loss)) return { drop: 'loss' };
      const l = lane[dir];
      let at = now;
      let queuedMs = 0;
      if (dir === 'down' && p.rateKbps) {
        const start = Math.max(now, l.freeAt);
        if (start - now > (p.queueMs ?? 200)) return { drop: 'queue' };
        l.freeAt = start + (size * 8) / p.rateKbps;
        at = l.freeAt;
        queuedMs = at - now;
      }
      at += (p.delayMs || 0) + (p.jitterMs ? (random() * 2 - 1) * p.jitterMs : 0);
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

export async function startImpairment({ port, host = '127.0.0.1', seed = 1 }) {
  const shaper = createShaper(seed);
  const stats = { down: { sent: 0, lost: 0, queueDrops: 0 }, up: { sent: 0, lost: 0, queueDrops: 0 } };
  const front = dgram.createSocket('udp4');
  await new Promise((r) => front.bind(0, '127.0.0.1', r));
  const clients = new Map(); // browser address -> socket towards the host
  const timers = new Set();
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
    set: (p) => shaper.set(p),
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
      for (const c of clients.values()) c.socket.close();
      front.close();
    },
  };
}
