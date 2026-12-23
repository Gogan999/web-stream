import test from 'node:test';
import assert from 'node:assert/strict';
import { audioP95, audioSecond, parseArgs, summaryLines, upStepDelays } from '../hardware/soak.mjs';

// getStats' running sums after `played` samples, each held `ms` in the jitter buffer.
const audio = (played, ms, more = {}) => ({
  jitterBufferEmittedCount: played, jitterBufferDelay: (played * ms) / 1000, jitterBufferTargetDelay: (played * ms * 2) / 1000,
  concealedSamples: 0, packetsLost: 0, clockRate: 48000, ...more,
});

test('a second of audio: the means over that second, not since the start', () => {
  const before = audio(48000, 40);
  const after = {
    ...before, jitterBufferEmittedCount: 96000, jitterBufferDelay: before.jitterBufferDelay + 48 * 100,
    jitterBufferTargetDelay: before.jitterBufferTargetDelay + 48 * 120, concealedSamples: 480, packetsLost: 3,
  };
  assert.deepEqual(audioSecond(before, after), { ajbMs: 100, ajbTargetMs: 120, ajbMinimumMs: null, concealedMs: 10, packetsLost: 3 });
  // Nothing played, a stream whose sums started again, and no stream.
  assert.equal(audioSecond(before, before).ajbMs, null);
  assert.equal(audioSecond(after, before).ajbMs, null);
  assert.equal(audioSecond(null, after), null);
});

test('ajb p95 over the seconds: a spell the mean hides, and seconds without a figure left out', () => {
  const seconds = Array.from({ length: 50 }, (_, i) => ({ audio: { ajbMs: i < 5 ? 200 + i : 40, ajbTargetMs: 60 } }));
  assert.deepEqual(audioP95([...seconds, { audio: { ajbMs: null } }, { audio: null }, {}]), { ajbP95: 202, ajbTargetP95: 60 });
  assert.deepEqual(audioP95([]), { ajbP95: null, ajbTargetP95: null });
});

// A record as soak.jsonl had them before the per-second audio and the opening's pacer age.
const oldRecord = {
  rep: 1, profile: '4000-3-20', arm: 'base', dir: '1-4000-3-20-base', valid: true, reasons: [], warnings: [], heights: [1080], settings: { resolution: '1080' },
  client: { seconds: 50, video: { framesDecoded: 2900, framesDropped: 1, freezeCount: 0, pliCount: 1, firCount: 0, vjbMs: 21, fps: 59 }, audio: { ajbMs: 50.21, ajbTargetMs: 55.84, concealedMs: 0 }, videoKbps: 2482 },
  stamps: { frames: 2900, latencyMs: { p50: 30 } },
  host: {
    frames: { encoded: 3000, idrByWhy: { requested: 1 }, idrRestart: 0, idrRecovery: 1 }, lateDrops: 0, holds: { starts: 0 }, bweKbps: { p50: 3273 },
    egress: { plis: 1, nacks: 5 }, captureResizes: [], pacerAgeMs: { p50: 0, p95: 0, p99: 12.5, max: 20 },
  },
};
test('a capacity script goes on every profile, in its label, and must fit the window', () => {
  const args = ['--out', 'x', '--profiles', '20000:0:20,20000:1:40:200', '--seconds', '140'];
  const o = parseArgs([...args, '--capacity', '2000@20,20000@50']);
  assert.deepEqual(o.profileList.map((p) => p.label), ['20000-0-20-cap2000@20-20000@50', '20000-1-40-q200-cap2000@20-20000@50']);
  assert.deepEqual(o.profileList[1].capacity, [{ atS: 20, rateKbps: 2000 }, { atS: 50, rateKbps: 20000 }]);
  assert.equal(o.profileList[1].lossPct, 1);
  assert.equal(parseArgs(args).profileList[0].capacity, undefined);
  assert.throws(() => parseArgs([...args, '--capacity', '2000@140']), /not inside the 140 s window/);
  assert.throws(() => parseArgs([...args, '--capacity', '2000']), /not kbps@seconds/);
});

test('the first step up after each rise, before the capacity changes again', () => {
  const capacity = [[0, 8000], [20, 2000], [50, 8000], [90, 2000], [100, 0]].map(([atS, rateKbps]) => ({ t: 1000 + atS * 1000, atS, rateKbps }));
  const step = (s, from, to) => ({ t: 1000 + s * 1000, from, to });
  const steps = [step(24, 1080, 536), step(65.5, 536, 808), step(80, 808, 1080), step(95, 1080, 536)];
  assert.deepEqual(upStepDelays(capacity, steps, 141000), [{ atS: 50, rateKbps: 8000, seconds: 15.5 }, { atS: 100, rateKbps: 0, seconds: null }]);
  // From unlimited to a rate is a drop.
  assert.deepEqual(upStepDelays([{ t: 0, atS: 0, rateKbps: 0 }, { t: 1, atS: 1, rateKbps: 9000 }], steps, 141000), []);
});

const line = (lines, name) => lines.find((l) => l.trim().startsWith(name))?.trim().slice(name.length).trim();

test('the summary reads old records, alone and beside new ones', () => {
  const old = summaryLines([oldRecord]);
  assert.match(old[0], /4000-3-20 x base: 1\/1 valid/);
  assert.equal(line(old, 'ajb ms'), '50.21 [50.21-50.21]');
  assert.equal(line(old, 'ajb p95 ms'), 'n/a');
  assert.equal(line(old, 'ajb target ms'), '55.84 [55.84-55.84]');
  assert.equal(line(old, 'pacer p99 ms, window'), '12.5 [12.5-12.5]');
  assert.equal(line(old, 'pacer p99 ms, opening'), 'n/a');

  const current = structuredClone(oldRecord);
  current.client.audio.ajbP95 = 90;
  current.host.sizeSteps = { down: 2, up: 1, reversals: 2, flaps: 1, steps: [] };
  current.upStepDelays = [{ atS: 50, rateKbps: 8000, seconds: 15.5 }, { atS: 100, rateKbps: 0, seconds: null }];
  current.host.pacerAgeOpeningMs = { seconds: 15, p50: 0, p95: 10, p99: 700, max: 800 };
  const both = summaryLines([oldRecord, current]);
  assert.match(both[0], /2\/2 valid/);
  assert.equal(line(both, 'ajb p95 ms'), '90 [90-90]');
  assert.equal(line(both, 'pacer p99 ms, opening'), '700 [700-700]');
  assert.equal(line(both, 'size steps up/run'), '1 [1-1]');
  assert.equal(line(both, 'first size step up after a rise in capacity:'), '15.5 [15.5-15.5] s, in 1 of 2 rises');
  // Only the run that has them is in the exposure.
  assert.equal(line(both, 'size flaps in 60 s'), '1 in 50 seconds over 1 runs; var/mean n/a');
  assert.equal(line(old, 'first size step up'), undefined);
  // A run whose diag log could not be read has no host figures at all.
  assert.equal(line(summaryLines([{ ...oldRecord, host: null }]), 'pacer p99 ms, window'), 'n/a');
});

test('options still parse without the browser harness loaded', () => {
  const o = parseArgs(['--out', 'x', '--profiles', '4000:3:20', '--arms', 'base=;rt=|WS_X=1']);
  assert.equal(o.profileList[0].label, '4000-3-20');
  assert.deepEqual(o.armList[1], { name: 'rt', args: [], env: { WS_X: '1' } });
});
