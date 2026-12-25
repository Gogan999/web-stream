import test from 'node:test';
import assert from 'node:assert/strict';
import { RATE, cardClock, dtxMayFollow, estimates, findBursts, lateness, limiterGain, linkTimes, pausePattern, problems, redundancy, score, scoreBlocks, scoreWire, softClip, statsDelta, stretches, testSignal, trace } from '../lib/crackle.js';
import { parseRate, rateAt } from '../lib/impair.js';

const SECONDS = 6;
const RANGE = { from: 3, to: 5.5 };
const AT = 4 * RATE;
const signal = testSignal(SECONDS);

// The signal as a browser records it, starting `late` samples in, with frames [from, to) of it
// replaced by `middle` (interleaved).
function recorded({ late = 1234, from = AT, to = from, middle = [], sent = signal } = {}) {
  const out = new Float32Array(2 * late + 2 * from + middle.length + sent.length - 2 * to);
  out.set(sent.subarray(0, 2 * from), 2 * late);
  out.set(middle, 2 * late + 2 * from);
  out.set(sent.subarray(2 * to), 2 * late + 2 * from + middle.length);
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

test('a loud signal is held against what fits into full scale, and a click in it still shows', () => {
  assert.equal(softClip(signal), signal, 'nothing to bend');
  const loud = testSignal(SECONDS, [], 5);
  const heard = softClip(loud);
  assert.ok(loud.some((v) => v > 1.3) && heard.every((v) => Math.abs(v) <= 1 + 1e-6));
  const range = { ...RANGE, level: 5 };
  const got = recorded({ sent: heard });
  const s = score(heard, got, range);
  assert.deepEqual([s.clicks, s.gaps, s.moves, s.badWindows], [[], [], [], 0]);
  assert.ok(score(loud, got, range).badWindows > 50, 'not the signal as it was made');
  got[2 * (1234 + AT)] += 0.05;
  const clicks = score(heard, got, range).clicks;
  assert.equal(clicks.length, 1);
  near(clicks[0].at, 4);
});

test('a signal that was turned down to fit is not damaged, a hole in it is', () => {
  const loud = testSignal(SECONDS, [], 4);
  const turnedDown = (got) => got.map((v, i) => v * (0.9 + 0.04 * Math.sin(i / RATE)));
  const range = { ...RANGE, level: 4 };
  const limited = { ...range, leastGain: limiterGain(4) };
  const got = turnedDown(recorded({ sent: loud }));
  const s = score(loud, got, limited);
  assert.deepEqual([s.clicks, s.gaps, s.moves, s.badWindows], [[], [], [], 0]);
  assert.ok(score(loud, got, range).badWindows > 0);
  const hole = score(loud, turnedDown(recorded({ sent: loud, to: AT + 240, middle: new Float32Array(480) })), limited);
  assert.equal(hole.gaps.length, 1);
  assert.ok(hole.badWindows >= 1 && hole.badWindows <= 2);
  assert.equal(limiterGain(1), 1, 'as loud as it is by itself, nothing turns it down');
});

test('a delay that drifts is no damage, and a click in it still shows', () => {
  // A card 200 ppm fast: its signal is over sooner.
  const late = 1234;
  const got = new Float32Array(signal.length - 2 * 100 + 2 * late);
  for (let i = 0; i < signal.length / 2 - 100; i++) {
    const at = i * 1.0002;
    const k = Math.floor(at);
    for (let ch = 0; ch < 2; ch++) got[2 * (late + i) + ch] = signal[2 * k + ch] * (1 - at + k) + signal[2 * k + 2 + ch] * (at - k);
  }
  const s = score(signal, got, RANGE);
  assert.deepEqual([s.clicks, s.gaps, s.badWindows, s.repeated], [[], [], 0, 0]);
  assert.ok(s.skipped >= 22 && s.skipped <= 26, `${s.skipped} samples`);
  assert.equal(s.moved, -s.skipped);
  got[2 * (late + AT)] += 0.05;
  assert.equal(score(signal, got, RANGE).clicks.length, 1);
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

test('a player that ran dry makes the run invalid, and so does redundancy that never came', () => {
  const fine = { encoder: { complete: true }, browser: { complete: true }, recorder: scoreBlocks([]) };
  assert.deepEqual(problems(fine), []);
  assert.deepEqual(problems({ ...fine, silent: 1 }), []);
  assert.deepEqual(problems({ ...fine, silent: -1 }), ['-1 packets more than were encoded']);
  assert.deepEqual(problems({ ...fine, underruns: 2, redNever: true, silent: 2 }), ['the player ran dry 2 times', 'audio never went out twice', '2 packets more than were encoded']);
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

test('silence that was not sent is told from a jump in the timestamps', () => {
  // 20 whole frames are not there after packet 9.
  const wire = Array.from({ length: 20 }, (_, i) => ({ seq: i, ts: 480 * (i + (i > 9 ? 20 : 0)), at: 10 * i, bytes: 40 }));
  const left = scoreWire(wire, { skip: 0, samples: 480, mayLeaveOut: (at) => at === 90 });
  assert.deepEqual([left.leftOut, left.irregular], [20, 0]);
  const jump = scoreWire(wire, { skip: 0, samples: 480, mayLeaveOut: (at) => at === 100 });
  assert.deepEqual([jump.leftOut, jump.irregular], [0, 1]);
  // Not a whole number of frames, more than Opus leaves out, and after a packet with sound in it.
  const moved = (by) => wire.map((p, i) => (i > 9 ? { ...p, ts: p.ts + by } : p));
  for (const other of [moved(7), moved(480 * 80), wire.map((p) => ({ ...p, bytes: 200 }))]) {
    const s = scoreWire(other, { skip: 0, samples: 480, mayLeaveOut: () => true });
    assert.deepEqual([s.leftOut, s.irregular], [0, 1]);
  }
  const may = dtxMayFollow([{ from: 10, to: 20 }]);
  assert.deepEqual([9, 11.9, 12, 19.9, 20.05, 21].map(may), [false, false, true, true, true, false]);
});

test('a run long enough to use every sequence number twice is counted right', () => {
  const wire = Array.from({ length: 140000 }, (_, i) => ({ seq: (60000 + i) % 65536, ts: (2 ** 32 - 2000 + 480 * i) % 2 ** 32, at: 10 * i }));
  const s = scoreWire(wire, { skip: 800, samples: 480 });
  assert.deepEqual([s.packets, s.missing, s.irregular], [139200, 0, 0]);
  assert.equal(lateness(wire, [], { skip: 800, frameMs: 10, startedAt: 0 }).late, 0);
});

test('pauses come in every length and leave sound around them', () => {
  const pauses = pausePattern(8, 68);
  assert.deepEqual(pauses.map((p) => Number((p.to - p.from).toFixed(3))), [0.3, 1, 3, 10, 0.3, 1, 3, 10, 0.3]);
  assert.equal(pauses[0].from, 11);
  for (const [i, p] of pauses.entries()) if (i) assert.ok(p.from - pauses[i - 1].to > 2.999);
  assert.ok(pauses.at(-1).to <= 67);
  assert.deepEqual(pausePattern(8, 12), []);
});

const PAUSE = { from: 4, to: 4.5 };
const QUIET = { ...RANGE, pauses: [PAUSE] };
const paused = testSignal(SECONDS, [PAUSE]);

test('a pause is silent, fades without a click and is no gap', () => {
  assert.ok(paused.subarray(2 * 4 * RATE, 2 * 4.5 * RATE).every((v) => Math.abs(v) === 0));
  assert.deepEqual(paused.subarray(0, 2 * 3.9 * RATE), signal.subarray(0, 2 * 3.9 * RATE));
  assert.ok(testSignal(SECONDS, [{ from: 1, to: 1.5 }, PAUSE]).subarray(2 * 4 * RATE, 2 * 4.5 * RATE).every((v) => Math.abs(v) === 0));
  const s = score(paused, recorded({ sent: paused }), QUIET);
  assert.deepEqual([s.clicks, s.gaps, s.moves, s.badWindows], [[], [], [], 0]);
  assert.equal(s.returns.length, 1);
  assert.deepEqual([s.returns[0].pauseS, s.returns[0].byMs], [0.5, 0]);
  assert.ok(s.returns[0].cleanMs <= 10, `${s.returns[0].cleanMs} ms`);
});

test('delay that changes in a pause is told apart from a move', () => {
  const middle = Math.round(4.2 * RATE);
  const later = score(paused, recorded({ sent: paused, from: middle, middle: new Float32Array(2 * 960) }), QUIET);
  assert.deepEqual([later.returns[0].byMs, later.moves, later.gaps, later.badWindows], [20, [], [], 0]);
  assert.ok(later.returns[0].cleanMs <= 10, `${later.returns[0].cleanMs} ms`);
  const sooner = score(paused, recorded({ sent: paused, from: middle, to: middle + 960 }), QUIET);
  assert.deepEqual([sooner.returns[0].byMs, sooner.moves, sooner.badWindows], [-20, [], 0]);
  assert.ok(sooner.returns[0].cleanMs <= 10, `${sooner.returns[0].cleanMs} ms`);
});

test('a lost start of the sound after a pause shows', () => {
  const from = Math.round(4.49 * RATE);
  const to = Math.round(4.54 * RATE);
  const s = score(paused, recorded({ sent: paused, from, to, middle: new Float32Array(2 * (to - from)) }), QUIET);
  assert.equal(s.returns[0].byMs, 0);
  assert.ok(s.returns[0].cleanMs >= 30 && s.returns[0].cleanMs <= 50, `${s.returns[0].cleanMs} ms`);
  const never = score(paused, recorded({ sent: paused, from, to: 5 * RATE, middle: new Float32Array(2 * (5 * RATE - from)) }), QUIET);
  assert.deepEqual([never.returns[0].byMs, never.returns[0].cleanMs], [null, null]);
  assert.ok(never.badWindows > 20);
});

// 40 packets of a probe, 2 ms between steps of 8.
const probe = (from) => Array.from({ length: 40 }, (_, i) => ({ at: from + 2 * Math.floor(i / 8), out: from + 2 * Math.floor(i / 8), bytes: 280, dropped: false }));

test('a probe is a burst, resends and keep-alives are not', () => {
  const alive = Array.from({ length: 30 }, (_, i) => ({ at: 4 * i, bytes: 60 }));
  const lone = Array.from({ length: 30 }, (_, i) => ({ at: 200 + 6 * i, bytes: 1200 }));
  const few = Array.from({ length: 19 }, () => ({ at: 500, bytes: 1200 }));
  assert.deepEqual(findBursts([...alive, ...lone, ...few, ...probe(1000)]), [{ from: 1000, to: 1008, packets: 40, bytes: 11200 }]);
});

test('late packets are found, and those a probe held up', () => {
  // Every 10 ms from 1000 ms on, across the sequence number's wraparound.
  const held = { 50: 2, 51: 0.5, 100: 3 };
  const wire = Array.from({ length: 200 }, (_, i) => {
    const at = 1000 + 10 * i + (held[i] ?? 0);
    return { seq: (65500 + i) % 65536, at, out: at + (i === 150 ? 40 : 5), dropped: false };
  });
  const s = lateness(wire, probe(1495), { skip: 10, frameMs: 10, startedAt: 1000 });
  assert.deepEqual([s.late, s.afterBurst, s.maxMs], [2, 1, 3]);
  assert.deepEqual(s.packets, [{ at: 0.502, ms: 2, burst: true }, { at: 1.003, ms: 3, burst: false }]);
  assert.deepEqual(s.bursts, [{ at: 0.495, ms: 8, packets: 40, bytes: 11200 }]);
  const out = lateness(wire, [], { skip: 10, frameMs: 10, startedAt: 1000, time: 'out' });
  assert.deepEqual([out.late, out.maxMs], [3, 35]);
  // What the relay dropped never came late.
  assert.equal(lateness(wire.with(50, { ...wire[50], dropped: true }), [], { skip: 10, frameMs: 10, startedAt: 1000 }).late, 1);
});

test('a packet left out of a pause makes none after it late', () => {
  const wire = Array.from({ length: 3000 }, (_, i) => ({ seq: i, at: 1000 + 10 * i + (i >= 1100 ? 10 : 0) + (i === 1500 ? 3 : 0), dropped: false }));
  const options = { skip: 0, frameMs: 10, startedAt: 1000 };
  assert.equal(lateness(wire, [], options).late, 1900);
  const s = lateness(wire, [], { ...options, clockAt: cardClock([{ from: 10, to: 12 }]) });
  assert.deepEqual([s.late, s.maxMs, s.packets[0].at], [1, 3, 15.013]);
});

test('a pause comes sooner on a fast clock', () => {
  // 200 ppm is 60 ms after 300 s.
  const pauses = [{ from: 300, to: 303 }];
  assert.equal(cardClock(pauses)(299.95), '0 29');
  assert.equal(cardClock(pauses, 200)(299.95), null);
  assert.equal(cardClock(pauses, -200)(300.05), '0 29');
});

test('changes of redundancy are read off the packets, and clicks near them counted', () => {
  const wire = [111, 111, 63, 63, 111].map((pt, i) => ({ pt, at: 1000 + 1000 * i }));
  const clicks = [1.4, 1.6, 2.5, 3, 4.6].map((at) => ({ at }));
  assert.deepEqual(redundancy(wire, clicks, 1000), { changes: [{ at: 2, on: true }, { at: 4, on: false }], clicksNear: 2 });
  assert.deepEqual(redundancy(wire.slice(0, 2), clicks, 1000), { changes: [], clicksNear: 0 });
});

test('a link rate may change', () => {
  assert.deepEqual(parseRate('0'), [[0, 0]]);
  const steps = parseRate('60000/68:8000/98:60000');
  assert.deepEqual([0, 67.9, 68, 97, 200].map((s) => rateAt(steps, s)), [60000, 60000, 8000, 8000, 60000]);
  for (const bad of ['x', '1000/5', '1000/5:x', '1000/5:1/5:2']) assert.throws(() => parseRate(bad), /no such rate/, bad);
});

test('the time to follow a link is read from the log', () => {
  const log = 'CEILING 27166666\nTARGET t=1.00 bps=27000000\nPLAY t=2.00\nTARGET t=81.50 bps=7000000\nSTATS t=91.0 loss=None bwe=Some(6500000) video_kbps=500\nTARGET t=101.25 bps=20000000\nTARGET t=103.50 bps=25000000\n';
  const { targets, reported } = estimates(log);
  assert.deepEqual(targets[0], { at: -1, bps: 27000000 });
  assert.equal(targets.length, 4);
  assert.deepEqual(reported, [{ at: 89, bps: 6500000 }]);
  const rate = parseRate('60000/68:8000/98:60000');
  const times = (targets, reported = []) => linkTimes({ targets, reported }, rate, { videoAt: 78, videoKbps: 20000 });
  assert.deepEqual(times(targets, reported), { cutS: 1.5, recoverS: 3.5, lowestBps: 6500000 });
  assert.deepEqual(times(targets.slice(0, 2)), { cutS: 1.5, recoverS: null, lowestBps: 7000000 });
  assert.deepEqual(times(targets.slice(0, 1)), { cutS: null, recoverS: 0, lowestBps: 27000000 });
  assert.deepEqual(linkTimes({ targets, reported }, parseRate('0'), { videoAt: 0, videoKbps: 20000 }), { cutS: null, recoverS: null, lowestBps: null });
});

test('recovery from a hiccup on a still picture counts from when the video returns', () => {
  const rate = parseRate('60000/28:250/30:60000');
  const targets = [[5, 27e6], [28.8, 3e6], [31, 5e6], [37.5, 26e6]].map(([at, bps]) => ({ at, bps }));
  // An estimate from before the hiccup is not its lowest.
  const reported = [[2, 100e3], [27, 27e6], [29, 200e3], [38, 26e6]].map(([at, bps]) => ({ at, bps }));
  const times = (videoAt) => linkTimes({ targets, reported }, rate, { videoAt, videoKbps: 20000 });
  assert.deepEqual([times(32).recoverS, times(32).lowestBps], [5.5, 200e3]);
  assert.equal(times(45).recoverS, 0, 'recovered before the video needed it');
});

test('a video that never came back took no less than one that came back late', () => {
  // The signal of 60 s that is scored ends at 68 s and its tail at 73.
  const rate = parseRate('20000/23:800/24.5:20000/38:800/39.5:20000/53:800/54.5:20000');
  const times = (backAt) => linkTimes({ targets: [{ at: 53.5, bps: 1e6 }, { at: backAt, bps: 20e6 }], reported: [] }, rate, { videoAt: 0, videoKbps: 8000, endAt: 73 });
  assert.deepEqual([times(71).recoverS, times(71).watchedS], [16.5, 18.5]);
  assert.deepEqual([times(73).recoverS, times(73).watchedS], [18.5, 18.5]);
  assert.deepEqual([times(73.5).recoverS, times(73.5).watchedS], [null, 18.5], 'after the end');
});

test('speeding up and slowing down add up, and are listed by when', () => {
  const s = statsDelta({}, { insertedSamplesForDeceleration: 300, removedSamplesForAcceleration: 200, jitterBufferEmittedCount: 1000, jitterBufferTargetDelay: 30 });
  assert.deepEqual([s.stretchedSamples, s.targetMs], [500, 30]);
  const second = (from, inserted, removed) => ({ from, to: from + 1, insertedSamplesForDeceleration: inserted, removedSamplesForAcceleration: removed });
  const rows = [second(6, 9, 9), second(8, 0, 0), second(9, 0, 200), second(10, 300, 0), second(12, 9, 9)];
  assert.deepEqual(stretches(rows, { from: 8, to: 12 }), [{ from: 9, to: 10, inserted: 0, removed: 200 }, { from: 10, to: 11, inserted: 300, removed: 0 }]);
});

test('statistics count from the end of the lead', () => {
  const s = statsDelta(
    { concealedSamples: 100, jitterBufferDelay: 10, jitterBufferEmittedCount: 1000 },
    { concealedSamples: 150, concealmentEvents: 2, jitterBufferDelay: 70, jitterBufferEmittedCount: 2000 },
  );
  assert.deepEqual([s.concealedSamples, s.concealmentEvents, s.packetsDiscarded, s.jitterBufferMs], [50, 2, 0, 60]);
});
