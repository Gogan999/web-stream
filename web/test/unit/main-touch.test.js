// The page (js/main.js) on a phone, opened from a pairing link while its PC is off. One page, whose
// tests run in order.
import test from 'node:test';
import assert from 'node:assert/strict';
import { hidUsage } from '../../js/keymap.js';
import { SENTINEL } from '../../js/softkeys.js';
import { FakeResizeObserver } from '../lib/fake-dom.js';
import { HOME, LINK, openPage } from '../lib/fake-page.js';

const page = await openPage({ url: `${HOME}/#pair=${LINK}`, pcs: {}, touch: true });
page.$('video').autoplayBlocked = true;

// Keys sent since the last look, as '+A' for a press and '-A' for a release.
const codes = ['ControlLeft', 'Tab', 'KeyV', 'KeyH', 'KeyI'];
const keys = () => page.takeInput().filter((m) => m.type === 'key')
  .map((m) => (m.down ? '+' : '-') + codes.find((c) => hidUsage(c) === m.usage));
// The list's entries on offer, and whether they can be pressed.
const entries = () => page.$('menu').querySelectorAll('button, select').filter((b) => !b.hidden)
  .map((b) => [b, b.tagName === 'SELECT' ? b.getAttribute('aria-label') : b.textContent]).map(([b, name]) => (b.disabled ? `(${name})` : name));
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
  // Asked again for so long first (main-opening.test.js).
  await page.clock.advance(7000);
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
  await pick('connect');
  assert.equal(page.has('menu-open'), false);
  await page.click('connect-big');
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
  const usual = ['Disconnect', 'Keyboard', 'Extra keys', 'Esc', 'Display', 'Touch: Trackpad', 'Mic', 'Trackpad only', 'Fullscreen', 'Settings'];
  const sharing = (paste, send) => usual.toSpliced(4, 0, paste, send);
  assert.deepEqual(entries(), usual);
  await page.click('menu-button');
  await page.host({ type: 'capabilities', clipboard: true });
  assert.deepEqual(entries(), usual, 'Paste waits');
  await page.click('menu-button');
  assert.deepEqual(entries(), sharing('Paste', 'Send clipboard'));
  await page.click('menu-button');
  await page.host({ type: 'capabilities', clipboard: false });
  assert.deepEqual(entries(), sharing('(Paste)', '(Send clipboard)'));
  await page.click('menu-button');
  assert.deepEqual(entries(), usual);
});

test('the list is a panel: one at a time, no keys to the host, Esc and Ctrl+Alt+Shift+B', async () => {
  await page.click('more-toggle');
  page.takeInput();
  await page.hotkey('KeyB');
  assert.deepEqual([page.has('menu-open'), page.has('more-open')], [true, false]);
  assert.equal(page.document.activeElement.id, 'kbd-toggle', 'the first entry, not Disconnect');
  page.window.fire('keydown', { code: 'KeyA', key: 'a' });
  page.window.fire('keyup', { code: 'KeyA', key: 'a' });
  assert.deepEqual(page.takeInput(), [{ type: 'release-all' }]);
  page.$('connect').focus();
  page.document.activeElement.fire('keydown', { key: 'Tab', shiftKey: true });
  assert.equal(page.document.activeElement.id, 'touch-settings');
  page.document.activeElement.fire('keydown', { key: 'Tab' });
  assert.equal(page.document.activeElement.id, 'connect');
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
  assert.equal(page.text('message-line'), 'Allow clipboard access to paste');
  assert.equal(page.text('status'), 'Connected', 'the head line is about the connection');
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
  const finger = { pointerType: 'touch', pointerId: 7, clientX: 0, clientY: 0 };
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
  const slid = () => button.fire('pointermove', { ...finger, clientX: 11, clientY: 0 });
  assert.equal(await opens(lifted), false, 'a tap');
  // Presses that gave no click: the next one is not theirs.
  assert.equal(await opens(slid, lifted, () => page.clock.advance(1000)), true, 'after a finger that slid off');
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
  // A screen reader's click can count a press.
  await page.click('menu-button');
  page.$('touch-settings').fire('click', { detail: 1 });
  await page.settle();
  assert.equal(page.document.activeElement.dataset.jump, 'set-display', 'Settings from a screen reader');
  page.document.activeElement.fire('keydown', { key: 'Escape' });
});

test('a second press where the button was closes the list, whatever is there by then', async () => {
  FakeResizeObserver.resized(page.$('stage'));
  // Where the button is on this stage.
  const spot = { pointerId: 7, clientX: 1242, clientY: 493 };
  const press = (id, { pointerType = 'touch', at = spot } = {}) => {
    const el = page.$(id);
    const down = el.fire('pointerdown', { ...at, pointerType });
    el.fire('pointerup', { ...at, pointerType });
    const end = el.fire('touchend');
    return down.defaultPrevented && end.defaultPrevented;
  };
  // Without a click for the first, as after a finger that rests on the picture.
  const open = async () => {
    press('menu-button');
    await page.click('menu-button');
    assert.equal(page.has('menu-open'), true);
  };
  const live = () => assert.equal(page.text('status'), 'Connected');
  for (const id of ['connect', 'touch-settings', 'display-quick']) {
    await open();
    assert.equal(press(id), true, `${id}: the browser does nothing of its own`);
    assert.equal(page.has('menu-open'), false, id);
    // Safari may send the click to what was under the finger, although it is gone.
    await page.click(id);
    assert.deepEqual([page.has('menu-open'), page.has('more-open')], [false, false], id);
    live();
  }
  // A mouse does it with its click.
  await open();
  press('connect', { pointerType: 'mouse' });
  assert.equal(page.has('menu-open'), true);
  await page.click('connect');
  assert.equal(page.has('menu-open'), false);
  live();
  // A finger that slides away chooses nothing.
  await open();
  page.$('connect').fire('pointerdown', { ...spot, pointerType: 'touch' });
  page.$('connect').fire('pointerup', { ...spot, clientY: 480, pointerType: 'touch' });
  await page.click('connect');
  assert.equal(page.has('menu-open'), true);
  live();
  await page.click('menu-button');

  // The second counts from the list's last move.
  const stage = page.$('stage');
  await open();
  await page.clock.advance(900);
  stage.clientHeight = 480;
  FakeResizeObserver.resized(stage);
  await page.clock.advance(900);
  press('connect');
  await page.click('connect');
  assert.equal(page.has('menu-open'), false, '1.8 s after it was opened');
  live();
  stage.clientHeight = 720;
  FakeResizeObserver.resized(stage);

  // Pressed elsewhere it works at once, and from then on so does the spot.
  await open();
  press('mouse-toggle', { at: { ...spot, clientX: 1242 - 23 } });
  await page.click('mouse-toggle');
  assert.equal(page.text('mouse-toggle'), 'Touch: Direct');
  press('mouse-toggle');
  await page.click('mouse-toggle');
  assert.equal(page.text('mouse-toggle'), 'Touch: Trackpad');
  await page.click('menu-button');
  // So it does in a list that has not moved for a second.
  await open();
  await page.clock.advance(1000);
  press('touch-settings');
  await page.click('touch-settings');
  assert.equal(page.has('more-open'), true);
  await page.click('more-close');
  await page.clock.advance(1000);
});

test('a press on the button or an entry takes no focus, which would close the keyboard', () => {
  for (const id of ['menu-button', 'menu-help', 'kbd-toggle', 'menu']) {
    for (const ev of ['pointerdown', 'mousedown']) assert.equal(page.$(id).fire(ev, { pointerType: 'touch' }).defaultPrevented, true, `${ev} on ${id}`);
    page.$(id).fire('pointercancel', { pointerType: 'touch' });
  }
});

test('with the list open, what types goes grey while the connection is away and when it ends', async () => {
  const all = ['Disconnect', 'Keyboard', 'Extra keys', 'Esc', 'Paste', 'Send clipboard', 'Display', 'Touch: Trackpad', 'Mic', 'Trackpad only', 'Fullscreen', 'Settings'];
  const typing = all.map((name, i) => (i >= 1 && i <= 3 ? `(${name})` : name));
  await page.click('menu-button');
  assert.deepEqual(entries(), all);
  page.peer.setState('disconnected');
  await page.settle();
  // Nothing covers the picture for so short a drop, but the list says it.
  assert.equal(page.$('stage-connect').hidden, true);
  assert.deepEqual([page.$('menu-head').contains(page.$('status')), page.text('status')], [true, 'Connection interrupted…']);
  assert.deepEqual(entries(), all);
  await page.clock.advance(2000);
  assert.deepEqual(entries(), typing, 'interrupted');
  page.peer.setState('connected');
  await page.settle();
  assert.deepEqual(entries(), all, 'back');
  page.peer.setState('failed');
  await page.settle();
  assert.match(page.text('stage-title'), /Trying again/);
  assert.deepEqual(entries().slice(0, 4), typing.slice(0, 4), 'reconnecting');
  await page.click('connect-big');
  assert.deepEqual(entries(), all.map((name) => (['Fullscreen', 'Settings'].includes(name) ? name : `(${name})`)), 'ended');
  assert.equal(page.has('menu-open'), true);
  await page.click('menu-button');
  assert.deepEqual(entries(), ['Fullscreen', 'Settings']);
  await page.click('connect-big');
  assert.deepEqual(entries(), ['Disconnect', 'Fullscreen', 'Settings'], 'connecting');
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
  page.clipboard = null;
  await pick('touch-paste');
  assert.equal(page.$('message-line').hidden, false);
  assert.equal(page.text('message-line'), 'Allow clipboard access to paste');
  assert.equal(page.text('announce'), 'Allow clipboard access to paste');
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
  // So does its own button, and Files has one too.
  await pick('touch-settings');
  await page.click('more-close');
  assert.equal(page.has('more-open'), false);
  assert.equal(page.document.activeElement.id, 'menu-button', 'back to what opened it');
  await page.click('files-toggle');
  assert.equal(page.has('files-open'), true);
  await page.click('files-close');
  assert.equal(page.has('files-open'), false);
  await pick('touch-fullscreen');
  assert.equal(page.has('immersive'), false);
});

test('the menu button acts as the finger lifts, once, whether a click follows or not', async () => {
  const button = page.$('menu-button');
  const finger = { pointerType: 'touch', pointerId: 7, clientX: 100, clientY: 100 };
  const tap = () => { for (const ev of ['pointerdown', 'pointerup', 'lostpointercapture']) button.fire(ev, finger); };
  tap();
  assert.equal(page.has('menu-open'), true, 'no click yet');
  await page.click('menu-button');
  assert.equal(page.has('menu-open'), true, 'and none left for it to do');
  await page.click('menu-button');
  assert.equal(page.has('menu-open'), false, 'the next one is its own');
  // A tap that brings no click, and another right after it.
  tap();
  tap();
  assert.equal(page.has('menu-open'), false);
  tap();
  assert.equal(page.has('menu-open'), true);
  // Gone without a lift or a cancel, the finger does nothing and the next one counts.
  button.fire('pointerdown', finger);
  button.fire('lostpointercapture', finger);
  assert.equal(page.has('menu-open'), true);
  tap();
  assert.equal(page.has('menu-open'), false);
  await page.clock.advance(1000);
});

test('focus given back after a tap is quiet until a key is pressed or the focus goes', async () => {
  const button = page.$('menu-button');
  const finger = { pointerType: 'touch', pointerId: 7, clientX: 100, clientY: 100 };
  const tap = (el) => { for (const ev of ['pointerdown', 'pointerup']) el.fire(ev, finger); };
  const quiet = () => [page.document.activeElement === button, button.classList.has('quiet'), button.classList.has('keyed')];
  page.$('stage').focus();
  tap(button);
  tap(button);
  assert.deepEqual(quiet(), [true, true, false], 'closed by a tap');
  button.fire('blur');
  assert.deepEqual(quiet(), [true, true, false], 'the app was away for a while');
  button.fire('keydown', { key: 'Shift' });
  assert.deepEqual(quiet(), [true, false, true], 'a key');
  tap(button);
  assert.deepEqual(quiet(), [true, true, false], 'a finger again');
  tap(button);
  page.$('stage').focus();
  assert.deepEqual(quiet(), [false, false, false], 'the focus went on');
  // Opened and closed with a keyboard.
  button.focus();
  button.fire('keydown', { key: 'Enter' });
  await page.click('menu-button');
  page.document.activeElement.fire('keydown', { key: 'Escape' });
  assert.deepEqual(quiet(), [true, false, true]);
  await page.clock.advance(1000);
});

test('the menu button counts as unused 3 s after its last use', async () => {
  const button = page.$('menu-button');
  await page.click('menu-button');
  await page.click('menu-button');
  await page.clock.advance(2999);
  assert.equal(button.classList.has('idle'), false);
  await page.clock.advance(1);
  assert.equal(button.classList.has('idle'), true);
  button.fire('pointerdown', { pointerType: 'touch', pointerId: 7, clientX: 9, clientY: 9 });
  assert.equal(button.classList.has('idle'), false);
  button.fire('pointercancel', { pointerType: 'touch', pointerId: 7 });
  // Closing the list is a use too, however it is closed.
  await page.click('menu-button');
  await page.clock.advance(4000);
  assert.equal(button.classList.has('idle'), true);
  page.document.body.fire('keydown', { key: 'Escape' });
  assert.equal(button.classList.has('idle'), false);
  // It comes back from behind Settings and Files at full strength.
  for (const panel of ['more', 'files']) {
    await page.click(`${panel}-toggle`);
    await page.clock.advance(4000);
    assert.equal(button.classList.has('idle'), true);
    await page.click(`${panel}-close`);
    assert.equal(button.classList.has('idle'), false, panel);
  }
});

test('a drag opens nothing and is kept, apart from the stream settings; Reset forgets it', async () => {
  const button = page.$('menu-button');
  const at = (x, y, pointerId = 7) => ({ pointerType: 'touch', pointerId, clientX: x, clientY: y });
  const settings = page.storage.get('ws-stream-settings');
  FakeResizeObserver.resized(page.$('stage'));
  // The stage is 1280 by 720 here, and the button starts at 1242,493.
  const still = button.style.transform;
  assert.match(still, /^translate\(/);
  button.fire('pointerdown', at(1240, 490));
  button.fire('pointermove', at(1231, 490));
  assert.equal(button.style.transform, still, '9 px');
  button.fire('pointermove', at(200, 357));
  button.fire('pointerdown', at(5, 5, 8));
  button.fire('pointermove', at(1200, 5, 8));
  button.fire('pointerup', at(1200, 5, 8));
  assert.equal(page.has('menu-open'), false, 'a second finger is not heard');
  button.fire('pointerup', at(200, 357));
  await page.click('menu-button');
  assert.equal(page.has('menu-open'), false, 'nor the click after a drag');
  assert.deepEqual(page.saved('ws-ui'), { v: 1, button: { upright: null, sideways: { side: 'left', y: 0.5 } }, seen: { button: true, handle: false } });
  assert.equal(page.storage.get('ws-stream-settings'), settings);
  await page.click('menu-side');
  assert.deepEqual(page.saved('ws-ui').button.sideways, { side: 'right', y: (493 - 30) / 660 });
  button.fire('pointerdown', at(1240, 490));
  button.fire('pointermove', at(1240, 200));
  button.fire('pointerup', at(1240, 200));
  await page.clock.advance(1000);
  assert.notEqual(button.style.transform, still);
  await page.click('reset-settings');
  assert.deepEqual(page.saved('ws-ui').button, { upright: null, sideways: null });
  assert.equal(button.style.transform, still, 'at once');
});

test('a drag cut short by a key, a shortcut or a click leaves the button at its side', async () => {
  const button = page.$('menu-button');
  const at = (x, y) => ({ pointerType: 'touch', pointerId: 7, clientX: x, clientY: y });
  const cut = async (name, how) => {
    button.fire('pointerdown', at(1240, 490));
    button.fire('pointermove', at(700, 350));
    assert.equal(button.classList.has('drag'), true, name);
    await how();
    assert.equal(button.classList.has('drag'), false, name);
    assert.match(button.style.transform, /^translate\(1220px, /, name);
    assert.equal(page.saved('ws-ui').button.sideways.side, 'right', name);
    const { transform } = button.style;
    button.fire('pointermove', at(300, 200));
    assert.equal(button.style.transform, transform, `${name}: the finger has lost it`);
  };
  const end = async () => {
    button.fire('pointerup', at(300, 200));
    await page.clock.advance(1000);
  };
  await cut('a key', () => button.fire('keydown', { key: 'a' }));
  button.fire('pointerup', at(300, 200));
  await page.click('menu-button');
  assert.equal(page.has('menu-open'), false, 'the click after it is the drag\'s');
  await page.clock.advance(1000);
  await cut('the shortcut', () => page.hotkey('KeyB'));
  assert.equal(page.has('menu-open'), true);
  // An entry pressed while the finger is still down.
  page.$('kbd-toggle').fire('pointerdown', { ...at(1000, 300), pointerId: 8 });
  page.$('kbd-toggle').fire('pointercancel', { ...at(1000, 300), pointerId: 8 });
  page.document.body.fire('keydown', { key: 'Escape' });
  await end();
  await cut('a click by script', () => page.click('menu-button'));
  assert.equal(page.has('menu-open'), false);
  await end();
});

test('the button is awake again when the picture goes and when it comes', async () => {
  const button = page.$('menu-button');
  await page.clock.advance(4000);
  assert.equal(button.classList.has('idle'), true);
  await page.click('connect');
  assert.equal(button.classList.has('idle'), false, 'gone');
  await page.clock.advance(4000);
  assert.equal(button.classList.has('idle'), true);
  await page.click('connect-big');
  await page.goLive();
  assert.equal(button.classList.has('idle'), false, 'back');
});

test('Files is in the list with its count, and goes back to what opened the list', async () => {
  await page.host({ type: 'fileOffer', id: 5, name: 'notes.txt', size: 3 });
  await page.clock.advance(16);
  await page.click('menu-button');
  assert.ok(entries().includes('Files (1)'), entries().join());
  await page.click('files-toggle');
  assert.deepEqual([page.has('menu-open'), page.has('files-open')], [false, true]);
  assert.equal(page.document.activeElement.id, 'files-close', 'without a pointer');
  await page.click('files-close');
  assert.equal(page.document.activeElement.id, 'menu-button');
});

test('Mic, the touch mode and the display leave the list open, to see the result', async () => {
  await page.click('menu-button');
  await page.click('mic-toggle');
  assert.equal(page.$('mic-toggle').getAttribute('aria-pressed'), 'true');
  await page.click('mic-toggle');
  await page.click('mouse-toggle');
  assert.equal(page.text('mouse-toggle'), 'Touch: Direct');
  await page.click('mouse-toggle');
  await page.choose('display-quick', '1');
  assert.deepEqual(page.last('selectDisplay'), { type: 'selectDisplay', id: 1 });
  assert.equal(page.has('menu-open'), true);
  // Its own menu needs the press that is kept from everything else there.
  assert.equal(page.$('display-quick').fire('pointerdown', { pointerType: 'touch', pointerId: 7 }).defaultPrevented, false);
  page.$('display-quick').fire('pointercancel', { pointerType: 'touch', pointerId: 7 });
  await page.click('menu-button');
});

test('text the PC copied waits in the list for the click, which says it was copied', async () => {
  await page.host({ type: 'capabilities', clipboard: true });
  const { clipboard } = navigator;
  const { writeText } = clipboard;
  clipboard.writeText = async () => { throw new Error('NotAllowedError'); };
  await page.host({ type: 'clipboard', text: 'from the PC' });
  await page.click('menu-button');
  assert.ok(entries().includes('Copy from PC'), entries().join());
  clipboard.writeText = writeText;
  page.$('clipboard').fire('pointerdown', { pointerType: 'touch', pointerId: 7 });
  await page.settle();
  page.$('clipboard').fire('pointerup', { pointerType: 'touch', pointerId: 7 });
  await page.click('clipboard');
  assert.equal(page.clipboard, 'from the PC');
  assert.equal(page.text('message-line'), "Copied the host's clipboard");
  assert.equal(page.text('clipboard'), 'Send clipboard');
  await page.clock.advance(1000);
});

test('dots on the button: the microphone is on, a file or copied text waits', async () => {
  const dots = () => [page.$('menu-button').getAttribute('aria-label'), !page.$('mic-dot').hidden, !page.$('wait-dot').hidden];
  const offer = async (id) => {
    await page.host({ type: 'fileOffer', id, name: 'notes.txt', size: 3 });
    await page.clock.advance(16);
  };
  assert.deepEqual(dots(), ['Menu', false, false], 'Files has shown its file');
  await page.click('mic-toggle');
  assert.deepEqual(dots(), ['Menu, microphone on', true, false]);
  await offer(6);
  assert.deepEqual(dots(), ['Menu, microphone on, file waiting', true, true]);
  const { clipboard } = navigator;
  const { writeText } = clipboard;
  clipboard.writeText = async () => { throw new Error('NotAllowedError'); };
  await page.host({ type: 'clipboard', text: 'more from the PC' });
  assert.deepEqual(dots(), ['Menu, microphone on, file waiting, copied text waiting', true, true]);
  clipboard.writeText = writeText;
  await page.click('clipboard');
  assert.deepEqual(dots(), ['Menu, microphone on, file waiting', true, true], 'copied');
  await page.click('files-toggle');
  assert.deepEqual(dots(), ['Menu, microphone on', true, false], 'seen');
  await offer(7);
  await page.click('files-close');
  assert.deepEqual(dots(), ['Menu, microphone on', true, false], 'came while Files was open');
  await offer(8);
  assert.equal(dots()[2], true);
  await page.host({ type: 'fileWithdrawn', id: 8 });
  await page.clock.advance(16);
  assert.equal(dots()[2], false, 'taken back');
  page.peer.setState('disconnected');
  await page.settle();
  assert.equal(dots()[1], true, 'an interruption leaves it on');
  page.peer.setState('connected');
  await page.settle();
  await page.click('mic-toggle');
  assert.deepEqual(dots(), ['Menu', false, false]);
  // The PC ends the session.
  await page.click('mic-toggle');
  await offer(9);
  assert.deepEqual(dots(), ['Menu, microphone on, file waiting', true, true]);
  await page.host({ type: 'bye', reason: 'host_shutdown' });
  await page.clock.advance(16);
  assert.deepEqual(dots(), ['Menu', false, false]);
  await page.click('connect-big');
  await page.goLive();
  assert.deepEqual(dots(), ['Menu, microphone on', true, false], 'on again with the connection');
  await page.click('mic-toggle');
  // The PC offers its files again, under the same ids.
  await offer(7);
  assert.deepEqual(dots(), ['Menu', false, false], 'seen before the reconnect');
  await offer(9);
  assert.equal(dots()[2], true, 'not seen yet');
  await page.host({ type: 'fileWithdrawn', id: 9 });
  await offer(10);
  assert.equal(dots()[2], true, 'a new one');
  await page.host({ type: 'fileWithdrawn', id: 10 });
  await page.clock.advance(16);
});

test('without a connection the button waits at the top right; its own place is kept', async () => {
  const button = page.$('menu-button');
  const at = (x, y) => ({ pointerType: 'touch', pointerId: 7, clientX: x, clientY: y });
  const PARKED = 'translate(1228px, 20px)';
  const live = button.style.transform;
  assert.notEqual(live, PARKED);
  const places = page.storage.get('ws-ui');
  for (const state of ['disconnected', 'failed']) {
    page.peer.setState(state);
    await page.clock.advance(2100);
    FakeResizeObserver.resized(page.$('stage'));
    assert.equal(button.style.transform, live, state);
  }
  await page.goLive();
  await page.click('connect');
  assert.equal(button.style.transform, PARKED);
  assert.equal(button.classList.has('glide'), true, 'seen to go there');
  // It can be dragged out of the way, and goes back.
  button.fire('pointerdown', at(1250, 42));
  button.fire('pointermove', at(300, 400));
  assert.notEqual(button.style.transform, PARKED);
  button.fire('pointerup', at(300, 400));
  await page.clock.advance(1000);
  assert.equal(button.style.transform, PARKED);
  assert.equal(page.storage.get('ws-ui'), places);
  await page.click('connect-big');
  assert.equal(button.style.transform, PARKED, 'connecting');
  // Under a finger as the connection comes up.
  button.fire('pointerdown', at(1250, 42));
  button.fire('pointermove', at(300, 400));
  const { transform } = button.style;
  await page.goLive();
  assert.equal(button.style.transform, transform, 'it stays with the finger');
  button.fire('pointerup', at(300, 400));
  await page.clock.advance(1000);
  assert.equal(button.style.transform, live);
  assert.equal(page.storage.get('ws-ui'), places);

  // Under a resting finger too, also when that is no tap in the end.
  for (const end of ['pointercancel', 'pointerup']) {
    await page.click('connect');
    await page.click('connect-big');
    button.fire('pointerdown', at(1250, 42));
    await page.goLive();
    FakeResizeObserver.resized(page.$('stage'));
    assert.equal(button.style.transform, PARKED, `held, then ${end}`);
    button.fire(end, at(1250, 42));
    if (end === 'pointerup') {
      assert.deepEqual([page.has('menu-open'), button.style.transform], [true, PARKED], 'the list opens where it was pressed');
      button.click();
      await page.click('menu-button');
      assert.equal(page.has('menu-open'), false);
    }
    assert.equal(button.style.transform, live, end);
  }
});

test('back in the app after the connection has died, the button waits for the new one in its own place', async () => {
  const at = () => page.$('menu-button').style.transform;
  const PARKED = 'translate(1228px, 20px)';
  const live = at();
  const show = async (visible) => {
    page.document.hidden = !visible;
    page.document.fire('visibilitychange');
    await page.settle();
  };
  const die = async () => {
    await show(false);
    await page.host({ type: 'bye', reason: 'host_shutdown' });
    FakeResizeObserver.resized(page.$('stage'));
    assert.equal(at(), live, 'while the page is hidden');
    await show(true);
    assert.equal(page.text('stage-title'), 'Connecting to pc.local:8443…');
    assert.equal(at(), live, 'connecting again');
  };
  await die();
  await page.goLive();
  assert.equal(at(), live);
  // Cancelled, or failed.
  await die();
  await page.click('connect-big');
  assert.equal(at(), PARKED, 'cancelled');
  await page.click('connect-big');
  assert.equal(at(), PARKED, 'connecting by hand');
  await page.goLive();
  assert.equal(at(), live);
  await die();
  page.socket.refuse();
  await page.settle();
  assert.equal(at(), PARKED, 'failed');
  // Back again it stays there until there is a connection, instead of going to and fro.
  await show(false);
  await show(true);
  assert.equal(at(), PARKED);
  await page.goLive();
  assert.equal(at(), live);
  // Shown again with nothing to connect to.
  await show(false);
  await page.click('connect');
  assert.equal(at(), live);
  await show(true);
  assert.equal(at(), PARKED);
  await page.click('connect-big');
  await page.goLive();
});

test('a form has a toolbar over it for its status; the picture has none', async () => {
  const where = () => page.$('status').parentNode.id;
  assert.equal(where(), 'menu-head');
  assert.equal(page.$('bar').querySelectorAll('button, select').map((b) => b.id).join(), 'fullscreen,more-toggle', 'both have an entry in the list');
  await page.click('connect');
  await page.click('pc-add');
  assert.deepEqual([where(), page.text('status')], ['bar', 'Not connected']);
  await page.click('add-cancel');
  assert.equal(where(), 'menu-head');
  await page.click('connect-big');
  await page.goLive();
});

test('a tablet with a mouse gets its toolbar and loses it again, with the focus where it was', async () => {
  const bar = () => page.$('bar').children.filter((el) => el.id).map((el) => el.id);
  const change = async (finger) => {
    page.pointer.matches = finger;
    page.pointer.fire('change');
    await page.settle();
  };
  await page.click('menu-button');
  page.$('mic-toggle').focus();
  await change(false);
  assert.equal(page.has('menu-open'), false, 'nothing moves in an open list');
  assert.deepEqual(bar(), ['connect', 'pc-quick', 'status', 'clipboard', 'display-quick', 'mouse-toggle', 'mic-toggle', 'files-toggle', 'sas', 'fullscreen', 'more-toggle']);
  assert.equal(page.document.activeElement.id, 'mic-toggle');
  assert.equal(page.$('menu-head').hidden, true);
  assert.deepEqual([page.text('connect'), page.text('mouse-toggle')], ['Disconnect', 'Mouse: Trackpad']);
  assert.deepEqual(entries(), ['Keyboard', 'Extra keys', 'Esc', 'Trackpad only', 'Fullscreen', 'Settings']);
  await page.click('connect');
  assert.equal(page.text('connect'), 'Connect');
  await page.click('connect');
  await page.goLive();
  await change(true);
  // The files went with the connection, with the next frame.
  await page.clock.advance(16);
  assert.deepEqual(bar(), ['fullscreen', 'more-toggle']);
  assert.deepEqual(entries(), ['Disconnect', 'Keyboard', 'Extra keys', 'Esc', 'Display', 'Touch: Trackpad', 'Mic', 'Trackpad only', 'Fullscreen', 'Settings']);
});

test('with no picture, messages show over Settings, which cover the stage', async () => {
  await pick('connect');
  const line = () => (page.$('message-line').hidden ? null : page.text('message-line'));
  await pick('touch-settings');
  await page.click('reset-settings');
  assert.equal(line(), 'Settings reset to defaults');
  await page.click('more-close');
  assert.equal(line(), null, 'the stage says it');
  assert.equal(page.text('stage-raw'), 'Settings reset to defaults');
  await pick('touch-settings');
  assert.equal(line(), 'Settings reset to defaults', 'its time is not over');
  await page.click('more-close');
  await page.click('connect-big');
  await page.goLive();
});

test('where there is no fullscreen, as on an iPhone, the list does not offer it', async () => {
  page.document.fullscreenEnabled = false;
  await page.click('menu-button');
  await page.click('menu-button');
  assert.equal(entries().at(-1), 'Settings');
  assert.equal(entries().includes('Fullscreen'), false);
  page.document.fullscreenEnabled = true;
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
