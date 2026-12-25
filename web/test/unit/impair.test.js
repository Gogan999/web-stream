import test from 'node:test';
import assert from 'node:assert/strict';
import dgram from 'node:dgram';
import { createDrift, createShaper, createSwell, parseCapacity, parseDrift, parseSwell, playCapacity, startImpairment } from '../lib/impair.js';

// An echo server stands in for the host; the proxy sits in front of it.
async function setup(t) {
  const echo = dgram.createSocket('udp4');
  await new Promise((r) => echo.bind(0, '127.0.0.1', r));
  echo.on('message', (m, from) => echo.send(m, from.port, from.address));
  const net = await startImpairment({ port: echo.address().port });
  const client = dgram.createSocket('udp4');
  await new Promise((r) => client.bind(0, '127.0.0.1', r));
  const got = [];
  client.on('message', (m) => got.push({ n: m.readUInt32BE(0), at: performance.now() }));
  t.after(() => { net.close(); echo.close(); client.close(); });
  const send = (n, size = 100) => {
    const b = Buffer.alloc(size);
    b.writeUInt32BE(n);
    client.send(b, net.port, '127.0.0.1');
  };
  return { net, send, got };
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
// Waits until nothing more arrives for a while: loopback UDP is slow on some sandboxes.
async function settle(got) {
  await sleep(500);
  for (let n = -1; n !== got.length;) {
    n = got.length;
    await sleep(1000);
  }
}

test('passes packets through, delayed both ways', async (t) => {
  const { net, send, got } = await setup(t);
  net.set({ delayMs: 30 });
  const start = performance.now();
  send(1);
  await settle(got);
  assert.equal(got.length, 1);
  assert.ok(got[0].at - start >= 55, `round trip ${got[0].at - start} ms`);
});

test('drops about the share asked for, and everything in an outage', () => {
  const sh = createShaper();
  sh.set({ loss: 0.2 });
  let lost = 0;
  for (let i = 0; i < 1000; i++) if (sh.decide('down', 100, i).drop) lost++;
  assert.ok(lost > 160 && lost < 240, `${lost} of 1000`);
  sh.set({ outage: true });
  assert.equal(sh.decide('up', 100, 2000).drop, 'loss');
  sh.set({});
  assert.deepEqual(sh.decide('up', 100, 3000), { at: 3000 });
});

test('a rate limit queues, then drops what would wait too long', () => {
  const sh = createShaper();
  // 1000 B packets at 800 kb/s: 10 ms each; a 100 ms queue holds about 10 of a burst.
  sh.set({ rateKbps: 800, queueMs: 100, delayMs: 5 });
  const out = Array.from({ length: 50 }, () => sh.decide('down', 1000, 0));
  const sent = out.filter((d) => !d.drop);
  assert.equal(sent.length, 11);
  assert.deepEqual(sent.slice(0, 3).map((d) => d.at), [15, 25, 35]);
  assert.ok(out.slice(11).every((d) => d.drop === 'queue'));
  // The rate limit is only towards the browser.
  assert.deepEqual(sh.decide('up', 1000, 0), { at: 5 });
});

test('the bottleneck\'s queue: the wait and the packet\'s own time on the link, without the delay', () => {
  const sh = createShaper();
  sh.set({ rateKbps: 800, queueMs: 100, delayMs: 5 });
  assert.deepEqual([0, 0, 4].map((now) => sh.decide('down', 1000, now).queuedMs), [10, 20, 26]);
  assert.equal(sh.decide('down', 1000, 1000).queuedMs, 10);
  sh.set({ delayMs: 5 });
  assert.equal(sh.decide('down', 1000, 2000).queuedMs, 0);
});

test('the proxy notes its queue only while asked, one figure for each packet sent on', async (t) => {
  const { net, send, got } = await setup(t);
  net.set({ rateKbps: 800, queueMs: 1000 });
  send(1, 1000);
  await settle(got);
  const stop = net.recordQueue();
  send(2, 1000);
  await settle(got);
  const waits = stop();
  send(3, 1000);
  await settle(got);
  assert.equal(got.length, 3);
  assert.deepEqual(waits.map(Math.round), [10]);
});

test('a capacity script: kbps@seconds, in order', () => {
  assert.deepEqual(parseCapacity('2000@20, 8000@50.5,0@60'), [{ atS: 20, rateKbps: 2000 }, { atS: 50.5, rateKbps: 8000 }, { atS: 60, rateKbps: 0 }]);
  for (const bad of ['2000', '2000@', '@5', '-1@5', '2000@-5', '2000@5s', '2000:5']) assert.throws(() => parseCapacity(bad), /not kbps@seconds/, bad);
  assert.throws(() => parseCapacity(' , '), /empty/);
  assert.throws(() => parseCapacity('2000@20,8000@20'), /must go up/);
  assert.throws(() => parseCapacity('2000@20,8000@10'), /must go up/);
});

test('a capacity script changes only the rate, at its times, and stops', (t) => {
  t.mock.timers.enable({ apis: ['setTimeout', 'Date'], now: 1000 });
  const set = [];
  const applied = [];
  const stop = playCapacity({ set: (p) => set.push(p) }, { delayMs: 10, loss: 0.01, rateKbps: 8000 }, parseCapacity('2000@20,8000@50,0@90'), (s) => applied.push(s));
  assert.deepEqual(set, [{ delayMs: 10, loss: 0.01, rateKbps: 8000 }]);
  t.mock.timers.tick(19999);
  assert.equal(set.length, 1);
  t.mock.timers.tick(1);
  assert.deepEqual(set[1], { delayMs: 10, loss: 0.01, rateKbps: 2000 });
  t.mock.timers.tick(30000);
  assert.deepEqual(applied, [{ t: 1000, atS: 0, rateKbps: 8000 }, { t: 21000, atS: 20, rateKbps: 2000 }, { t: 51000, atS: 50, rateKbps: 8000 }]);
  stop();
  t.mock.timers.tick(60000);
  assert.equal(set.length, 3);

  // An entry at 0 replaces the profile's own rate from the start.
  const first = [];
  playCapacity({ set: () => {} }, { rateKbps: 8000 }, parseCapacity('2000@0'), (s) => first.push(s.rateKbps));
  assert.deepEqual(first, [2000]);
});

test('a swell: height/rise/interval, and room for each before the next', () => {
  assert.deepEqual(parseSwell('50/400/12'), { heightMs: 50, riseMs: 400, everyS: 12 });
  for (const bad of ['50/400', '50/400/12/1', '0/400/12', '50/0/12', 'a/b/c', '-5/400/12']) assert.throws(() => parseSwell(bad), /not height\/rise\/interval/, bad);
  assert.throws(() => parseSwell('50/3000/12'), /run into each other/);
});

test('a swell rises and falls in a straight line, and the next ones differ', () => {
  // Every draw 0.5: the interval and the height as given, the rise 1.125 times.
  const even = createSwell({ heightMs: 40, riseMs: 400, everyS: 10 }, () => 0.5);
  assert.deepEqual([0, 10000, 10225, 10450, 10675, 10900, 15000, 20225].map(even), [0, 0, 20, 40, 20, 0, 0, 20]);

  // As the shaper draws them: sampled every ms, each within its bounds, and the same for the same seed.
  const play = (seed) => {
    const sh = createShaper(seed);
    sh.set({ swell: parseSwell('50/400/12') });
    return Array.from({ length: 200000 }, (_, ms) => sh.decide('down', 100, ms).at - ms);
  };
  const delays = play(7);
  // The last one may still be under way when the sampling ends.
  while (delays.at(-1) > 0) delays.pop();
  const swells = [];
  delays.forEach((d, ms) => {
    if (d > 0 && !(delays[ms - 1] > 0)) swells.push({ from: ms, top: 0, topAt: 0 });
    if (d > (swells.at(-1)?.top ?? 0)) Object.assign(swells.at(-1), { top: d, topAt: ms });
    if (d > 0) swells.at(-1).to = ms;
  });
  assert.ok(swells.length >= 13 && swells.length <= 22, `${swells.length} swells in 200 s`);
  const within = (v, low, high, what) => assert.ok(v >= low - 1.5 && v <= high + 1.5, `${what} ${v}`);
  for (const [i, s] of swells.entries()) {
    within(s.top, 30, 70, 'height');
    within(s.topAt - s.from, 250, 650, 'rise');
    within(s.to - s.topAt, 250, 650, 'fall');
    within(s.from - (swells[i - 1]?.from ?? 0), 9000, 15000, 'interval');
  }
  assert.ok(new Set(swells.map((s) => Math.round(s.top))).size > 5, 'heights differ');
  assert.deepEqual(play(7).slice(0, delays.length), delays);
  assert.notDeepEqual(play(8).slice(0, delays.length), delays);
});

test('a swell delays the way to the browser only, drops nothing and keeps the order, up and down', () => {
  const sh = createShaper(3);
  // Higher than it is long, so on the way down a packet would overtake the ones before it.
  sh.set({ rateKbps: 8000, queueMs: 20, swell: { heightMs: 900, riseMs: 200, everyS: 5 } });
  // 1000 B every 2 ms is half of what the link carries.
  const out = Array.from({ length: 10000 }, (_, i) => ({ now: i * 2, ...sh.decide('down', 1000, i * 2) }));
  assert.ok(out.every((d) => !d.drop));
  assert.ok(out.every((d, i) => !i || d.at >= out[i - 1].at));
  assert.ok(Math.max(...out.map((d) => d.at - d.now)) > 500);
  // It is not in the bottleneck's queue.
  assert.ok(out.every((d) => d.queuedMs <= 1.001));
  assert.equal(sh.decide('up', 1000, 30000).at, 30000);
});

test('swells go on through a change of the rate, and don\'t change which packets are lost', () => {
  const swell = parseSwell('50/400/12');
  const run = (change, more) => {
    const sh = createShaper(5);
    sh.set({ loss: 0.1, ...more });
    return Array.from({ length: 30000 }, (_, ms) => {
      if (change && ms === 13000) sh.set({ loss: 0.1, ...more, swell: more.swell && { ...more.swell }, rateKbps: 1e9 });
      const { at, drop } = sh.decide('down', 100, ms);
      return drop ?? Math.round(at - ms);
    });
  };
  const plain = run(false, { swell });
  assert.ok(plain.some((d) => d > 20));
  assert.deepEqual(run(true, { swell }), plain);
  assert.deepEqual(run(false, {}).map((d) => d === 'loss'), plain.map((d) => d === 'loss'));
});

test('the proxy sends packets on in order under a swell', async (t) => {
  const { net, send, got } = await setup(t);
  net.set({ delayMs: 20, swell: { heightMs: 60, riseMs: 100, everyS: 0.5 } });
  // As fast as a video stream sends them: timers of different lengths would then go off out of order.
  await new Promise((done) => {
    const start = performance.now();
    let n = 0;
    const pump = () => {
      const due = Math.min(1500, performance.now() - start);
      while (n < due) send(n++);
      if (n < 1500) setImmediate(pump);
      else done();
    };
    pump();
  });
  await settle(got);
  // Loopback UDP may drop some on a busy machine; what came must be in order.
  assert.ok(got.length > 1000, `${got.length} of 1500 came back`);
  assert.ok(got.every((g, i) => !i || g.n > got[i - 1].n));
});

test('a drift: low/high/every, smooth, within its bounds, and by factors', () => {
  assert.deepEqual(parseDrift('2000/24000/4'), { lowKbps: 2000, highKbps: 24000, everyS: 4 });
  for (const bad of ['2000/24000', '24000/2000/4', '0/2000/4', '2000/24000/0', 'a/b/c']) assert.throws(() => parseDrift(bad), /not low\/high\/every/, bad);

  // From the lowest to the highest in 10 s: halfway it is at their geometric mean.
  const draws = [0, 0.5, 1, 0.5, 1];
  const up = createDrift({ lowKbps: 1000, highKbps: 16000, everyS: 10 }, () => draws.shift());
  assert.deepEqual([0, 5000, 10000, 15000].map((ms) => Math.round(up(ms))), [1000, 4000, 16000, 16000]);

  let n = 1;
  const random = () => (n = (n * 48271) % 2147483647) / 2147483647;
  const at = createDrift(parseDrift('2000/24000/4'), random);
  const rates = Array.from({ length: 20000 }, (_, i) => at(i * 100));
  assert.ok(rates.every((r) => r >= 1999.9 && r <= 24000.1));
  const below = rates.filter((r) => r < Math.sqrt(2000 * 24000)).length / rates.length;
  assert.ok(below > 0.4 && below < 0.6, `${below} of the time under the geometric mean`);
  assert.ok(rates.every((r, i) => !i || Math.abs(Math.log(r / rates[i - 1])) < 0.13), 'no jumps');
});

test('a drifting link: what gets through is what it carries, and its queue empties at the new rate', () => {
  const drift = { lowKbps: 1000, highKbps: 16000, everyS: 2 };
  const sh = createShaper(4);
  sh.set({ queueMs: 5000, drift });
  // 1250 B every 0.5 ms: 20 Mb/s, more than it ever carries. Asked for its rate every ms beside that.
  let carried = 0, sent = 0, last = 0;
  const rates = [];
  for (let i = 0; i < 20000; i++) {
    const now = i / 2;
    const d = sh.decide('down', 1250, now);
    if (!d.drop) {
      assert.ok(d.at >= last && d.queuedMs > 0);
      last = d.at;
      if (d.at <= 10000) sent += 10000;
    }
    if (i % 2 === 0) { rates.push(sh.linkKbps(now)); carried += rates.at(-1); }
  }
  assert.ok(Math.max(...rates) / Math.min(...rates) > 2);
  assert.ok(Math.abs(sent / carried - 1) < 0.02, `${sent} bits went out, the link carried ${carried}`);

  // The same seed and time give the same rates, whatever was sent; without a drift it is the limit.
  const quiet = createShaper(4);
  quiet.set({ queueMs: 5000, drift });
  quiet.decide('down', 100, 0);
  assert.deepEqual(rates.map((_, ms) => quiet.linkKbps(ms)), rates);
  quiet.set({ rateKbps: 3000 });
  assert.equal(quiet.linkKbps(1), 3000);
  quiet.set({});
  assert.equal(quiet.linkKbps(1), 0);
});

test('jitter never reorders', () => {
  const sh = createShaper(7);
  sh.set({ delayMs: 20, jitterMs: 15 });
  const at = Array.from({ length: 200 }, (_, i) => sh.decide('down', 100, i).at);
  assert.deepEqual(at, [...at].sort((a, b) => a - b));
});
