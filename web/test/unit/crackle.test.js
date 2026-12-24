import test from 'node:test';
import assert from 'node:assert/strict';
import { RATE, problems, score, scoreBlocks, scoreWire, statsDelta, testSignal, trace } from '../lib/crackle.js';

const SECONDS = 6;
const RANGE = { from: 3, to: 5.5 };
const AT = 4 * RATE;
const signal = testSignal(SECONDS);

// The signal as a browser records it, starting `late` samples in, with frames [from, to) of it
// replaced by `middle` (interleaved).
function recorded({ late = 1234, from = AT, to = from, middle = [] } = {}) {
  const out = new Float32Array(2 * late + 2 * from + middle.length + signal.length - 2 * to);
  out.set(signal.subarray(0, 2 * from), 2 * late);
  out.set(middle, 2 * late + 2 * from);
  out.set(signal.subarray(2 * to), 2 * late + 2 * from + middle.length);
  return out;
}

const near = (at, wanted) => assert.ok(Math.abs(at - wanted) <= 0.011, `at ${at} s, not ${wanted}`);

test('a clean copy has nothing wrong with it, wherever it starts', () => {
  for (const late of [0, 1234, 60000]) {
    const s = score(signal, recorded({ late }), RANGE);
    assert.deepEqual([s.clicks, s.gaps, s.moves, s.badWindows, s.skipped, s.repeated], [[], [], [], 0, 0, 0]);
    assert.ok(s.complete);
    assert.ok(s.worst.db > 60, `${s.worst.db} dB`);
    assert.ok(Math.abs(s.seconds - 2.5) < 0.02);
  }
});

test('coding noise is not a fault', () => {
  // More of it in the treble, where clicks are looked for, than Opus was measured to leave.
  const got = recorded();
  let seed = 7;
  for (let i = 0; i < got.length; i++) got[i] += 0.0005 * (((seed = (seed * 48271) % 2147483647) / 2147483647) * 2 - 1);
  const s = score(signal, got, RANGE);
  assert.deepEqual([s.clicks.length, s.gaps.length, s.moves.length, s.badWindows], [0, 0, 0, 0]);
});

test('one sample out of place is a click, and one step is too', () => {
  const spike = recorded();
  spike[2 * (1234 + AT)] += 0.01;
  const s = score(signal, spike, RANGE);
  assert.equal(s.clicks.length, 1);
  near(s.clicks[0].at, 4);
  assert.deepEqual([s.gaps.length, s.moves.length], [0, 0]);

  const step = recorded();
  for (let i = 1234 + AT; i < step.length / 2; i++) step[2 * i + 1] += 0.01;
  assert.equal(score(signal, step, RANGE).clicks.length, 1);
});

test('a 5 ms hole is a gap', () => {
  const s = score(signal, recorded({ to: AT + 240, middle: new Float32Array(480) }), RANGE);
  assert.equal(s.gaps.length, 1);
  near(s.gaps[0].at, 4);
  assert.ok(Math.abs(s.gaps[0].ms - 5) < 0.2, `${s.gaps[0].ms} ms`);
  assert.ok(s.badWindows >= 1 && s.badWindows <= 2);
  assert.equal(s.moves.length, 0);
  // The one bad window shows, however many good ones there are.
  assert.ok(s.worst.db < 10);
  near(s.worst.at, 4);
});

test('a gap that pushes the rest back is a gap and a move', () => {
  const s = score(signal, recorded({ middle: new Float32Array(960) }), RANGE);
  assert.equal(s.gaps.length, 1);
  near(s.gaps[0].at, 4);
  assert.deepEqual([s.repeated, s.skipped], [480, 0]);
});

test('30 skipped samples are found', () => {
  const s = score(signal, recorded({ to: AT + 30 }), RANGE);
  assert.deepEqual([s.skipped, s.repeated], [30, 0]);
  near(s.moves[0].at, 4);
  assert.ok(s.clicks.length >= 1);
});

test('30 repeated samples are found', () => {
  const s = score(signal, recorded({ middle: signal.subarray(2 * (AT - 30), 2 * AT) }), RANGE);
  assert.deepEqual([s.skipped, s.repeated], [0, 30]);
  near(s.moves[0].at, 4);
  assert.ok(s.clicks.length >= 1);
});

test('a recording that stops early says so, and one without the signal is refused', () => {
  const s = score(signal, recorded().subarray(0, 2 * 1234 + 2 * AT), RANGE);
  assert.ok(s.reached > 3.9 && s.reached <= 4, `reached ${s.reached}`);
  assert.equal(s.complete, false);
  // Nothing else is wrong with it: this alone must fail the run.
  assert.deepEqual([s.clicks, s.gaps, s.moves, s.badWindows], [[], [], [], 0]);
  const recorder = scoreBlocks([]);
  assert.deepEqual(problems({ encoder: { complete: true }, browser: s, recorder }), [`browser audio ends at ${s.reached} s`]);
  assert.deepEqual(problems({ encoder: s, browser: { complete: true }, recorder }), [`encoder audio ends at ${s.reached} s`]);
  assert.throws(() => score(signal, new Float32Array(signal.length), RANGE), /marker/);
});

test('a recording may end inside the last window but not before it', () => {
  const ending = (short) => score(signal, recorded().subarray(0, 2 * (1234 + RANGE.to * RATE - short)), RANGE).complete;
  assert.equal(ending(0), true);
  assert.equal(ending(480), true);
  assert.equal(ending(1440), false);
});

test('a block lost by the recorder makes the run invalid, bunching at the start does not', () => {
  const blocks = (stamp) => Array.from({ length: 300 }, (_, i) => [5e6 + 10000 * i + stamp(i), 480, RATE]);
  const broken = (list) => scoreBlocks(list).broken;
  const fine = { complete: true };
  // Stamps wander by about a millisecond, and the first comes 9 ms late.
  const usual = blocks((i) => (i ? 900 * Math.sin(i) : 9000));
  assert.deepEqual(scoreBlocks(usual).jumps.map((j) => j.at), [0.01]);
  assert.deepEqual(problems({ encoder: fine, browser: fine, recorder: scoreBlocks(usual) }), []);

  assert.equal(broken(usual.toSpliced(200, 1)), 1);
  assert.deepEqual(problems({ encoder: fine, browser: fine, recorder: scoreBlocks(usual.toSpliced(200, 1)) }), ['1 breaks in the recording']);
  assert.equal(broken(blocks((i) => (i < 200 ? 0 : -8000))), 1);
  assert.equal(scoreBlocks([[0, 441, 44100]]).otherRate, 1);
});

test('a concealment is shown beside the late packet', () => {
  // A packet every 10 ms from 1000 ms on, and one 35 ms after the one before.
  const wire = Array.from({ length: 300 }, (_, i) => ({ at: 1000 + 10 * i + (i === 150 ? 25 : 0) }));
  const stats = (at, events, emitted) => ({ at, concealmentEvents: events, concealedSamples: 900 * events, jitterBufferEmittedCount: emitted, jitterBufferDelay: emitted * 0.015, jitterBufferTargetDelay: emitted * 0.02 });
  const rows = trace([stats(1000, 0, 0), stats(2000, 0, 48000), stats(3000, 1, 95000), stats(4000, 1, 95000)], wire, 1000);
  assert.equal(rows.length, 3);
  assert.deepEqual(rows.map((r) => r.concealmentEvents), [0, 1, 0]);
  assert.deepEqual([rows[0].from, rows[0].to, rows[0].gapMs, rows[0].bufferMs, rows[0].targetMs], [0, 1, 10, 15, 20]);
  assert.deepEqual([rows[1].concealedSamples, rows[1].gapMs, rows[1].gapAt], [900, 35, 1.525]);
  assert.equal(rows[2].bufferMs, null);
});

test('timestamp steps are measured against the frame, across both wraparounds', () => {
  const packet = (i, ts = 0) => ({ seq: (65530 + i) % 65536, ts: (2 ** 32 - 2000 + 480 * i + ts) % 2 ** 32, at: 10 * i });
  const even = Array.from({ length: 20 }, (_, i) => packet(i));
  const clean = scoreWire(even, { skip: 0, samples: 480 });
  assert.deepEqual([clean.packets, clean.missing, clean.steps, clean.irregular], [20, 0, 19, 0]);

  // Packet 10 stamped 3 samples late: the step before it is long, the one after it short.
  const late = even.with(10, packet(10, 3));
  const s = scoreWire(late, { skip: 5, samples: 480 });
  assert.equal(s.packets, 15);
  assert.deepEqual([s.steps, s.irregular], [14, 2]);
  assert.deepEqual([s.errorSamples.min, s.errorSamples.median, s.errorSamples.max], [-3, 0, 3]);

  const lost = scoreWire(even.toSpliced(8, 2), { skip: 0, samples: 480 });
  assert.deepEqual([lost.missing, lost.irregular], [2, 0]);
});

test('statistics count from the end of the lead', () => {
  const s = statsDelta(
    { concealedSamples: 100, jitterBufferDelay: 10, jitterBufferEmittedCount: 1000 },
    { concealedSamples: 150, concealmentEvents: 2, jitterBufferDelay: 70, jitterBufferEmittedCount: 2000 },
  );
  assert.deepEqual([s.concealedSamples, s.concealmentEvents, s.packetsDiscarded, s.jitterBufferMs], [50, 2, 0, 60]);
});
