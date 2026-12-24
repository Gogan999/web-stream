import test from 'node:test';
import assert from 'node:assert/strict';
import { DiagLog, audioSample, diagEnabled, videoSample } from '../../js/diag.js';

const store = (v) => ({ getItem: () => v });

test('diag is on with ?diag or the stored flag', () => {
  assert.equal(diagEnabled(new URLSearchParams('diag'), store(null)), true);
  assert.equal(diagEnabled(new URLSearchParams('diag=0'), store('1')), false);
  assert.equal(diagEnabled(new URLSearchParams(''), store('1')), true);
  assert.equal(diagEnabled(new URLSearchParams(''), store(null)), false);
  assert.equal(diagEnabled(new URLSearchParams(''), { getItem: () => { throw new Error('blocked'); } }), false);
});

test('video samples keep only the counters, rounded', () => {
  const s = videoSample({ type: 'inbound-rtp', framesDecoded: 10, pliCount: 2, totalDecodeTime: 0.0123456, codecId: 'x' });
  assert.deepEqual(s, { framesDecoded: 10, pliCount: 2, totalDecodeTime: 0.0123 });
});

test('audio samples keep only the counters', () => {
  const s = audioSample({ type: 'inbound-rtp', concealmentEvents: 3, packetsLost: 0, audioLevel: 0.5 });
  assert.deepEqual(s, { concealmentEvents: 3, packetsLost: 0 });
});

test('held input is logged once at the start and then when it changes', () => {
  const log = new DiagLog();
  log.addHeldMotion();
  assert.equal(log.lines.length, 0, 'no input yet');
  let holds = 0;
  log.heldMotion = () => ({ mouse: { holds, heldMs: 0, maxMs: 0 } });
  log.addHeldMotion();
  log.addHeldMotion();
  holds = 1;
  log.addHeldMotion();
  log.stop();
  const held = log.lines.map((l) => l.split(' ').slice(2));
  assert.deepEqual(held.map(([kind]) => kind), ['input_held', 'input_held']);
  assert.deepEqual(held.map(([, json]) => JSON.parse(json).mouse.holds), [0, 1]);
});
