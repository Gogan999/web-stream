import test from 'node:test';
import assert from 'node:assert/strict';
import { blockOrder, outcome, parseArgs, stages, summaryLines, whyDropped, whyFailed } from '../hardware/connects.mjs';

test('options: defaults, values, and what is refused', () => {
  const o = parseArgs(['--out', 'x']);
  assert.deepEqual([o.connects, o.block, o.hold, o.away, o.gap, o.timeout, o.display], [100, 10, 2, 3, 17, 30, 2]);
  assert.deepEqual(o.armList, [{ name: 'base', args: [], env: {} }]);
  const p = parseArgs(['--out=x', '--connects', '20', '--arms=new=;old=|WS_G50_PARK=old', '--away', '0', '--host-arg', '--x=1', '--query=diag', '--settings', '{"fps":30}']);
  assert.deepEqual([p.connects, p.away, p.hostArgs, p.query, p.settings], [20, 0, ['--x=1'], 'diag', { fps: 30 }]);
  assert.deepEqual(p.armList[1].env, { WS_G50_PARK: 'old' });
  assert.deepEqual(parseArgs(['--summarize', 'd']).summarize, 'd'); // needs no --out
  for (const [args, why] of [
    [[], /--out/], [['--out'], /needs a value/], [['--out', 'x', '--connects', '1.5'], /whole number/], [['--out', 'x', '--block', '0'], /at least 1/],
    [['--out', 'x', '--gap', '-1'], /0 or more/], [['--out', 'x', '--timeout', '0'], /more than 0/], [['--out', 'x', '--bogus'], /unknown option/],
  ]) assert.throws(() => parseArgs(args), why);
});

test('blocks: every arm gets all its rounds, and the arms take turns at going first', () => {
  const blocks = blockOrder(parseArgs(['--out', 'x', '--connects', '25', '--block', '10', '--arms', 'a=;b=']));
  assert.deepEqual(blocks.map((b) => [b.arm.name, b.block, b.first, b.rounds]), [
    ['a', 1, 1, 10], ['b', 1, 1, 10], ['b', 2, 11, 10], ['a', 2, 11, 10], ['a', 3, 21, 5], ['b', 3, 21, 5],
  ]);
  assert.deepEqual(blockOrder(parseArgs(['--out', 'x', '--connects', '3'])).map((b) => b.rounds), [3]);
});

const state = (t, kind, s, pc = 0) => ({ t, pc, kind, state: s });
// A page that paired at 1000, streamed, disconnected at 5000 and connected again at 8000.
const twice = {
  clicks: [{ id: 'pair-start', t: 500 }, { id: 'pair-confirm', t: 1000 }, { id: 'connect', t: 5000 }, { id: 'connect', t: 8000 }],
  states: [
    state(1100, 'connection', 'new'), state(1150, 'ice', 'checking'), state(1200, 'ice', 'connected'), state(1250.04, 'connection', 'connected'),
    state(8050, 'connection', 'new', 1), state(8090, 'ice', 'completed', 1), state(8120, 'connection', 'connected', 1),
  ],
  shown: [1400, 1416, 4990, 8300.26, 8316], status: 'Connected', pairMessage: '', paired: true, live: true,
};

test('the times of an attempt run from its own click', () => {
  assert.deepEqual(stages(twice, 'pair-confirm'), { peerMs: 100, iceMs: 200, connectedMs: 250, firstFrameMs: 400 });
  assert.deepEqual(stages(twice, 'connect'), { peerMs: 50, iceMs: 90, connectedMs: 120, firstFrameMs: 300.3 });
  assert.deepEqual(stages({ ...twice, clicks: [] }, 'connect'), none);
  assert.deepEqual(stages(null, 'connect'), none);
});

// Paired at 0. The first connection never got through, and the page's own retry did.
const retried = {
  clicks: [{ id: 'pair-confirm', t: 0 }],
  states: [
    state(100, 'connection', 'new'), state(150, 'ice', 'checking'), state(16000, 'ice', 'failed'), state(16000, 'connection', 'failed'),
    state(16100, 'connection', 'new', 1), state(16150, 'ice', 'connected', 1), state(16200, 'connection', 'connected', 1),
  ],
  shown: [16400, 16416], status: 'Connected', pairMessage: '', paired: true, live: true,
};
const none = { peerMs: null, iceMs: null, connectedMs: null, firstFrameMs: null };

test('a connection that worked only on the page\'s own retry is a failure that recovered', () => {
  const worked = { peerMs: 16100, iceMs: 16150, connectedMs: 16200, firstFrameMs: 16400 };
  // Every time is of one connection.
  assert.deepEqual(stages(retried, 'pair-confirm'), worked);
  assert.deepEqual(stages(retried, 'pair-confirm', 0), { ...none, peerMs: 100 });
  // The host's exit after it worked is not why the first try failed.
  for (const hostExit of [null, 1]) {
    assert.deepEqual(outcome(retried, 'pair-confirm', { hostExit }), {
      ok: false, recovered: true, retries: 1, ...worked, stage: 'connection', detail: 'connection failed, ice failed',
    });
  }
  // The first one connected and showed something before it failed.
  const later = { ...retried, states: [...retried.states, state(200, 'connection', 'connected')].sort((a, b) => a.t - b.t), shown: [300, 316, 16400] };
  const { stage, detail, firstFrameMs } = outcome(later, 'pair-confirm');
  assert.deepEqual([stage, detail, firstFrameMs], ['stream', 'connection failed, ice failed; 2 pictures shown', 16400]);
});

test('an attempt that never worked is described by its first connection, and one that did has no stage', () => {
  const never = { ...retried, states: retried.states.slice(0, 5), shown: [], status: 'S' };
  assert.deepEqual(outcome(never, 'pair-confirm', { error: 'Timeout' }), {
    ok: false, retries: 1, ...none, peerMs: 100, stage: 'connection', detail: 'connection failed, ice failed; page says "S"',
  });
  assert.equal(outcome(never, 'pair-confirm', { error: 'Timeout', hostExit: 1 }).stage, 'host');
  // The connection of the attempt before it is not a retry.
  assert.deepEqual(outcome(twice, 'connect'), { ok: true, peerMs: 50, iceMs: 90, connectedMs: 120, firstFrameMs: 300.3 });
});

test('a stream that dropped is noticed while the button still says Disconnect', () => {
  assert.equal(whyDropped(twice, 'connect', 1), null);
  // The failure before the retry that worked is not a drop.
  assert.equal(whyDropped(retried, 'pair-confirm', 1), null);
  const then = (...more) => whyDropped({ ...twice, states: [...twice.states, ...more] }, 'connect', 1);
  assert.equal(then(state(9000, 'connection', 'disconnected', 1)), 'connection disconnected');
  assert.equal(then(state(9000, 'connection', 'disconnected', 1), state(9500, 'connection', 'connected', 1)), 'connection disconnected, connected');
  assert.equal(then(state(9000, 'connection', 'failed', 1), state(9100, 'connection', 'new', 2), state(9200, 'connection', 'connected', 2)), 'connection failed, new, connected');
  assert.equal(then(state(9100, 'connection', 'new', 2)), 'connection new');
  // The page could not be read when the attempt ended: a retry shows all the same.
  assert.equal(whyDropped(retried, 'pair-confirm', undefined), 'connection new, failed, new, connected');
  assert.equal(whyDropped({ ...twice, live: false, status: 'Connection failed' }, 'connect', 1), 'Connection failed');
  assert.equal(whyDropped(null, 'connect', 1), 'the page is gone');
});

test('how far a failed attempt got', () => {
  const page = { clicks: [{ id: 'pair-confirm', t: 0 }], states: [], shown: [], status: 'S', pairMessage: '', paired: true };
  const why = (more, opts) => whyFailed({ ...page, ...more }, 'pair-confirm', opts);
  assert.deepEqual(why({}, { hostExit: 101 }), { stage: 'host', detail: 'the host exited (101)' });
  assert.deepEqual(whyFailed(null, 'pair-confirm', { error: 'crashed' }), { stage: 'page', detail: 'crashed' });
  assert.deepEqual(why({ paired: false, pairMessage: 'Wrong code' }), { stage: 'pairing', detail: 'Wrong code' });
  // Failed before the code was even entered: only the error knows.
  assert.deepEqual(why({ paired: false, clicks: [] }, { error: 'no code' }), { stage: 'pairing', detail: 'no code' });
  assert.deepEqual(why({}), { stage: 'signaling', detail: 'page says "S"' });
  const offered = [state(1, 'connection', 'new'), state(2, 'ice', 'checking')];
  assert.deepEqual(why({ states: offered }), { stage: 'connection', detail: 'connection new, ice checking; page says "S"' });
  const connected = [...offered, state(3, 'connection', 'connected')];
  assert.equal(why({ states: connected }).stage, 'picture');
  assert.deepEqual(why({ states: connected, shown: [9, 10] }), { stage: 'stream', detail: '2 pictures shown; page says "S"' });
});

test('a failed reconnect is not described by the connection before it', () => {
  const again = { ...twice, states: twice.states.filter((s) => s.t <= 8050), shown: twice.shown.filter((t) => t < 8000), status: 'S' };
  assert.deepEqual(whyFailed(again, 'connect'), { stage: 'connection', detail: 'connection new, ice new; page says "S"' });
  assert.equal(whyFailed({ ...again, states: twice.states.filter((s) => s.t < 8000), paired: false }, 'connect').stage, 'signaling');
});

test('the summary: failures by stage, and times over the attempts that worked only', () => {
  const ok = (round, ms, more = {}) => ({ arm: 'new', kind: 'connect', block: 1, round, ok: true, peerMs: ms, iceMs: ms, connectedMs: ms, firstFrameMs: ms, video: 'opened', ...more });
  const rows = [
    ok(1, 100), ok(2, 300, { dropped: 'Connection failed', video: null }), ok(3, 200),
    { arm: 'new', kind: 'connect', block: 1, round: 4, ok: false, stage: 'picture', detail: 'why', firstFrameMs: 9999 },
    ok(1, 50, { kind: 'reconnect', video: 'parked' }),
    { arm: 'old', kind: 'reconnect', block: 1, round: 1, ok: false, stage: 'host', detail: 'gone' },
  ];
  const lines = summaryLines(rows);
  const has = (s) => assert.ok(lines.includes(s), `${JSON.stringify(s)} is not in\n${lines.join('\n')}`);
  has('\nnew connect: 1 of 4 failed');
  has('  failed at: picture 1');
  has('    block 1 round 4: picture: why');
  has('  worked, then dropped: 1 (Connection failed 1)');
  has('  firstFrameMs   200 [100-300], p95 300');
  has("  host's video: opened 2, unknown 1");
  has('\nnew reconnect: 0 of 1 failed (under 95.0%, 95% confidence)');
  has('\nold reconnect: 1 of 1 failed');
  has("  host's video: n/a");
  // 100 without a failure: 1 - 0.05^(1/100).
  assert.equal(summaryLines(Array.from({ length: 100 }, (_, i) => ok(i, 1)))[0], '\nnew connect: 0 of 100 failed (under 3.0%, 95% confidence)');
  assert.deepEqual(summaryLines([]), []);
  // One that recovered is a failure: no bound, a line of its own, and its times stay out.
  const again = summaryLines([ok(1, 100), { ...ok(2, 16000), ...outcome(retried, 'pair-confirm') }]);
  assert.deepEqual(again.slice(0, 4), [
    '\nnew connect: 1 of 2 failed', '  failed at: connection 1', "  of these, worked on the page's own retry: 1",
    '    block 1 round 2: connection: connection failed, ice failed (recovered)',
  ]);
  assert.ok(again.includes('  connectedMs    100 [100-100], p95 100'));
  assert.ok(!again.join('\n').includes('confidence'));
  assert.ok(!lines.join('\n').includes('own retry'));
});
