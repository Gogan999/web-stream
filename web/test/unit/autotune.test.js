import test from 'node:test';
import assert from 'node:assert/strict';
import { AutoTune, Cancelled, RAMP_MS, problem, steps } from '../../js/autotune.js';

const base = { codec: 'h264', width: 1920, height: 1080, fps: 60, bitrateKbps: 20000, quality: 'balanced' };
const clean = { freezes: 0, keyframeRequests: 0, loss: 0, bweKbps: null, hostFps: 60, decodeMs: 2, encodeMs: 3 };

test('problems in a measurement window', () => {
  assert.equal(problem(clean, base), null);
  assert.match(problem({ ...clean, freezes: 1 }, base), /froze/);
  assert.match(problem({ ...clean, keyframeRequests: 3 }, base), /dropped/);
  assert.match(problem({ ...clean, loss: 0.05 }, base), /5\.0% packet loss/);
  assert.match(problem({ ...clean, bweKbps: 12000 }, base), /12 Mb\/s/);
  assert.equal(problem({ ...clean, bweKbps: 19000 }, base), null);
  assert.equal(problem({ ...clean, bweKbps: 3000, hostFps: 10 }, base), null);
  // The encoder got only part of the bitrate: the network's doing if it used that part up.
  assert.match(problem({ ...clean, encoderKbps: 9000, sentKbps: 8800 }, base), /room for only 9\.0 Mb\/s/);
  assert.equal(problem({ ...clean, bweKbps: 12000, encoderKbps: 9000, sentKbps: 2000 }, base), null);
  assert.equal(problem({ ...clean, encoderKbps: 18200, sentKbps: 18000 }, base), null, 'the host skips raises under 10%');
  assert.equal(problem({ ...clean, encodeMs: 12 }, base), null);
  assert.match(problem({ ...clean, encodeMs: 20 }, base), /encode too slow/);
  assert.equal(problem({ ...clean, encodeMs: 20 }, base, { encode: false }), null);
  assert.match(problem({ ...clean, decodeMs: 12 }, base), /decode too slow/);
});

// A fake link that carries up to `capKbps` of video, and a host that encodes `clarity` too slowly.
// `step` changes what is measured, given the config and how often it was tried at that bitrate.
function run(capKbps, { slowClarity = false, from = base, step = () => ({}), ...options } = {}) {
  const applied = [];
  const tried = new Map();
  let current = from;
  const tune = new AutoTune({
    base: from,
    apply: (c) => { current = c; applied.push(c); },
    wait: async () => {},
    measure: async () => {
      const n = (tried.get(current.bitrateKbps) ?? 0) + 1;
      tried.set(current.bitrateKbps, n);
      const kbps = Math.min(current.bitrateKbps, capKbps);
      return {
        ...clean, bweKbps: kbps / 0.75, encoderKbps: kbps, sentKbps: kbps,
        encodeMs: slowClarity && current.quality === 'clarity' ? 24 : 3,
        ...step(current, n),
      };
    },
    ...options,
  });
  return tune.run().then((r) => ({ ...r, applied, tune, highest: Math.max(...applied.map((c) => c.bitrateKbps)) }));
}

// Nothing changed, the old settings are the last ones sent, and the summary says so.
function keptOld(r, from = base) {
  assert.equal(r.changed, false);
  assert.deepEqual(r.config, from);
  assert.deepEqual(r.applied.at(-1), from);
  assert.match(r.summary, /^Auto-tune: nothing kept, still /);
}

test('keeps headroom below the highest bitrate that passed, then the best quality that keeps up', async () => {
  const r = await run(55000);
  assert.equal(r.config.bitrateKbps, 42500); // 50 Mb/s passed, 80 didn't; 85% of 50
  assert.equal(r.config.quality, 'clarity');
  assert.equal(r.changed, true);
  assert.match(r.summary, /now 42\.5 Mb\/s, sharp, was 20 Mb\/s, balanced \(80 Mb\/s failed: the network had room for only 55 Mb\/s\)/);
  assert.deepEqual(r.applied.at(-1), r.config);
});

test('steps quality down when the encoder can not keep up', async () => {
  const r = await run(1_000_000, { slowClarity: true });
  assert.equal(r.config.bitrateKbps, 127500);
  assert.equal(r.config.quality, 'balanced');
  assert.match(r.summary, /sharp at 127\.5 Mb\/s failed: host encode too slow \(24\.0 ms\)/);
  // An encoder slower than the frame rate also lowers the frame rate; that is not a still picture.
  const slow = await run(1_000_000, { step: (c) => (c.quality === 'clarity' ? { encodeMs: 25, hostFps: 39 } : {}) });
  assert.equal(slow.config.quality, 'balanced');
});

test('a still picture is no result', async () => {
  const still = await run(3000, { step: () => ({ hostFps: 10, sentKbps: 200 }) });
  keptOld(still);
  assert.equal(still.applied.length, 2, 'one step, then the old settings');
  assert.match(still.summary, /Not enough movement to test 10 Mb\/s \(only 10 of 60 frames a second came\)\. Move a window/);
  // Also when it stops moving part-way, or while the encoder settings are tried.
  keptOld(await run(1_000_000, { step: (c) => (c.bitrateKbps === 50000 ? { hostFps: 20 } : {}) }));
  keptOld(await run(1_000_000, { step: (c) => (c.quality === 'speed' ? {} : { hostFps: 20 }) }));
  // What a picture that stops looks like to the browser is not a freeze.
  keptOld(await run(1_000_000, { step: (c) => (c.bitrateKbps === 20000 ? { hostFps: 20, freezes: 1 } : {}) }));
  keptOld(await run(1_000_000, { step: () => ({ hostFps: null }) }));
});

test('few frames on a weak network are not called a still picture', async () => {
  // The link falls at the 20 Mb/s step: the host holds frames back, and what comes fills the target.
  const dip = { hostFps: 40, encoderKbps: 6000, sentKbps: 6000 };
  const at20 = (more) => ({ step: (c) => (c.bitrateKbps === 20000 ? { ...dip, ...more } : {}) });
  const r = await run(1_000_000, at20());
  assert.deepEqual(r.tune.log.filter((t) => t.label === '20 Mb/s').map((t) => t.result), ['fail', 'fail']);
  assert.match(r.summary, /20 Mb\/s failed: the network had room for only 6\.0 Mb\/s/);
  const first = await run(1_000_000, { step: () => dip });
  keptOld(first);
  assert.match(first.summary, /10 Mb\/s failed: the network had room for only 6\.0 Mb\/s/);
  // The target is there and used, but packets or frames were lost.
  const full = { encoderKbps: 20000, sentKbps: 19000 };
  for (const [more, why] of [[{ loss: 0.03 }, /3\.0% packet loss/], [{ keyframeRequests: 3 }, /dropped on the way/], [{ droppedFrames: 4 }, /the host had to drop frames/], [{ bweKbps: 9000 }, /only carries about 9\.0 Mb\/s/]]) {
    const lossy = await run(1_000_000, at20({ ...full, ...more }));
    assert.match(lossy.tune.log.find((t) => t.result === 'fail').why, why);
    assert.doesNotMatch(lossy.summary, /movement/);
  }
  // With little sent there is no telling, so nothing changes, and the message names both.
  const weak = await run(1_000_000, at20({ ...full, sentKbps: 3000, loss: 0.03 }));
  keptOld(weak);
  assert.match(weak.summary, /The network was too unsteady, or too little moved, to test 20 Mb\/s: only 40 of 60 frames a second came, and 3\.0% packet loss\. Keep a window moving and try again\./);
  // A desktop that stands still, on a link that loses a packet now and then.
  const idle = await run(1_000_000, { step: () => ({ hostFps: 2, sentKbps: 150, loss: 0.02 }) });
  keptOld(idle);
  assert.match(idle.summary, /only 2 of 60 frames a second came, and 2\.0% packet loss\. Keep a window moving/);
  // A low target the picture does not use is no sign of the network.
  const still = await run(1_000_000, at20({ hostFps: 10, sentKbps: 200 }));
  keptOld(still);
  assert.match(still.summary, /Not enough movement to test 20 Mb\/s/);
});

test('a slower encoder setting is used only if it hardly adds to the delay', async () => {
  const times = (speed, balanced, clarity) => ({ step: (c) => ({ encodeMs: { speed, balanced, clarity }[c.quality] }) });
  const from = (quality) => ({ from: { ...base, quality } });
  const pick = async (quality, ms) => run(55000, { ...from(quality), ...times(...ms) });

  const smooth = await pick('speed', [3, 5.5, 14]);
  assert.equal(smooth.config.quality, 'balanced');
  assert.match(smooth.summary, /now 42\.5 Mb\/s, balanced, was 20 Mb\/s, smooth \(sharp at 42\.5 Mb\/s not used: more delay \(14\.0 ms to encode a frame, was 3\.0\);.*; encoding a frame takes 5\.5 ms, was 3\.0\)/);
  assert.equal((await pick('speed', [3, 7, 14])).config.quality, 'speed');
  // Little more than before, but no longer clearly shorter than a frame.
  assert.equal((await pick('balanced', [5, 7, 9])).config.quality, 'balanced');
  // Compared with the setting before, not with the fastest.
  const sharp = await pick('balanced', [2, 4, 6.5]);
  assert.equal(sharp.config.quality, 'clarity');
  assert.match(sharp.summary, /encoding a frame takes 6\.5 ms, was 4\.0/);
  // The one set before stays while it keeps up, and gives way to a faster one if not.
  assert.equal((await pick('clarity', [2, 4, 14])).config.quality, 'clarity');
  assert.equal((await pick('clarity', [2, 14, 20])).config.quality, 'balanced');
  assert.equal((await pick('clarity', [2, 18, 20])).config.quality, 'speed');
  // A time the host does not say allows no slower one.
  assert.equal((await pick('speed', [3, null, null])).config.quality, 'speed');
});

test('a picture that does not need the bitrate does not pass it', async () => {
  const needs = (kbps) => ({ step: (c) => ({ sentKbps: Math.min(c.bitrateKbps, kbps) }) });
  const r = await run(1_000_000, needs(33000));
  assert.equal(r.config.bitrateKbps, 25500, '85% of 30');
  assert.match(r.summary, /50 Mb\/s not tested: the picture only needed 33 Mb\/s/);
  // Below the bitrate set now it says nothing against that one.
  const little = await run(1_000_000, needs(4000));
  keptOld(little);
  assert.match(little.summary, /10 Mb\/s was not tested: the picture only needed 4\.0 Mb\/s/);
  const high = { ...base, bitrateKbps: 80000 };
  keptOld(await run(1_000_000, { from: high, ...needs(33000) }), high);
});

test('stops at what the codec takes', async () => {
  assert.deepEqual(steps(base), [10000, 20000, 30000, 50000, 80000, 120000, 150000]);
  for (const codec of ['h265', 'av1']) {
    assert.deepEqual(steps({ ...base, codec, bitrateKbps: 25000 }), [10000, 20000, 25000, 30000, 40000]);
    const r = await run(1_000_000, { from: { ...base, codec } });
    assert.equal(r.highest, 40000);
    assert.equal(r.config.bitrateKbps, 34000);
  }
  // Set above it: the limit itself was tested, and is what the encoder gave all along.
  const above = await run(1_000_000, { from: { ...base, codec: 'h265', bitrateKbps: 50000 } });
  assert.equal(above.highest, 40000);
  assert.equal(above.config.bitrateKbps, 40000);
});

test('keeps the old settings when nothing passes', async () => {
  const r = await run(3000);
  keptOld(r);
  assert.match(r.summary, /still 20 Mb\/s, balanced\. 10 Mb\/s failed: the network had room for only 3\.0 Mb\/s/);
  assert.equal(r.highest, 20000);
  const low = { ...base, bitrateKbps: 5000 };
  keptOld(await run(3000, { from: low }), low);
});

test('a bitrate that passes is never lowered, nor raised without a higher step passing', async () => {
  for (const bitrateKbps of [5000, 8000, 20000, 29000, 42500, 60000]) {
    const from = { ...base, bitrateKbps, quality: 'clarity' };
    for (const cap of [bitrateKbps, bitrateKbps * 1.05, bitrateKbps * 2.1, 1_000_000]) {
      const r = await run(cap, { from });
      const passed = r.tune.log.filter((t) => t.result === 'pass').map((t) => t.metrics.encoderKbps);
      assert.ok(r.config.bitrateKbps >= bitrateKbps, `${bitrateKbps} on ${cap}`);
      if (r.config.bitrateKbps > bitrateKbps) assert.ok(Math.max(...passed) > r.config.bitrateKbps);
    }
  }
  const same = await run(20000, { from: { ...base, quality: 'clarity' } });
  assert.equal(same.changed, false);
  assert.match(same.summary, /nothing changed, 20 Mb\/s, sharp already fits \(30 Mb\/s failed/);
});

test('lowers the bitrate only when its step fails twice', async () => {
  const r = await run(12000);
  assert.equal(r.config.bitrateKbps, 8500);
  assert.equal(r.tune.log.filter((t) => t.label === '20 Mb/s').length, 2);
  const lossy = (times) => ({ step: (c, n) => (c.bitrateKbps === 20000 && n <= times ? { loss: 0.1 } : {}) });
  assert.equal((await run(1_000_000, lossy(2))).config.bitrateKbps, 8500);
  const changing = await run(1_000_000, lossy(1));
  keptOld(changing);
  assert.match(changing.summary, /20 Mb\/s failed \(10\.0% packet loss\), then passed/);
});

test('a network that gives way while the encoder settings are tried is no result', async () => {
  keptOld(await run(1_000_000, { step: (c) => (c.quality === 'speed' ? {} : { loss: 0.1 }) }));
});

test('Source stays Source', async () => {
  const r = await run(55000, { from: { ...base, quality: 'source' } });
  assert.equal(r.config.quality, 'source');
  assert.equal(r.config.bitrateKbps, 42500);
});

test('a slow encoder does not fail the bitrate steps', async () => {
  const r = await run(55000, { step: () => ({ encodeMs: 30 }) });
  assert.equal(r.config.bitrateKbps, 42500);
  assert.equal(r.config.quality, 'speed');
});

test('the frame rate is judged by what the display can show', async () => {
  const from = { ...base, fps: 144 };
  assert.equal((await run(55000, { from, hz: 59.95 })).config.bitrateKbps, 42500);
  keptOld(await run(55000, { from, hz: 144 }), from);
});

test('a step waits for the encoder to get there and the picture to move, within limits', async () => {
  // The estimate needs `rampMs` after each raise.
  const timed = async (rampMs, startsMoving = 0) => {
    let now = 0;
    let since = 0;
    let current = base;
    const measuredAfter = [];
    const kbps = () => (now - since >= rampMs ? current.bitrateKbps : current.bitrateKbps / 2);
    const tune = new AutoTune({
      base,
      apply: (c) => { current = c; since = now; },
      wait: async (ms) => { now += ms; },
      stats: () => ({ encoderKbps: kbps(), fps: now >= startsMoving ? 60 : 5 }),
      measure: async (ms) => {
        measuredAfter.push(now - since);
        const m = { ...clean, encoderKbps: kbps(), sentKbps: kbps() };
        now += ms;
        return m;
      },
    });
    return { ...(await tune.run()), measuredAfter };
  };
  const quick = await timed(0);
  assert.ok(quick.measuredAfter.every((ms) => ms === 3000), 'no longer than the stream needs to settle');
  const slow = await timed(14000);
  assert.ok(slow.measuredAfter.every((ms) => ms === 14000));
  assert.equal(slow.config.bitrateKbps, 127500);
  const never = await timed(Infinity);
  assert.deepEqual(never.measuredAfter, [RAMP_MS]);
  assert.equal(never.changed, false);
  assert.equal((await timed(0, 12000)).measuredAfter[0], 12000);
});

test('can be cancelled, and any end puts the old settings back', async () => {
  const applied = [];
  const make = (more) => new AutoTune({ base, apply: (c) => applied.push(c), wait: async () => {}, measure: async () => clean, ...more });
  const tune = make({ wait: async () => { tune.cancel(); } });
  await assert.rejects(tune.run(), Cancelled);
  assert.deepEqual(applied.at(-1), base);
  applied.length = 0;
  await assert.rejects(make({ measure: async () => { throw new Error('no stats'); } }).run(), /no stats/);
  assert.equal(applied.length, 2);
  assert.deepEqual(applied.at(-1), base);
});
