import test from 'node:test';
import assert from 'node:assert/strict';
import { armOrder, audioP95, audioSecond, interFrame, judge, parseArgs, parseArms, queryFor, queueFigures, summaryLines, upStepDelays } from '../hardware/soak.mjs';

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

test('a run is judged by what its window held', () => {
  const good = {
    settings: { resolution: '1080' }, heights: [1080], stamps: { frames: 2900 }, proxy: { window: { down: { sent: 9000 } } },
    client: { videoKbps: 2482, video: { framesDecoded: 2900, codec: 'video/H264' } },
    host: { dxgiLost: 0, captureErrors: 0, captureBreaks: { inResize: 0, recoveries: [] } },
  };
  const reasons = (change) => judge({ ...good, ...change }).reasons;
  const host = (change) => ({ host: { ...good.host, ...change } });
  assert.deepEqual(judge(good), { reasons: [], warnings: [] });
  assert.deepEqual(judge({ error: 'Error: no\n at x' }).reasons, ['error: Error: no', 'videoKbps none < 100', 'no stamped frames in the window']);
  assert.match(reasons(host({ dxgiLost: 2 }))[0], /^capture lost 2x/);
  // An outage from a resize has no dxgi_lost, and one from before the window nothing but its end.
  const recoveries = [{ why: 'lost', ms: 1650 }];
  assert.deepEqual(reasons(host({ captureBreaks: { inResize: 1, recoveries } })), ['capture lost in a resize 1x in the window']);
  assert.deepEqual(reasons(host({ captureBreaks: { inResize: 0, recoveries } })), ['capture was out for 1650 ms (lost) until it recovered in the window']);
  assert.equal(reasons(host({ captureErrors: 1, captureBreaks: { inResize: 0, recoveries } })).length, 1, 'one outage, one reason');

  // Without a readable stamp: nothing was measured, unless the picture was shrunk or is HEVC and decodes.
  const unread = (video, heights = [1080]) => judge({ ...good, heights, stamps: { frames: 0 }, client: { videoKbps: 2482, video } });
  const none = ['no stamped frames in the window'];
  assert.deepEqual(unread({ framesDecoded: 2900, codec: 'video/H264' }), { reasons: none, warnings: [] });
  assert.deepEqual(unread({ framesDecoded: 2900, codec: 'video/H264' }, [1080, 536]), { reasons: [], warnings: none });
  assert.deepEqual(unread({ framesDecoded: 2900, codec: 'video/H265' }), { reasons: [], warnings: none });
  assert.deepEqual(unread({ framesDecoded: 0, codec: 'video/H265' }), { reasons: none, warnings: [] });
});

test('the relay\'s queue: its figures, and in the summary only where a run has them', () => {
  assert.deepEqual(queueFigures(Array.from({ length: 100 }, (_, i) => i + 1.001)), { n: 100, p50: 50, p95: 95, p99: 99, max: 100 });
  assert.deepEqual(queueFigures([]), { n: 0, p50: null, p95: null, p99: null, max: null });
  assert.equal(line(summaryLines([oldRecord]), 'relay queue p95 ms'), undefined);
  const current = { ...structuredClone(oldRecord), proxy: { queueMs: { n: 9, p50: 1, p95: 31.5, p99: 40, max: 44 } } };
  assert.equal(line(summaryLines([oldRecord, current]), 'relay queue p95 ms'), '31.5 [31.5-31.5]');
});

test('options still parse without the browser harness loaded', () => {
  const o = parseArgs(['--out', 'x', '--profiles', '4000:3:20', '--arms', 'base=;rt=|WS_X=1']);
  assert.equal(o.profileList[0].label, '4000-3-20');
  assert.deepEqual(o.armList[1], { name: 'rt', args: [], env: { WS_X: '1' } });
});

test('an arm has host args, environment and page address, each optional', () => {
  assert.deepEqual(parseArms('new=; old=--preset p3|WS_X=1 WS_Y=a=b|WS_G50_WATCHDOG=old&diag ;page=||x=1'), [
    { name: 'new', args: [], env: {} },
    { name: 'old', args: ['--preset', 'p3'], env: { WS_X: '1', WS_Y: 'a=b' }, query: 'WS_G50_WATCHDOG=old&diag' },
    { name: 'page', args: [], env: {}, query: 'x=1' },
  ]);
  // A part nothing reads must not pass for a setting that was applied.
  assert.throws(() => parseArms('a=|||x=1'), /more than three parts/);
  assert.throws(() => parseArms('a=;a='), /twice/);
  assert.throws(() => parseArms('a=|X'), /not ENV=V/);
  assert.throws(() => parseArms('a/b='), /names folders/);
});

test('the page address of a run: the arm counts where --query sets the same thing', () => {
  assert.equal(queryFor(undefined, {}), '');
  assert.equal(queryFor('diag', {}), 'diag');
  assert.equal(queryFor(undefined, { query: 'x=1' }), 'x=1');
  const params = new URLSearchParams(queryFor('diag&WS_G50_WATCHDOG=new', { query: 'WS_G50_WATCHDOG=old' }));
  assert.equal(params.get('WS_G50_WATCHDOG'), 'old');
  assert.ok(params.has('diag'));
});

test('each repetition starts one arm further on', () => {
  const [a, b, c] = ['a', 'b', 'c'].map((name) => ({ name }));
  const names = (order) => order.map((r) => `${r.rep}${r.arm.name}`).join(' ');
  assert.equal(names(armOrder([a, b, c], 4)), '1a 1b 1c 2b 2c 2a 3c 3a 3b 4a 4b 4c');
  assert.equal(names(armOrder([a], 2)), '1a 2a');
});

test('the gaps between pictures: their mean and spread over the window only', () => {
  // Before the window 100 gaps of 1 s; in it 30 of 10 ms and 30 of 30 ms.
  const before = { totalInterFrameDelay: 100, totalSquaredInterFrameDelay: 100, framesRendered: 100, framesDecoded: 100 };
  const after = { totalInterFrameDelay: 101.2, totalSquaredInterFrameDelay: 100.03, framesRendered: 160, framesDecoded: 170 };
  assert.deepEqual(interFrame(before, after), {
    interFrameMs: 1200, interFrameSquaredMs2: 30000, interFrameCount: 'framesRendered', interFrames: 60, interFrameMeanMs: 20, interFrameSdMs: 10,
  });
  // A browser that counts neither the rendered frames nor the squares.
  const old = ({ totalInterFrameDelay, framesDecoded }) => ({ totalInterFrameDelay, framesDecoded });
  assert.deepEqual(interFrame(old(before), old(after)), {
    interFrameMs: 1200, interFrameSquaredMs2: null, interFrameCount: 'framesDecoded', interFrames: 70, interFrameMeanMs: 17.14, interFrameSdMs: null,
  });
  // No picture in the window, and no sum at all.
  const none = interFrame(before, before);
  assert.deepEqual([none.interFrameMeanMs, none.interFrameSdMs], [null, null]);
  assert.deepEqual(interFrame({}, {}), {});
  assert.deepEqual(interFrame(undefined, after), {});
});

test('the summary has the gaps between pictures only where a run has them', () => {
  assert.equal(line(summaryLines([oldRecord]), 'picture gap mean ms'), undefined);
  const current = structuredClone(oldRecord);
  Object.assign(current.client.video, { interFrameMeanMs: 16.67, interFrameSdMs: 3.2 });
  const both = summaryLines([oldRecord, current]);
  assert.equal(line(both, 'picture gap mean ms'), '16.67 [16.67-16.67]');
  assert.equal(line(both, 'picture gap sd ms'), '3.2 [3.2-3.2]');
});
