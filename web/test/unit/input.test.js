import test from 'node:test';
import assert from 'node:assert/strict';
import { videoPoint, wheelToDelta, HoldCounter, InputCapture } from '../../js/input.js';
import { decode } from '../../js/protocol.js';
import { Session, CHANNELS, INPUT_RT_MAX_BUFFERED } from '../../js/session.js';

test('videoPoint maps through letterboxing', () => {
  // 16:9 video in a 1000x1000 box: picture is 1000x562.5, top bar 218.75.
  const rect = { left: 0, top: 0, width: 1000, height: 1000 };
  assert.equal(videoPoint(500, 100, rect, 1920, 1080), null, 'in the black bar');
  const p = videoPoint(500, 500, rect, 1920, 1080);
  assert.ok(Math.abs(p.x - 0.5) < 1e-9 && Math.abs(p.y - 0.5) < 1e-9);
  const c = videoPoint(0, 218.75, rect, 1920, 1080);
  assert.ok(Math.abs(c.x) < 1e-9 && Math.abs(c.y) < 1e-9);
  assert.equal(videoPoint(1, 1, rect, 0, 0), null);
});

test('wheel converts to WHEEL_DELTA with Windows sign', () => {
  assert.deepEqual(wheelToDelta({ deltaMode: 0, deltaX: 0, deltaY: 100 }), { dx: 0, dy: -120 });
  assert.deepEqual(wheelToDelta({ deltaMode: 1, deltaX: 3, deltaY: -3 }), { dx: 120, dy: 120 });
});

import { defaultDeviceName } from '../../js/pairing.js';
test('device name from user agent', () => {
  assert.equal(defaultDeviceName('Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0 Safari/537.36'), 'Chrome on Windows');
  assert.equal(defaultDeviceName('Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 Chrome/141.0 Safari/537.36 Edg/141.0'), 'Edge on macOS');
  assert.equal(defaultDeviceName('Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0 Mobile Safari/537.36'), 'Chrome on Android');
  assert.equal(defaultDeviceName('Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1'), 'Safari on iPhone');
});

import { pairingError } from '../../js/pairing.js';
test('pairing error messages', () => {
  assert.match(pairingError(403, { error: 'pairing_closed' }), /Press "Pair a device" on the host/);
  assert.match(pairingError(423, { error: 'locked' }), /Pair a device/);
  assert.match(pairingError(409, { error: 'busy' }), /Another device is pairing right now; try again in a minute/);
  assert.match(pairingError(410, {}), /Request code/);
  assert.match(pairingError(404), /Pairing failed \(404\)/);
  assert.match(pairingError(500), /Can't reach the PC \(500\)/);
});

import { pictureScale } from '../../js/input.js';
test('touch points clamp to the picture; trackpad scale is picture pixels per CSS pixel', () => {
  const rect = { left: 0, top: 0, width: 1000, height: 1000 };
  assert.deepEqual(videoPoint(500, 100, rect, 1920, 1080, true), { x: 0.5, y: 0 });
  assert.equal(pictureScale(rect, 1920, 1080), 1.92);
  assert.equal(pictureScale(rect, 0, 0), 1);
});

test('without a picture a finger moves the pointer by the speed chosen, and nothing is played', () => {
  const sent = [];
  const pressed = [];
  let speed = 2;
  const video = { videoWidth: 0, videoHeight: 0, paused: true, play: () => assert.fail('there is nothing to play'), getBoundingClientRect: () => ({ left: 0, top: 0, width: 390, height: 844 }) };
  const session = { sendInput: (_label, buf) => { sent.push(decode(buf)); return true; }, canSend: () => false, motionFull: () => true };
  const ic = new InputCapture({ session, video, stage: {}, pad: { speed: () => speed, button: (...b) => pressed.push(b) } });
  ic.touchMove(10, 4);
  assert.deepEqual(ic.motion, { dx: 20, dy: 8, abs: null });
  speed = 1.5;
  // What is less than a pixel waits for the next move.
  ic.touchMove(1, 1);
  ic.touchMove(1, 1);
  assert.deepEqual(ic.motion, { dx: 23, dy: 11, abs: null });
  ic.onTouchDown(1, 100, 100, 0);
  ic.onTouchUp(1, 50);
  clearTimeout(ic.holdTimer);
  clearTimeout(ic.slideTimer);
  assert.deepEqual(pressed[0], [0, true], 'its buttons are shared with those on the screen');
  assert.ok(sent.every((m) => m.type !== 'mouse-button'));
});

test('absolute points leave out bars the host drew for a display of another shape', async () => {
  const { videoPoint, pictureRect } = await import('../../js/input.js');
  // A 21:9 display streamed at 1920x1080: the host fits 2560x1080 into 1920x810, centred.
  const display = { width: 2560, height: 1080 };
  assert.deepEqual(pictureRect(1920, 1080, display), { x: 0, y: 134, width: 1920, height: 810 });
  const rect = { left: 0, top: 0, width: 1920, height: 1080 };
  assert.deepEqual(videoPoint(960, 134, rect, 1920, 1080, false, display), { x: 0.5, y: 0 });
  assert.equal(videoPoint(960, 100, rect, 1920, 1080, false, display), null);
  assert.deepEqual(pictureRect(1920, 1080, { width: 3840, height: 2160 }), { x: 0, y: 0, width: 1920, height: 1080 });
});

test('nothing is active while page UI blocks input, even with the pointer on the stream', () => {
  let blocked = false;
  const ic = new InputCapture({ session: {}, video: {}, stage: {}, blocked: () => blocked });
  Object.defineProperty(ic, 'locked', { value: false });
  ic.touchActive = true;
  assert.equal(ic.active, true);
  blocked = true;
  assert.equal(ic.active, false);
});

test('the auto-repeat of an Esc whose press was not the host\'s stays here', () => {
  const sent = [];
  const ic = new InputCapture({ session: { sendInput: (_, buf) => sent.push(buf) }, video: {}, stage: {} });
  Object.defineProperty(ic, 'active', { get: () => true });
  const esc = (repeat) => ({ code: 'Escape', key: 'Escape', repeat, preventDefault() {}, stopPropagation() {} });
  ic.onKey(esc(true), true);
  assert.equal(sent.length, 0);
  ic.onKey(esc(false), true);
  ic.onKey(esc(true), true);
  assert.equal(sent.length, 2, 'a held Esc pressed on the stream repeats');
});

test('the auto-repeat of the key that pressed a button of the page stays here', () => {
  const sent = [];
  let blocked = true;
  const ic = new InputCapture({ session: { sendInput: (_, buf) => sent.push(buf) }, video: {}, stage: {}, blocked: () => blocked });
  Object.defineProperty(ic, 'locked', { value: true });
  const key = (code, repeat = false) => ({ code, key: code, repeat, preventDefault() {}, stopPropagation() {} });
  for (const code of ['Enter', 'NumpadEnter', 'Space']) {
    blocked = true;
    ic.onKey(key(code), true);
    // The press closed the panel.
    blocked = false;
    ic.onKey(key(code, true), true);
    ic.onKey(key(code, true), true);
    ic.onKey(key(code), false);
    assert.equal(sent.length, 0, code);
    ic.onKey(key(code), true);
    ic.onKey(key(code, true), true);
    ic.onKey(key(code), false);
    assert.equal(sent.splice(0).length, 3, `${code} pressed on the stream repeats`);
    // As before, one the host was made to let go of comes back with its repeats.
    ic.onKey(key(code), true);
    ic.heldKeys.clear();
    ic.onKey(key(code, true), true);
    ic.onKey(key(code), false);
    assert.equal(sent.splice(0).length, 3, `${code} after letting go of everything`);
  }
});

test('holds count each wait once, and one still going on up to now', () => {
  const h = new HoldCounter();
  h.note(false, 0);
  assert.deepEqual(h.totals(5), { holds: 0, heldMs: 0, maxMs: 0 });
  h.note(true, 10);
  h.note(true, 20);
  assert.deepEqual(h.totals(25), { holds: 1, heldMs: 15, maxMs: 15 });
  h.note(false, 40);
  h.note(false, 50);
  h.note(true, 100);
  h.note(false, 110);
  assert.deepEqual(h.totals(500), { holds: 2, heldMs: 40, maxMs: 30 });
});

test('motion is counted as held only while the open channel is over its limit', () => {
  const session = new Session({ signalUrl: 'ws://host/ws', video: {} });
  const channel = { readyState: 'open', bufferedAmount: 0, sent: 0, send() { this.sent++; } };
  const ic = new InputCapture({ session, video: {}, stage: {} });
  const flush = () => { ic.motion.dx += 1; ic.flushMotion(); };
  flush();
  assert.equal(ic.heldMotion().mouse.holds, 0, 'no channel is not a hold');
  session.channels[CHANNELS.INPUT_RT] = channel;
  channel.bufferedAmount = INPUT_RT_MAX_BUFFERED;
  flush();
  assert.equal(channel.sent, 1, 'at the limit it still goes');
  channel.bufferedAmount = INPUT_RT_MAX_BUFFERED + 1;
  flush();
  flush();
  assert.equal(channel.sent, 1);
  assert.equal(ic.heldMotion().mouse.holds, 1);
  assert.notEqual(ic.mouseHolds.since, null);
  channel.bufferedAmount = 0;
  ic.flushMotion();
  assert.equal(channel.sent, 2);
  assert.equal(ic.mouseHolds.since, null);
  assert.equal(ic.heldMotion().mouse.holds, 1);
  assert.equal(ic.heldMotion().pads.holds, 0);
  // Motion that adds up to nothing while it waits has nothing left to wait for.
  channel.bufferedAmount = INPUT_RT_MAX_BUFFERED + 1;
  flush();
  assert.equal(ic.heldMotion().mouse.holds, 2);
  ic.motion.dx -= 1;
  ic.flushMotion();
  assert.equal(ic.mouseHolds.since, null);
});
