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
  page.$('kbd-toggle').fire('pointerdown', { pointerType: 'touch' });
  await page.click('kbd-toggle');
  assert.equal(page.document.activeElement.id, 'kbd-input');
  assert.equal(page.$('kbd-toggle').getAttribute('aria-pressed'), 'true');
  page.takeInput();
  await page.type('kbd-input', `${SENTINEL}hi`);
  assert.deepEqual(keys(), ['+KeyH', '-KeyH', '+KeyI', '-KeyI']);
  await page.type('kbd-input', `${SENTINEL}é`);
  assert.deepEqual(page.takeInput(), [{ type: 'text', text: 'é' }], 'no key makes this one on every layout');
  page.$('kbd-toggle').fire('pointerdown', { pointerType: 'touch' });
  await page.click('kbd-toggle');
  assert.equal(page.$('kbd-toggle').getAttribute('aria-pressed'), 'false');
});

test('a held Ctrl in the key row applies to the next key, then lets go', async () => {
  await page.click('keys-toggle');
  assert.equal(page.$('keys').hidden, false);
  page.takeInput();
  keyButton('ControlLeft').fire('pointerdown', { pointerType: 'touch' });
  assert.equal(keyButton('ControlLeft').getAttribute('aria-pressed'), 'true');
  keyButton('Tab').fire('pointerdown', { pointerType: 'touch' });
  assert.deepEqual(keys(), ['+ControlLeft', '+Tab', '-Tab', '-ControlLeft']);
  assert.equal(keyButton('ControlLeft').getAttribute('aria-pressed'), 'false');
  await page.click('keys-toggle');
  assert.equal(page.$('keys').hidden, true);
});

test('Paste shares the clipboard first, or types it when the host does not take it', async () => {
  await page.host({ type: 'capabilities', clipboard: true });
  assert.equal(page.$('touch-paste').hidden, false);
  await page.click('touch-paste');
  assert.equal(page.text('status'), 'Allow clipboard access to paste');
  page.clipboard = 'hello';
  page.takeInput();
  await page.click('touch-paste');
  assert.equal(page.last('setClipboard').text, 'hello');
  assert.deepEqual(keys(), [], 'not before the host has it');
  await page.host({ type: 'clipboardSet', ok: true });
  assert.deepEqual(keys(), ['+ControlLeft', '+KeyV', '-KeyV', '-ControlLeft']);
  page.clipboard = 'typed';
  await page.click('touch-paste');
  await page.host({ type: 'clipboardSet', ok: false });
  assert.deepEqual(page.takeInput(), [{ type: 'text', text: 'typed' }]);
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
  await page.click('touch-fullscreen');
  assert.equal(page.has('fake-fs'), true);
  assert.equal(page.has('immersive'), true);
  assert.equal(page.text('touch-fullscreen'), 'Exit');
  await page.click('touch-settings');
  assert.equal(page.has('more-open'), true);
  // The scrim closes it when the finger comes up, so that the tap ends on nothing below.
  page.$('scrim').fire('pointerdown', { pointerType: 'touch', pointerId: 3 });
  await page.settle();
  assert.equal(page.has('more-open'), true);
  page.$('scrim').fire('pointerup', { pointerType: 'touch', pointerId: 3 });
  await page.settle();
  assert.equal(page.has('more-open'), false);
  await page.click('touch-fullscreen');
  assert.equal(page.has('immersive'), false);
  assert.equal(page.$('touch-settings').hidden, true);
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
