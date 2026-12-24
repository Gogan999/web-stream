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

// The host forgets a packet as soon as it sends another one this much later (`max_resend_age` in
// crates/transport, and str0m, which looks only when it sends).
const RESEND_AGE_MS = 250;

// Models a video receiver and polls a watchdog over it as main.js does. Frames of `packets(i)`
// packets are sent at `times`, on the clock of their arrival; each packet is lost with chance
// `loss`. A lost one is noticed when a later packet arrives and asked for then and every `rtt` after,
// ten times at most. A resend comes `rtt` after its request and may be lost again, and there is none
// once the host has forgotten the packet: it is gone for good. A frame is received when it and all
// before it are complete, and decoded `decodeMs` later unless `decodes(t)` is false. When the
// watchdog asks, the first frame the host can still make a keyframe of needs none of those before
// it, and once it is complete their packets are no longer asked for. The first packet sent from
// `breaksAt` on is gone for good. Padding of `paddingBytes` arrives every 50 ms, on the resend
// stream; that it can repeat a lost packet, and that the browser asks for keyframes too, is left
// out. `received` false leaves out the counters old browsers lack.
//
// Returns when the watchdog asked (`asks`), which of those began a stall with no packet known to be
// gone for good (`needless`), and for each stall that followed a decoded frame the time from that
// frame to the first ask (`waits`); also the longest time bytes grew from poll to poll with no frame
// decoded and nothing known to be gone (`bareMs`).
function run({
  times, until, packets = () => 1, spreadMs = 0, loss = 0, rtt = 60, decodeMs = 8, decodes = () => true,
  paddingBytes = 250, received = true, lateMs = 5, seed = 1, hidden = () => false, breaksAt = Infinity, options = {},
}) {
  const rnd = random(seed);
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
  const sent = [];
  times.forEach((t, i) => {
    const n = packets(i);
    for (let k = 0; k < n; k++) sent.push({ frame: i, at: t + (n > 1 ? (spreadMs * k) / (n - 1) : 0) });
  });
  const sentAt = sent.map((p) => p.at);
  // When each packet finally arrives; `next` is the first original after it that did arrive.
  const lost = sent.map(() => rnd() < loss);
  let next = Infinity;
  const arrivals = new Array(sent.length).fill(Infinity);
  const missed = [];
  const nacks = [];
  const resent = [];
  const gone = [];
  const dead = sent.findIndex((p) => p.at >= breaksAt);
  for (let i = sent.length - 1; i >= 0; i--) {
    if (i !== dead && !lost[i]) {
      arrivals[i] = sent[i].at + rnd() * 4;
      next = arrivals[i];
      continue;
    }
    missed.push(next);
    const forgottenAt = i === dead ? 0 : sentAt[count(sentAt, sent[i].at + RESEND_AGE_MS)] ?? Infinity;
    for (let k = 0; k < 10 && arrivals[i] === Infinity; k++) {
      const nackAt = next + k * rtt;
      nacks.push({ frame: sent[i].frame, at: nackAt });
      if (nackAt + rtt < forgottenAt && rnd() >= loss) arrivals[i] = nackAt + rtt;
    }
    if (arrivals[i] < Infinity) resent.push(arrivals[i]);
    else gone.push({ frame: sent[i].frame, shownAt: next });
  }
  const own = times.map(() => 0);
  sent.forEach((p, i) => { own[p.frame] = Math.max(own[p.frame], arrivals[i]); });
  const complete = times.map(() => Infinity);
  const inOrder = (list) => list.filter(Number.isFinite).sort((a, b) => a - b);
  const media = inOrder(arrivals);
  const [missedAt, resentAt] = [missed, resent].map(inOrder);
  // Frames from `keyframe` on don't need those before it.
  let keyframe = 0;
  let whole;
  let decoded;
  let nackedAt;
  const startFrom = (frame) => {
    keyframe = frame;
    let at = 0;
    for (let i = frame; i < own.length; i++) complete[i] = at = Math.max(at, own[i]);
    // One still incomplete when the keyframe is there is given up.
    for (let i = 0; i < frame; i++) if (complete[i] > complete[frame]) complete[i] = Infinity;
    whole = inOrder(complete);
    decoded = whole.filter((t) => decodes(t)).map((t) => t + decodeMs);
    nackedAt = inOrder(nacks.filter((n) => n.frame >= frame || n.at <= complete[frame]).map((n) => n.at));
  };
  startFrom(0);

  const w = new StallWatchdog(options);
  const asks = [];
  const needless = [];
  const waits = [];
  let decodedAtAsk = null;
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
        framesReceived: count(whole, now),
        packetsReceived: count(media, now) + (paddingBytes ? padding : 0),
        retransmittedPacketsReceived: count(resentAt, now) + (paddingBytes ? padding : 0),
        packetsLost: count(missedAt, now),
        nackCount: count(nackedAt, now),
      } : {}),
    };
    const broken = gone.some((g) => g.frame >= keyframe && g.shownAt <= now);
    if (w.update(stats, now, hidden(now))) {
      asks.push(now);
      if (stats.framesDecoded !== decodedAtAsk) {
        if (!broken) needless.push(now);
        if (stats.framesDecoded) waits.push(now - decoded[stats.framesDecoded - 1]);
      }
      decodedAtAsk = stats.framesDecoded;
      const answer = times.findIndex((at) => at >= now + rtt);
      if (answer >= 0) startFrom(answer);
    }
    if (!broken && prev && stats.framesDecoded === prev.framesDecoded && stats.bytesReceived > prev.bytesReceived) {
      since ??= now;
      bareMs = Math.max(bareMs, now - since);
    } else {
      since = null;
    }
    prev = stats;
  }
  return { asks, needless, waits, bareMs };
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

test('a packet lost twice in a row on a long round trip is asked about, and only that', () => {
  // The second request reaches the host 400 ms after the packet was sent, when it is forgotten.
  for (let seed = 1; seed <= 5; seed++) {
    const { asks, needless, waits } = run({
      times: every(1000 / 60, MINUTE), until: MINUTE, packets: () => 12, spreadMs: 5, loss: 0.03, rtt: 200, seed,
    });
    assert.ok(asks.length >= 10, `seed ${seed}: ${asks.length}`);
    assert.deepEqual(needless, [], `seed ${seed}`);
    // Each is a stall of its own, over a second after a frame, so the host hears of frames decoded
    // between any two and doesn't restart its video (`Stalls` in crates/host/src/media.rs).
    assert.equal(waits.length, asks.length, `seed ${seed}`);
    assert.ok(Math.min(...waits) >= 1200 && Math.max(...waits) <= 2000, `seed ${seed}: ${waits}`);
  }
});

test('a still desktop whose repeats lose packets asks only about those no resend can bring', () => {
  // A lost repeat, or the last packet of one, is only missed when the next one comes, and the host
  // has forgotten it by then. A packet lost before that one is resent until the next repeat.
  let bare = 0;
  for (const packets of [1, 6]) {
    let asked = 0;
    for (let seed = 1; seed <= 20; seed++) {
      const r = run({
        times: every(1000, 10 * MINUTE, 150, seed), until: 10 * MINUTE, packets: () => packets, loss: 0.03, rtt: 200, seed,
      });
      assert.deepEqual(r.needless, [], `${packets} packets, seed ${seed}`);
      asked += r.asks.length;
      bare = Math.max(bare, r.bareMs);
    }
    // 3% of 12,000 repeats, less those lost while the keyframe for another was on its way.
    assert.ok(asked >= 250 && asked <= 400, `${packets} packets: ${asked}`);
  }
  // What a one-second limit on bytes alone would have asked for before anything was known missing.
  assert.ok(bare >= 2000, `${bare} ms of bytes without a frame`);
});

test('the backoff from motion to a still desktop asks only about packets no resend can bring', () => {
  const times = every(1000 / 60, 5000);
  for (let gap = 100, t = 5000; t < MINUTE; gap = Math.min(1000, gap * 1.3)) times.push(t += gap);
  for (let seed = 1; seed <= 20; seed++) {
    assert.deepEqual(run({ times, until: MINUTE, seed }).asks, [], `seed ${seed}`);
    assert.deepEqual(run({ times, until: MINUTE, loss: 0.03, seed }).needless, [], `loss, seed ${seed}`);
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
          const { asks, needless, waits } = run({
            times: every(1000 / fps, 12_000), until: 12_000, packets: () => 12, spreadMs: 5, loss, rtt, breaksAt: 5000, seed,
          });
          const what = `${fps} fps loss ${loss} rtt ${rtt} seed ${seed}: ${waits}`;
          assert.ok(waits.length > 0 && Math.min(...waits) >= 1200 && Math.max(...waits) <= 2000, what);
          assert.deepEqual(needless, [], what);
          if (!loss) assert.equal(asks.length, 1, what);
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

test('the first picture, alone during the host\'s 500 ms hold, is asked for again only if it can\'t complete', () => {
  // It may take most of the hold to cross the link, or seconds on a very slow one.
  for (const spreadMs of [300, 2500]) {
    const times = [500, ...every(1000 / 60, 4000).map((t) => t + 500 + Math.max(500, spreadMs))];
    for (let seed = 1; seed <= 20; seed++) {
      const first = { times, until: 6000, packets: (i) => (i === 0 ? 60 : 1), spreadMs, rtt: 200, seed };
      assert.deepEqual(run(first).asks, [], `${spreadMs} ms seed ${seed}`);
      assert.deepEqual(run({ ...first, loss: 0.03 }).needless, [], `${spreadMs} ms, loss, seed ${seed}`);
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

test('an outage that begins right after a decoded frame does not ask as soon as the link is back', () => {
  const w = new StallWatchdog();
  const stats = (bytesReceived, decoded, nackCount) => ({ ...v(bytesReceived, decoded, decoded), nackCount });
  assert.equal(w.update(stats(1000, 39, 0), 0), false);
  // A gap was noticed along with the last frame, and the browser repeats its request in the silence.
  assert.equal(w.update(stats(2000, 40, 1), 250), false);
  for (let t = 500, n = 2; t < 5000; t += POLL_MS, n++) assert.equal(w.update(stats(2000, 40, n), t), false, `${t}`);
  assert.equal(w.update(stats(3000, 40, 20), 5000), false);
  // What is still missing with the link back is timed from then.
  const asks = [];
  for (let t = 5250; t <= 6500; t += POLL_MS) if (w.update(stats(t, 40, 20), t)) asks.push(t);
  assert.deepEqual(asks, [6250]);
});

test('the switch in the page address goes back to waiting for the slow limit', () => {
  assert.deepEqual(watchdogOptions(new URLSearchParams('')), { broken: true });
  assert.deepEqual(watchdogOptions(new URLSearchParams('WS_G50_WATCHDOG=new')), { broken: true });
  const options = watchdogOptions(new URLSearchParams('WS_G50_WATCHDOG=Old'));
  assert.deepEqual(options, { broken: false });
  const { waits } = run({
    times: every(1000 / 60, 12_000), until: 12_000, packets: () => 12, spreadMs: 5, breaksAt: 5000, options,
  });
  assert.ok(waits[0] >= 3500, `${waits}`);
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
