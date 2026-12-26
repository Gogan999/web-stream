// The page (js/main.js) on a phone, opened from a pairing link while its PC is off. One page, whose
// tests run in order.
import test from 'node:test';
import assert from 'node:assert/strict';
import { hidUsage } from '../../js/keymap.js';
import { SENTINEL } from '../../js/softkeys.js';
import { HOME, LINK, openPage } from '../lib/fake-page.js';

const page = await openPage({ url: `${HOME}/#pair=${LINK}`, pcs: {}, touch: true });
page.$('video').autoplayBlocked = true;

// Keys sent since the last look, as '+A' for a press and '-A' for a release.
const codes = ['ControlLeft', 'Tab', 'KeyV', 'KeyH', 'KeyI'];
const keys = () => page.takeInput().filter((m) => m.type === 'key')
  .map((m) => (m.down ? '+' : '-') + codes.find((c) => hidUsage(c) === m.usage));
// The list's entries on offer, and whether they can be pressed.
const entries = () => page.$('menu').querySelectorAll('button').filter((b) => !b.hidden).map((b) => (b.disabled ? `(${b.textContent})` : b.textContent));
// Picks an entry of the menu button's list, as a tap does.
async function pick(id) {
  await page.click('menu-button');
  assert.equal(page.has('menu-open'), true);
  await page.click(id);
}
const keyButton = (name) => page.$('keys').querySelector(`button[data-key="${name}"]`);

test('the link leaves the address bar before anything else', () => {
  assert.deepEqual(page.addresses, ['/']);
});

test('a PC that is off is said to be, and Try again finds it once it is back', async () => {
  assert.equal(page.text('stage-title'), "Can't reach pc.local:8443");
  assert.equal(page.text('connect-big'), 'Try again');
  assert.equal(page.sockets.length, 0);
  await page.click('connect-big');
  assert.equal(page.text('stage-title'), "Can't reach pc.local:8443");
  page.pcs[HOME] = { paired: true };
  await page.click('connect-big');
  assert.equal(page.sockets.length, 1);
  await page.goLive();
  assert.equal(page.$('stage-connect').hidden, true);
});

test('the gestures are explained with the first picture, once per device', async () => {
  assert.equal(page.$('gesture-card').hidden, false);
  assert.equal(page.text('gesture-title'), 'Trackpad gestures');
  assert.equal(page.storage.get('ws-gestures-seen'), '1');
  await page.click('gesture-ok');
  assert.equal(page.$('gesture-card').hidden, true);
  await page.click('connect');
  await page.click('connect');
  await page.goLive();
  assert.equal(page.$('gesture-card').hidden, true);
});

test('sound the browser held back starts with the first tap', () => {
  assert.equal(page.$('video').muted, true);
  page.$('stage').fire('pointerup', { pointerType: 'touch' });
  assert.equal(page.$('video').muted, false);
});

test('the on-screen keyboard types on the host', async () => {
  await pick('kbd-toggle');
  assert.equal(page.has('menu-open'), false);
  assert.equal(page.document.activeElement.id, 'kbd-input');
  page.takeInput();
  await page.type('kbd-input', `${SENTINEL}hi`);
  assert.deepEqual(keys(), ['+KeyH', '-KeyH', '+KeyI', '-KeyI']);
  await page.type('kbd-input', `${SENTINEL}é`);
  assert.deepEqual(page.takeInput(), [{ type: 'text', text: 'é' }], 'no key makes this one on every layout');
  await page.click('menu-button');
  assert.notEqual(page.document.activeElement.id, 'kbd-input', 'the list closes the keyboard');
  await page.click('menu-button');
  assert.equal(page.has('menu-open'), false);
  assert.equal(page.document.activeElement.id, 'menu-button');
});

test('the list offers what the page can do now, and does not change while it is open', async () => {
  const usual = ['Keyboard', 'Extra keys', 'Esc', 'Fullscreen', 'Settings'];
  assert.deepEqual(entries(), usual);
  await page.click('menu-button');
  await page.host({ type: 'capabilities', clipboard: true });
  assert.deepEqual(entries(), usual, 'Paste waits');
  await page.click('menu-button');
  assert.deepEqual(entries(), ['Keyboard', 'Extra keys', 'Esc', 'Paste', 'Fullscreen', 'Settings']);
  await page.click('menu-button');
  await page.host({ type: 'capabilities', clipboard: false });
  assert.deepEqual(entries(), ['Keyboard', 'Extra keys', 'Esc', '(Paste)', 'Fullscreen', 'Settings']);
  await page.click('menu-button');
  assert.deepEqual(entries(), usual);
});

test('the list is a panel: one at a time, no keys to the host, Esc and Ctrl+Alt+Shift+B', async () => {
  await page.click('more-toggle');
  page.takeInput();
  await page.hotkey('KeyB');
  assert.deepEqual([page.has('menu-open'), page.has('more-open')], [true, false]);
  assert.equal(page.document.activeElement.id, 'kbd-toggle', 'the first entry');
  page.window.fire('keydown', { code: 'KeyA', key: 'a' });
  page.window.fire('keyup', { code: 'KeyA', key: 'a' });
  assert.deepEqual(page.takeInput(), [{ type: 'release-all' }]);
  page.document.activeElement.fire('keydown', { key: 'Tab', shiftKey: true });
  assert.equal(page.document.activeElement.id, 'touch-settings');
  page.document.activeElement.fire('keydown', { key: 'Tab' });
  assert.equal(page.document.activeElement.id, 'kbd-toggle');
  await page.hotkey('KeyB');
  assert.equal(page.has('menu-open'), false);
  assert.equal(page.document.activeElement.id, 'stage');
  await page.click('menu-button');
  await page.click('more-toggle');
  assert.deepEqual([page.has('menu-open'), page.has('more-open')], [false, true]);
  await page.click('more-toggle');
  await page.click('menu-button');
  page.document.body.fire('keydown', { key: 'Escape' });
  assert.equal(page.has('menu-open'), false);
  assert.equal(page.document.activeElement.id, 'menu-button');
});

test('Esc from the list presses it on the host', async () => {
  await page.click('menu-button');
  page.takeInput();
  await page.click('touch-esc');
  const usage = hidUsage('Escape');
  assert.deepEqual(page.takeInput(), [{ type: 'key', usage, down: true }, { type: 'key', usage, down: false }]);
  assert.equal(page.has('menu-open'), false);
  assert.equal(page.document.activeElement.id, 'menu-button');
});

test('a held Ctrl in the key row applies to the next key, then lets go', async () => {
  await pick('keys-toggle');
  assert.equal(page.$('keys').hidden, false);
  assert.equal(page.document.activeElement.id, 'menu-button');
  page.takeInput();
  keyButton('ControlLeft').fire('pointerdown', { pointerType: 'touch' });
  assert.equal(keyButton('ControlLeft').getAttribute('aria-pressed'), 'true');
  keyButton('Tab').fire('pointerdown', { pointerType: 'touch' });
  assert.deepEqual(keys(), ['+ControlLeft', '+Tab', '-Tab', '-ControlLeft']);
  assert.equal(keyButton('ControlLeft').getAttribute('aria-pressed'), 'false');
  await pick('keys-toggle');
  assert.equal(page.$('keys').hidden, true);
});

test('Paste shares the clipboard first, or types it when the host does not take it', async () => {
  await page.host({ type: 'capabilities', clipboard: true });
  assert.equal(page.$('touch-paste').hidden, false);
  await pick('touch-paste');
  assert.equal(page.document.activeElement.id, 'menu-button');
  assert.equal(page.text('status'), 'Allow clipboard access to paste');
  page.clipboard = 'hello';
  await page.click('menu-button');
  page.takeInput();
  await page.click('touch-paste');
  assert.equal(page.last('setClipboard').text, 'hello');
  assert.deepEqual(keys(), [], 'not before the host has it');
  await page.host({ type: 'clipboardSet', ok: true });
  assert.deepEqual(keys(), ['+ControlLeft', '+KeyV', '-KeyV', '-ControlLeft']);
  page.clipboard = 'typed';
  await page.click('menu-button');
  page.takeInput();
  await page.click('touch-paste');
  await page.host({ type: 'clipboardSet', ok: false });
  assert.deepEqual(page.takeInput(), [{ type: 'text', text: 'typed' }]);
});

test('a tap leaves the focus where it was; a keyboard or a screen reader gets the first control', async () => {
  const finger = { pointerType: 'touch', pointerId: 7 };
  const button = page.$('menu-button');
  const inside = (panel) => page.$(panel).contains(page.document.activeElement);
  // Presses the button, opens the list with what follows, and says whether the focus went in.
  const opens = async (...before) => {
    page.$('stage').focus();
    button.fire('pointerdown', finger);
    for (const step of before) await step();
    await page.click('menu-button');
    const went = inside('menu');
    page.document.body.fire('keydown', { key: 'Escape' });
    await page.clock.advance(1000);
    return went;
  };
  const lifted = () => page.document.body.fire('pointerup', finger);
  assert.equal(await opens(lifted), false, 'a tap');
  // Presses that gave no click: the next one is not theirs.
  assert.equal(await opens(lifted, () => page.clock.advance(1000)), true, 'after a finger that slid off');
  assert.equal(await opens(() => button.fire('pointercancel', finger)), true, 'after a cancelled touch');
  assert.equal(await opens(() => page.document.body.fire('pointerup', { ...finger, pointerId: 8 }), () => page.clock.advance(1000)), false, "another finger's lift is not its own");

  await page.click('menu-button');
  page.$('touch-settings').fire('pointerdown', finger);
  page.$('touch-settings').fire('pointerup', finger);
  await page.click('touch-settings');
  assert.deepEqual([page.has('more-open'), inside('more')], [true, false], 'Settings with a tap');
  await page.click('more-toggle');
  await page.clock.advance(1000);
  await pick('touch-settings');
  assert.equal(page.document.activeElement.dataset.jump, 'set-display', 'Settings without a pointer');
  page.document.activeElement.fire('keydown', { key: 'Escape' });
  assert.equal(page.document.activeElement.id, 'menu-button');
});

test('a press on the button or an entry takes no focus, which would close the keyboard', () => {
  for (const id of ['menu-button', 'kbd-toggle', 'menu']) {
    for (const ev of ['pointerdown', 'mousedown']) assert.equal(page.$(id).fire(ev, { pointerType: 'touch' }).defaultPrevented, true, `${ev} on ${id}`);
    page.$(id).fire('pointercancel', { pointerType: 'touch' });
  }
});

test('with the list open, what types goes grey while the connection is away and when it ends', async () => {
  const all = ['Keyboard', 'Extra keys', 'Esc', 'Paste', 'Fullscreen', 'Settings'];
  const greyed = (n) => all.map((name, i) => (i < n ? `(${name})` : name));
  await page.click('menu-button');
  assert.deepEqual(entries(), all);
  page.peer.setState('disconnected');
  await page.clock.advance(2000);
  assert.deepEqual(entries(), greyed(3), 'interrupted');
  page.peer.setState('connected');
  await page.settle();
  assert.deepEqual(entries(), all, 'back');
  page.peer.setState('failed');
  await page.settle();
  assert.match(page.text('stage-title'), /Trying again/);
  assert.deepEqual(entries().slice(0, 3), greyed(3).slice(0, 3), 'reconnecting');
  await page.click('connect');
  assert.deepEqual(entries(), greyed(4), 'ended');
  assert.equal(page.has('menu-open'), true);
  await page.click('menu-button');
  assert.deepEqual(entries(), ['Fullscreen', 'Settings']);
  await page.click('connect');
  await page.goLive();
  await page.host({ type: 'capabilities', clipboard: true });
  assert.deepEqual(entries(), all);
});

test('a tap clicks where it lands in Direct mode', async () => {
  assert.equal(page.text('mouse-label'), 'Trackpad');
  await page.click('mouse-toggle');
  assert.equal(page.text('mouse-label'), 'Direct');
  assert.equal(page.text('gesture-head'), 'Touch gestures (Direct)');
  page.takeInput();
  const finger = { pointerType: 'touch', pointerId: 1, clientX: 640, clientY: 180 };
  page.$('video').fire('pointerdown', finger);
  page.$('video').fire('pointerup', finger);
  const [at, press, release] = page.takeInput();
  assert.deepEqual([at.type, at.x, at.y], ['mouse-abs', 32768, 16384]);
  assert.deepEqual([press, release], [{ type: 'mouse-button', button: 0, down: true }, { type: 'mouse-button', button: 0, down: false }]);
});

test('where fullscreen is refused the page fills the window itself, with Settings in reach', async () => {
  page.document.fullscreenRefused = true;
  await pick('touch-fullscreen');
  assert.equal(page.has('fake-fs'), true);
  assert.equal(page.has('immersive'), true);
  assert.equal(page.text('touch-fullscreen'), 'Exit fullscreen');
  await pick('touch-settings');
  assert.equal(page.has('menu-open'), false);
  assert.equal(page.has('more-open'), true);
  // The scrim closes it when the finger comes up, so that the tap ends on nothing below.
  page.$('scrim').fire('pointerdown', { pointerType: 'touch', pointerId: 3 });
  await page.settle();
  assert.equal(page.has('more-open'), true);
  page.$('scrim').fire('pointerup', { pointerType: 'touch', pointerId: 3 });
  await page.settle();
  assert.equal(page.has('more-open'), false);
  // So does the menu button, which stays in sight.
  await pick('touch-settings');
  assert.equal(page.$('menu-button').getAttribute('aria-label'), 'Close settings');
  await page.click('menu-button');
  assert.deepEqual([page.has('more-open'), page.has('menu-open')], [false, false]);
  assert.equal(page.$('menu-button').getAttribute('aria-label'), 'Menu');
  assert.equal(page.document.activeElement.id, 'menu-button');
  await pick('touch-fullscreen');
  assert.equal(page.has('immersive'), false);
});

test('a page zoomed by the browser lets go of the host; a keyboard over it shrinks it', () => {
  const view = page.window.visualViewport;
  page.takeInput();
  view.scale = 2;
  view.fire('resize');
  assert.equal(page.has('page-zoomed'), true);
  assert.deepEqual(page.takeInput(), [{ type: 'release-all' }]);
  const finger = { pointerType: 'touch', pointerId: 1, clientX: 640, clientY: 180 };
  page.$('video').fire('pointerdown', finger);
  page.$('video').fire('pointerup', finger);
  assert.deepEqual(page.takeInput(), [], 'touches move the page now');
  Object.assign(view, { scale: 1, height: 400 });
  view.fire('resize');
  assert.equal(page.has('page-zoomed'), false);
  assert.equal(page.document.documentElement.style['--app-height'], '400px');
  view.height = 720;
  view.fire('resize');
  assert.equal(page.document.documentElement.style['--app-height'], '');
});
