// The trackpad's buttons (js/pad.js): what is held and by whom, what a tap is, and where they go.
import test from 'node:test';
import assert from 'node:assert/strict';
import { LEAST_PAD_PX, MouseButtons, Taps, padBars } from '../../js/pad.js';

const NONE = { top: 0, right: 0, bottom: 0, left: 0 };

function buttons() {
  const sent = [];
  const shown = [];
  const held = new MouseButtons((b, down) => sent.push(`${down ? '+' : '-'}${b}`), (b, down) => shown.push(`${down ? '+' : '-'}${b}`));
  return { held, take: () => sent.splice(0), shown: () => shown.splice(0) };
}

test('a mouse button goes down with the finger and up with it, each on its own', () => {
  const { held, take } = buttons();
  held.press(0, 1);
  held.press(2, 2);
  assert.deepEqual(take(), ['+0', '+2']);
  held.lift(1);
  assert.deepEqual(take(), ['-0']);
  held.lift(1);
  held.lift(9);
  assert.deepEqual(take(), []);
  held.lift(2);
  assert.deepEqual(take(), ['-2']);
});

test('two holders press once, and the last one lets go: a tap on the pad does not end a drag', () => {
  const { held, take, shown } = buttons();
  held.press(0, 1);
  held.press(0, 'gesture');
  held.release(0, 'gesture');
  assert.deepEqual(take(), ['+0']);
  held.release(0, 'gesture');
  held.press(0, 2);
  held.lift(1);
  assert.deepEqual(take(), []);
  held.lift(2);
  assert.deepEqual(take(), ['-0']);
  assert.deepEqual(shown(), ['+0', '-0']);
});

test('letting go releases every button once, and the fingers still down hold nothing', () => {
  const { held, take } = buttons();
  held.press(0, 1);
  held.press(0, 2);
  held.press(2, 3);
  held.letGo();
  assert.deepEqual(take(), ['+0', '+2', '-0', '-2']);
  for (const finger of [1, 2, 3]) held.lift(finger);
  assert.deepEqual(take(), []);
  held.press(0, 1);
  assert.deepEqual(take(), ['+0']);
});

test('whether anyone else holds a button: a finger on it, not the pad\'s own drag', () => {
  const { held } = buttons();
  assert.equal(held.heldWithout('gesture'), false);
  held.press(0, 'gesture');
  assert.equal(held.heldWithout('gesture'), false);
  held.press(0, 1);
  assert.equal(held.heldWithout('gesture'), true);
  held.lift(1);
  held.press(2, 1);
  assert.equal(held.heldWithout('gesture'), true);
  held.forget();
  assert.equal(held.heldWithout('gesture'), false);
});

test('once the PC let go of everything nothing more is sent, but the buttons look released', () => {
  const { held, take, shown } = buttons();
  held.press(0, 1);
  shown();
  take();
  held.forget();
  held.lift(1);
  assert.deepEqual(take(), []);
  assert.deepEqual(shown(), ['-0']);
});

test('a tap counts as the finger lifts, not after it slid away or was cancelled', () => {
  const taps = new Taps();
  taps.start(1, 'mute', 100, 100);
  assert.equal(taps.end(1, 105, 104, 0), 'mute');
  assert.equal(taps.end(1, 105, 104, 0), null, 'once');
  taps.start(1, 'mute', 100, 100);
  assert.equal(taps.end(1, 140, 100, 0), null, 'slid away');
  taps.start(1, 'mute', 100, 100);
  taps.cancel(1);
  assert.equal(taps.end(1, 100, 100, 0), null, 'cancelled');
  taps.start(1, 'mute', 100, 100);
  taps.forget();
  assert.equal(taps.end(1, 100, 100, 5000), null, 'the PC is gone');
  assert.equal(taps.stands('mute', 5010), false, 'nor does its click count');
  assert.equal(taps.stands('mute', 6000), true);
  taps.start(1, 'mute', 100, 100);
  assert.equal(taps.end(1, 100, 100, 7000), 'mute', 'the next tap does');
  taps.start(1, 'mute', 100, 100);
  taps.start(2, 'next', 200, 100);
  taps.spend(2);
  taps.spend(9);
  assert.equal(taps.end(2, 200, 100, 8000), null);
  assert.equal(taps.stands('next', 8010), false);
  assert.equal(taps.end(1, 100, 100, 8000), 'mute');
  // Two fingers on two keys.
  taps.start(1, 'mute', 100, 100);
  taps.start(2, 'next', 200, 100);
  assert.equal(taps.end(2, 200, 100, 0), 'next');
  assert.equal(taps.end(1, 100, 100, 0), 'mute');
});

test('the click after a tap is not another one; a screen reader\'s stands by itself', () => {
  const taps = new Taps();
  assert.equal(taps.stands('mute', 1000), true);
  taps.start(1, 'mute', 0, 0);
  taps.end(1, 0, 0, 1000);
  assert.equal(taps.stands('mute', 1010), false);
  assert.equal(taps.stands('next', 1010), true);
  assert.equal(taps.stands('mute', 1500), true);
  taps.start(1, 'mute', 0, 0);
  taps.end(1, 90, 0, 2000);
  assert.equal(taps.stands('mute', 2010), false, 'nor is one after a finger that slid back');
});

test('upright the media keys are above the mouse buttons, sideways between them where they fit', () => {
  const at = (width, height, safe = NONE) => padBars({ width, height, safe, upright: height > width });
  assert.deepEqual(at(390, 844), { look: 'two', button: 72, bottom: 8, height: 144, pad: 700 });
  assert.equal(at(320, 568).look, 'two');
  assert.deepEqual(at(844, 390), { look: 'one', button: 56, bottom: 8, height: 72, pad: 318 });
  assert.equal(at(667, 375).look, 'one');
  assert.equal(at(568, 320).look, 'one');
  assert.equal(at(500, 320).look, 'two');
  assert.equal(at(568, 320, { ...NONE, left: 47, right: 47 }).look, 'two', 'the notch takes its part');
  // Above the home indicator.
  assert.deepEqual(at(390, 844, { ...NONE, top: 47, bottom: 34 }), { look: 'two', button: 72, bottom: 34, height: 170, pad: 627 });
});

test('with the keyboard open the media keys go, and the mouse buttons once the pad would be under 120 px', () => {
  const typing = (height, more = {}) => padBars({ width: 390, height, safe: { ...NONE, top: 47, bottom: 34 }, upright: true, windowHeight: 844, ...more });
  assert.deepEqual(typing(508), { look: 'buttons', button: 56, bottom: 8, height: 72, pad: 389 });
  const least = 47 + LEAST_PAD_PX + 72;
  assert.equal(typing(least).look, 'buttons');
  assert.deepEqual(typing(least - 1), { look: null, button: 56, bottom: 8, height: 0, pad: LEAST_PAD_PX + 71 });
  // The extra keys take their part of the pad.
  assert.equal(typing(508, { keys: 316 }).look, 'buttons');
  assert.equal(typing(508, { keys: 317 }).look, null);
  // The toolbars of a browser are no keyboard.
  assert.equal(typing(764).look, 'two');
  assert.equal(typing(763).look, 'buttons');
  assert.equal(typing(700, { windowTop: 100 }).look, 'two');
});
