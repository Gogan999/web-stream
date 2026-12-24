import test from 'node:test';
import assert from 'node:assert/strict';
import { StallWatchdog, POLL_MS, watchdogOptions } from '../../js/watchdog.js';

// The receiver's counters.
const v = (bytesReceived, framesReceived, framesDecoded) => ({ bytesReceived, framesReceived, framesDecoded });

// A repeatable random number in [0, 1).
function random(seed) {
  let s = seed;
  return () => {
    s = (Math.imul(s, 1664525) + 1013904223) >>> 0;
    return s / 2 ** 32;
  };
}

// Models a video receiver and polls a watchdog over it as main.js does. Frames of `packets(i)`
// packets are sent at `times`; each packet is lost with chance `loss`, and a lost one is noticed
// when a later packet arrives and resent, `rtt` ms after that (and may be lost again). A frame is
// received when it and all before it are complete, and decoded `decodeMs` later unless
// `decodes(t)` is false. The first packet sent from `breaksAt` on is lost for good: every resend the
// browser asks for (ten, one per `rtt`) fails. Padding of `paddingBytes` arrives every 50 ms, on the
// resend stream. `received` false leaves out the counters old browsers lack. Returns when the
// watchdog asked, the longest time bytes grew from poll to poll with no frame decoded, and when the
// last frame was decoded.
function run({
  times, until, packets = () => 1, spreadMs = 0, loss = 0, rtt = 60, decodeMs = 8, decodes = () => true,
  paddingBytes = 250, received = true, lateMs = 5, seed = 1, hidden = () => false, breaksAt = Infinity, options = {},
}) {
  const rnd = random(seed);
  const sent = [];
  times.forEach((t, i) => {
    const n = packets(i);
    for (let k = 0; k < n; k++) sent.push({ frame: i, at: t + (n > 1 ? (spreadMs * k) / (n - 1) : 0) });
  });
  // When each packet finally arrives; `next` is the first original after it that did arrive.
  const lost = sent.map(() => rnd() < loss);
  let next = Infinity;
  const arrivals = new Array(sent.length);
  const missed = [];
  const nacks = [];
  const resent = [];
  const dead = sent.findIndex((p) => p.at >= breaksAt);
  for (let i = sent.length - 1; i >= 0; i--) {
    if (i === dead) {
      missed.push(next);
      for (let k = 0; k < 10; k++) nacks.push(next + k * rtt);
      arrivals[i] = Infinity;
    } else if (!lost[i]) {
      arrivals[i] = sent[i].at + rnd() * 4;
      next = arrivals[i];
    } else {
      missed.push(next);
      nacks.push(next);
      let at = next + rtt;
      while (rnd() < loss) {
        nacks.push(at);
        at += rtt * 1.5;
      }
      arrivals[i] = at;
      resent.push(at);
    }
  }
  const complete = times.map(() => 0);
  sent.forEach((p, i) => { complete[p.frame] = Math.max(complete[p.frame], arrivals[i]); });
  for (let i = 1; i < complete.length; i++) complete[i] = Math.max(complete[i], complete[i - 1]);
  const decoded = complete.filter((t) => decodes(t)).map((t) => t + decodeMs);
  const count = (sorted, t) => {
    let lo = 0;
    let hi = sorted.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (sorted[mid] <= t) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  };
  const inOrder = (list) => list.filter(Number.isFinite).sort((a, b) => a - b);
  const media = inOrder(arrivals);
  const [missedAt, nackedAt, resentAt] = [missed, nacks, resent].map(inOrder);

  const w = new StallWatchdog(options);
  const asks = [];
  let prev = null;
  let since = null;
  let bareMs = 0;
  const phase = rnd() * POLL_MS;
  for (let t = phase; t < until; t += POLL_MS) {
    const now = t + rnd() * lateMs;
    const padding = Math.floor(now / 50);
    const stats = {
      bytesReceived: count(media, now) * 1000 + padding * paddingBytes,
      framesDecoded: count(decoded, now),
      ...(received ? {
        framesReceived: count(complete, now),
        packetsReceived: count(media, now) + (paddingBytes ? padding : 0),
        retransmittedPacketsReceived: count(resentAt, now) + (paddingBytes ? padding : 0),
        packetsLost: count(missedAt, now),
        nackCount: count(nackedAt, now),
      } : {}),
    };
    if (w.update(stats, now, hidden(now))) asks.push(now);
    if (prev && stats.framesDecoded === prev.framesDecoded && stats.bytesReceived > prev.bytesReceived) {
      since ??= now;
      bareMs = Math.max(bareMs, now - since);
    } else {
      since = null;
    }
    prev = stats;
  }
  return { asks, bareMs, lastDecode: decoded.filter(Number.isFinite).at(-1) };
}

const every = (ms, until, jitter = 0, seed = 7) => {
  const rnd = random(seed);
  return Array.from({ length: Math.floor(until / ms) }, (_, i) => i * ms + rnd() * jitter);
};

const MINUTE = 60_000;

test('a decoding stream never asks', () => {
  for (const loss of [0, 0.03]) {
    for (let seed = 1; seed <= 5; seed++) {
      const { asks } = run({ times: every(1000 / 60, MINUTE), until: MINUTE, packets: () => 12, spreadMs: 5, loss, seed });
      assert.deepEqual(asks, [], `loss ${loss} seed ${seed}`);
    }
  }
});

test('a still desktop at one frame a second never asks, though padding keeps arriving', () => {
  for (const received of [true, false]) {
    for (let seed = 1; seed <= 20; seed++) {
      const { asks } = run({ times: every(1000, 10 * MINUTE, 150, seed), until: 10 * MINUTE, received, seed });
      assert.deepEqual(asks, [], `framesReceived ${received} seed ${seed}`);
    }
  }
});

test('a still desktop whose repeats lose packets never asks', () => {
  // A lost repeat, or the last packet of one, is only missed when the next one comes. (Two lost in
  // a row whose resend is lost too can still reach the limit: 6 times in 60 modelled hours, against
  // 24 for the 2 s limit and 1 s poll before this, and thousands for 1 s on bytes alone.)
  let bare = 0;
  for (const packets of [1, 6]) {
    for (let seed = 1; seed <= 20; seed++) {
      const r = run({
        times: every(1000, 10 * MINUTE, 150, seed), until: 10 * MINUTE, packets: () => packets, loss: 0.03, rtt: 200, seed,
      });
      assert.deepEqual(r.asks, [], `${packets} packets, seed ${seed}`);
      bare = Math.max(bare, r.bareMs);
    }
  }
  // What a one-second limit on bytes alone would have asked for, more than once over.
  assert.ok(bare >= 2000, `${bare} ms of bytes without a frame`);
});

test('the backoff from motion to a still desktop never asks', () => {
  const times = every(1000 / 60, 5000);
  for (let gap = 100, t = 5000; t < MINUTE; gap = Math.min(1000, gap * 1.3)) times.push(t += gap);
  for (let seed = 1; seed <= 20; seed++) {
    assert.deepEqual(run({ times, until: MINUTE, loss: 0.03, seed }).asks, [], `seed ${seed}`);
  }
});

test('frames that arrive but stop decoding are noticed within two seconds', () => {
  for (const fps of [60, 30, 10, 5]) {
    for (let seed = 1; seed <= 50; seed++) {
      const { asks } = run({ times: every(1000 / fps, 12_000), until: 12_000, decodes: (t) => t < 5000, seed });
      const lastDecode = 5000 - 1000 / fps;
      assert.ok(asks[0] >= 5000 + 750 && asks[0] - lastDecode <= 2000, `${fps} fps seed ${seed}: ${asks[0]}`);
      // It keeps asking, no more often than the host's count of asks expects.
      assert.ok(asks.length >= 3);
      for (let i = 1; i < asks.length; i++) assert.ok(asks[i] - asks[i - 1] >= 2000 - 1);
    }
  }
});

test('a still desktop that stops decoding is noticed within two seconds of the first frame that should show', () => {
  for (const paddingBytes of [250, 0]) {
    for (let seed = 1; seed <= 20; seed++) {
      const { asks } = run({ times: every(1000, 20_000), until: 20_000, decodes: (t) => t < 4500, paddingBytes, seed });
      assert.ok(asks[0] >= 6000 && asks[0] <= 7000, `padding ${paddingBytes} seed ${seed}: ${asks[0]}`);
    }
  }
});

test('a stream broken by loss is noticed within two seconds of its last frame', () => {
  for (const fps of [60, 30, 10, 5]) {
    for (const loss of [0, 0.03]) {
      for (const rtt of [60, 200]) {
        for (let seed = 1; seed <= 20; seed++) {
          const { asks, lastDecode } = run({
            times: every(1000 / fps, 12_000), until: 12_000, packets: () => 12, spreadMs: 5, loss, rtt, breaksAt: 5000, seed,
          });
          const took = asks[0] - lastDecode;
          assert.ok(took >= 1200 && took <= 2000, `${fps} fps loss ${loss} rtt ${rtt} seed ${seed}: ${took}`);
        }
      }
    }
  }
});

test('a still desktop broken by loss is noticed within two seconds of the packet that shows it', () => {
  // With one packet a frame only the next repeat, a second later, shows that one is missing.
  for (const [packets, shownAt] of [[6, 5000], [1, 6000]]) {
    for (const paddingBytes of [250, 0]) {
      for (let seed = 1; seed <= 20; seed++) {
        const { asks } = run({
          times: every(1000, 20_000), until: 20_000, packets: () => packets, spreadMs: 5, breaksAt: 5000, paddingBytes, seed,
        });
        const took = asks[0] - shownAt;
        assert.ok(took >= 1200 && took <= 2000, `${packets} packets padding ${paddingBytes} seed ${seed}: ${took}`);
      }
    }
  }
});

test('the first picture, alone during the host\'s 500 ms hold, never asks at 3% loss', () => {
  // It may take most of the hold to cross the link, or seconds on a very slow one.
  for (const spreadMs of [300, 2500]) {
    const times = [500, ...every(1000 / 60, 4000).map((t) => t + 500 + Math.max(500, spreadMs))];
    for (let seed = 1; seed <= 20; seed++) {
      const { asks } = run({ times, until: 6000, packets: (i) => (i === 0 ? 60 : 1), spreadMs, loss: 0.03, rtt: 200, seed });
      assert.deepEqual(asks, [], `${spreadMs} ms seed ${seed}`);
    }
  }
});

test('a keyframe that takes a second to cross a link with 3% loss is not asked for again', () => {
  const times = [...every(1000 / 60, 3000), 3000, ...every(1000 / 60, 3000).map((t) => t + 4000)];
  for (let seed = 1; seed <= 20; seed++) {
    const { asks } = run({ times, until: 6500, packets: (i) => (times[i] === 3000 ? 600 : 1), spreadMs: 900, loss: 0.03, seed });
    assert.deepEqual(asks, [], `seed ${seed}`);
  }
});

test('a loss from before an outage does not ask as soon as the link is back', () => {
  const w = new StallWatchdog();
  const stats = (bytesReceived, packetsLost) => ({ ...v(bytesReceived, 40, 40), packetsLost });
  assert.equal(w.update(stats(1000, 0), 0), false);
  assert.equal(w.update(stats(2000, 1), 250), false);
  for (let t = 500; t < 5000; t += POLL_MS) assert.equal(w.update(stats(2000, 1), t), false, `${t}`);
  assert.equal(w.update(stats(3000, 1), 5000), false);
  assert.equal(w.update(stats(4000, 2), 5250), false);
});

test('the switch in the page address goes back to waiting for the slow limit', () => {
  assert.deepEqual(watchdogOptions(new URLSearchParams('')), { broken: true });
  assert.deepEqual(watchdogOptions(new URLSearchParams('WS_G50_WATCHDOG=new')), { broken: true });
  const options = watchdogOptions(new URLSearchParams('WS_G50_WATCHDOG=Old'));
  assert.deepEqual(options, { broken: false });
  const { asks, lastDecode } = run({
    times: every(1000 / 60, 12_000), until: 12_000, packets: () => 12, spreadMs: 5, breaksAt: 5000, options,
  });
  assert.ok(asks[0] - lastDecode >= 3500, `${asks[0] - lastDecode}`);
});

test('bytes that never make a frame ask after the slow limit only when nothing is known to be missing', () => {
  const w = new StallWatchdog();
  const asks = [];
  for (let t = 0; t <= 8000; t += POLL_MS) if (w.update(v(t + 1, 40, 40), t)) asks.push(t);
  assert.deepEqual(asks, [3750, 5750, 7750]);
});

test('a large keyframe crossing a slow link is not asked for again', () => {
  // 2.5 s of packets for one frame, after normal video.
  const times = [...every(1000 / 60, 3000), 3000, ...every(1000 / 60, 3000).map((t) => t + 5600)];
  for (let seed = 1; seed <= 20; seed++) {
    const { asks } = run({ times, until: 8000, packets: (i) => (times[i] === 3000 ? 600 : 1), spreadMs: 2500, seed });
    assert.deepEqual(asks, [], `seed ${seed}`);
  }
});

test('a stream that recovers stops asking and starts over later', () => {
  const w = new StallWatchdog();
  const asks = [];
  const step = (t, decoded) => { if (w.update(v(t * 10, t, decoded), t)) asks.push(t); };
  for (let t = 0; t <= 1500; t += POLL_MS) step(t, 0);
  assert.deepEqual(asks, [1250]);
  step(1750, 30);
  for (let t = 2000; t <= 3250; t += POLL_MS) step(t, 30);
  assert.deepEqual(asks, [1250, 3000]);
});

test('no packets at all is not a stall, and an outage starts the count over', () => {
  const w = new StallWatchdog();
  for (let t = 0; t < 10_000; t += POLL_MS) assert.equal(w.update(v(0, 0, 0), t), false);
  // A frame cut short by an outage of 5 s, and the first packets after it.
  assert.equal(w.update(v(100, 0, 0), 10_000), false);
  for (let t = 10_250; t < 15_000; t += POLL_MS) assert.equal(w.update(v(100, 0, 0), t), false);
  assert.equal(w.update(v(200, 1, 0), 15_000), false);
  assert.equal(w.update(v(300, 2, 0), 15_250), false);
});

test('a missing report and a new connection start over', () => {
  const w = new StallWatchdog();
  for (const restart of [(t) => w.update(null, t), (t) => w.update(v(1, 0, 0), t)]) {
    w.reset();
    for (let t = 0; t <= 1000; t += POLL_MS) assert.equal(w.update(v(1000 + t, t, 0), t), false);
    restart(1250);
    for (let t = 1500; t <= 2250; t += POLL_MS) assert.equal(w.update(v(1000 + t, t, 0), t), false);
  }
});

test('a hidden tab never asks and starts over when shown', () => {
  const stalled = { times: every(1000 / 60, 20_000), until: 20_000, decodes: () => false };
  assert.deepEqual(run({ ...stalled, hidden: () => true }).asks, []);
  const { asks } = run({ ...stalled, hidden: (t) => t < 10_000 });
  assert.ok(asks[0] >= 11_000 && asks[0] <= 12_000, `${asks[0]}`);
});

test('polls held up by a busy page do not make a still desktop a stall', () => {
  for (let seed = 1; seed <= 20; seed++) {
    const { asks } = run({ times: every(1000, 5 * MINUTE, 150, seed), until: 5 * MINUTE, lateMs: 240, seed });
    assert.deepEqual(asks, [], `seed ${seed}`);
  }
});
