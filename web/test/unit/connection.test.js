import test from 'node:test';
import assert from 'node:assert/strict';
import { stageView, phaseOf, UNSURE } from '../../js/connection.js';

const PC = { name: 'MOCK-PC' };
const view = (state, opts) => stageView(state, { ...PC, ...opts });

test('a session status puts the page in a phase', () => {
  assert.equal(phaseOf({ state: 'connecting', code: null }), 'connecting');
  assert.equal(phaseOf({ state: 'connecting', code: 'reconnecting' }), 'reconnecting');
  assert.equal(phaseOf({ state: 'connecting', code: 'interrupted' }), 'interrupted');
  assert.equal(phaseOf({ state: 'connected' }), 'connected');
  assert.equal(phaseOf({ state: 'failed', code: 'bye:replaced' }), 'failed');
});

test('every state without a picture has a title and one next step', () => {
  const steps = {
    idle: ['Connect', 'connect'],
    connecting: ['Cancel', 'disconnect'],
    interrupted: ['Disconnect', 'disconnect'],
    reconnecting: ['Disconnect', 'disconnect'],
    connected: ['Disconnect', 'disconnect'],
    checking: ['Cancel', 'disconnect'],
    unreachable: ['Try again', 'retry'],
    unpaired: ['Pair this browser', 'pair'],
    failed: ['Connect again', 'connect'],
  };
  for (const [phase, [action, act]] of Object.entries(steps)) {
    const v = view({ phase });
    assert.ok(v.title, phase);
    assert.deepEqual([v.action, v.act], [action, act], phase);
  }
});

test('a trackpad has no picture to wait for, but says when its PC is away or too old', () => {
  assert.equal(view({ phase: 'connected' }, { pad: true }), null);
  assert.deepEqual(view({ phase: 'reconnecting' }, { pad: true }), view({ phase: 'reconnecting' }));
  const old = view({ phase: 'failed', code: 'pad-unsupported', raw: 'x' }, { pad: true });
  assert.deepEqual([old.title, old.detail, old.action, old.act], ["This PC can't be used as a trackpad yet", 'Update web-stream on that PC.', 'Show screen instead', 'screen']);
});

test('the message goes once the picture is live, and only then', () => {
  assert.equal(view({ phase: 'connected' }, { picture: true }), null);
  // A frozen frame behind a lost connection is not a live picture.
  assert.match(view({ phase: 'reconnecting' }, { picture: true }).title, /Trying again/);
});

test('each way of failing says its own thing and what to do', () => {
  const codes = ['bye:replaced', 'bye:host_shutdown', 'bye:revoked', 'bye:something_new', 'unreachable', 'signaling', 'lost', 'host-error', 'error'];
  const views = codes.map((code) => view({ phase: 'failed', code, raw: 'raw words' }));
  for (const v of views) {
    assert.match(v.detail, /[Cc]onnect again/i);
    assert.equal(v.raw, 'raw words');
    assert.doesNotMatch(`${v.title} ${v.detail}`, /or not paired/);
  }
  assert.equal(new Set(views.map((v) => v.title)).size, codes.length);
  assert.deepEqual(view({ phase: 'failed', code: 'bye:hostShutdown' }), view({ phase: 'failed', code: 'bye:host_shutdown' }));
});

test('an unreachable PC is something to check, with the certificate only for another PC', () => {
  assert.match(view({ phase: 'unreachable' }).detail, /on and that this device is on the same network or tunnel\.$/);
  assert.match(view({ phase: 'unreachable' }, { remote: true }).detail, /certificate/);
});

test('an interruption is waited out, not retried', () => {
  assert.match(view({ phase: 'interrupted' }).title, /Waiting for it to return/);
  assert.doesNotMatch(view({ phase: 'interrupted' }).title, /again/);
});

test('failures shown after the PC answered do not ask whether it is on', () => {
  for (const code of ['signaling', 'lost']) {
    const { detail } = view({ phase: 'failed', code });
    assert.match(detail, /^The PC answers/);
    assert.doesNotMatch(detail, /is on\b/);
  }
});

test("the PC's own error is read out with what to do", () => {
  const { announce } = view({ phase: 'failed', code: 'host-error', raw: 'Host error: no encoder' });
  assert.match(announce, /Host error: no encoder\. Connect again/);
});

test('with several PCs, Connect names the one it means', () => {
  assert.equal(view({ phase: 'idle' }, { several: true }).action, 'Connect to MOCK-PC');
});

test('progress within a state is not announced', () => {
  assert.equal(view({ phase: 'checking' }).announce, '');
  assert.equal(view({ phase: 'connected' }).announce, undefined);
  assert.equal(view({ phase: 'idle' }).announce, 'Not connected');
});

test('only failures that may be an unreachable or forgetful PC are checked', () => {
  assert.deepEqual([...UNSURE].sort(), ['lost', 'signaling', 'unreachable']);
});
