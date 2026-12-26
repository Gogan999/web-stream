// "Trackpad only" on phones: its buttons' sizes and places, what a finger on them sends to the PC, and
// the way there and back (js/pad.js, main.js).
import test from 'node:test';
import assert from 'node:assert/strict';
import { chromium } from 'playwright';
import { startDevServer } from '../lib/dev-server.js';
import { hidUsage } from '../../js/keymap.js';
import { closePanel, closeWithMenu, fromMenu, openMenu, openSettings } from '../lib/menu.js';

const NONE = { top: 0, right: 0, bottom: 0, left: 0 };
const SIZES = [
  { width: 390, height: 844, insets: NONE },
  { width: 390, height: 844, insets: { top: 47, right: 0, bottom: 34, left: 0 } },
  { width: 844, height: 390, insets: NONE },
  { width: 844, height: 390, insets: { top: 0, right: 47, bottom: 21, left: 47 } },
  { width: 320, height: 568, insets: NONE },
];
const BUTTONS = '#pad button';
const nameOf = ({ width, height, insets }) => `${width}x${height}, bottom ${insets.bottom}`;

// A paired phone, with its screen first. `pad`: then taken to the trackpad, from the list.
async function start(t, { pad = true } = {}) {
  const base = await startDevServer(t);
  const browser = await chromium.launch({ args: ['--autoplay-policy=no-user-gesture-required', '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows'] });
  t.after(() => browser.close());
  const host = await (await browser.newContext()).newPage();
  await host.goto(`${base}/dev/mock-host.html`);
  await host.waitForFunction(() => window.mockLog?.some((e) => e.ev === 'signaling-open'));
  const ctx = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true });
  const client = await ctx.newPage();
  const errors = [];
  client.on('pageerror', (e) => errors.push(e.message));
  await client.addInitScript(() => {
    Element.prototype.requestFullscreen = () => Promise.reject(new Error('iPhone'));
    localStorage.setItem('ws-gestures-seen', '1');
  });
  await client.goto(`${base}/`);
  await client.waitForSelector('#pair:not([hidden])');
  await client.tap('#pair-start');
  await host.waitForFunction(() => window.mockPairingCode);
  await client.fill('#pair-code', await host.evaluate(() => window.mockPairingCode));
  await client.tap('#pair-confirm');
  await screenUp(client);
  const cdp = await ctx.newCDPSession(client);
  // At the start and for a move, every finger that is down. At the end those that lift, or none for all.
  const touch = (type, touchPoints) => cdp.send('Input.dispatchTouchEvent', { type, touchPoints });
  const clear = () => host.evaluate(() => { window.mockLog.length = 0; });
  // What reached the PC, once things have settled.
  const sent = async () => {
    await client.waitForTimeout(300);
    return (await host.evaluate(() => window.mockLog)).filter((e) => e.ev === 'input');
  };
  const size = async ({ width, height, insets }) => {
    await client.setViewportSize({ width, height });
    await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets });
  };
  if (pad) {
    await fromMenu(client, '#pad-toggle');
    await padUp(client);
  }
  return { host, client, errors, touch, clear, sent, size };
}
const screenUp = (client) => client.waitForFunction(() => document.getElementById('stage-connect').hidden
  && document.getElementById('video').videoWidth > 0 && document.getElementById('pad').hidden, null, { timeout: 20000 });
const padUp = (client) => client.waitForSelector('#pad:not([hidden])', { timeout: 20000 });
// Which of `selector` are shown, with their boxes, once the menu button is where it will stay.
const boxes = (client, selector) => client.evaluate(async (selector) => {
  await new Promise((r) => { requestAnimationFrame(() => requestAnimationFrame(r)); });
  await Promise.all(document.getElementById('menu-button').getAnimations().map((a) => a.finished));
  return [...document.querySelectorAll(selector)].filter((el) => el.checkVisibility()).map((el) => {
    const b = el.getBoundingClientRect();
    return { id: el.id || el.dataset.media, left: b.left, top: b.top, right: b.right, bottom: b.bottom, width: b.width, height: b.height };
  });
}, selector);
const box = async (client, selector) => (await boxes(client, selector))[0];
const middle = (b) => ({ x: (b.left + b.right) / 2, y: (b.top + b.bottom) / 2 });
const apart = (a, b) => a.right <= b.left + 0.01 || b.right <= a.left + 0.01 || a.bottom <= b.top + 0.01 || b.bottom <= a.top + 0.01;
const noneOver = (list, where) => {
  for (const [i, a] of list.entries()) for (const b of list.slice(i + 1)) assert.ok(apart(a, b), `${where}: ${JSON.stringify([a, b])}`);
};
// As the phone's keyboard does to the page.
const keyboard = (client, px) => client.evaluate((px) => document.documentElement.style.setProperty('--app-height', px ? `${window.innerHeight - px}px` : ''), px);

test('the buttons are big enough and nothing covers anything, wherever the menu button is dragged', { timeout: 120000 }, async (t) => {
  const { client, errors, touch, size, clear, sent } = await start(t);
  for (const s of SIZES) {
    const where = nameOf(s);
    await size(s);
    const all = await boxes(client, BUTTONS);
    assert.equal(all.length, 8, where);
    const left = all.find((b) => b.id === 'pad-left');
    const right = all.find((b) => b.id === 'pad-right');
    const media = all.filter((b) => !b.id.startsWith('pad-'));
    for (const b of [left, right]) assert.ok(b.height >= 56 && b.width >= 96, `${where}: ${JSON.stringify(b)}`);
    for (const b of media) assert.ok(b.width >= 44 && b.height >= 44, `${where}: ${JSON.stringify(b)}`);
    assert.deepEqual(media.map((b) => b.id), ['AudioVolumeDown', 'AudioVolumeMute', 'AudioVolumeUp', 'MediaTrackPrevious', 'MediaPlayPause', 'MediaTrackNext']);
    for (const b of all) {
      assert.ok(b.left >= Math.max(8, s.insets.left) - 0.01 && b.right <= s.width - Math.max(8, s.insets.right) + 0.01, `${where}: ${JSON.stringify(b)}`);
      assert.ok(b.bottom <= s.height - Math.max(8, s.insets.bottom) + 0.01, `${where}: ${JSON.stringify(b)}`);
    }
    if (s.width > s.height) assert.equal(new Set(all.map((b) => b.bottom)).size, 1, `${where}: one row`);
    else {
      assert.ok(Math.abs(right.left - left.right - 12) < 0.01, `${where}: 12 px between them`);
      assert.ok(media.every((b) => b.bottom <= left.top), `${where}: the media keys are above`);
    }
    const hint = await box(client, '#pad-hint');
    noneOver([...all, hint, await box(client, '#menu-button')], where);

    await clear();
    for (const x of [30, s.width - 30]) {
      const from = middle(await box(client, '#menu-button'));
      await touch('touchStart', [from]);
      for (let i = 1; i <= 4; i++) await touch('touchMove', [{ x: from.x + (x - from.x) * i / 4, y: from.y + (s.height - 2 - from.y) * i / 4 }]);
      noneOver([...all, await box(client, '#menu-button')], `${where}, under the finger`);
      await touch('touchEnd', []);
      const button = await box(client, '#menu-button');
      noneOver([...all, button], `${where}, dragged to ${x}`);
      assert.ok(Math.min(...all.map((b) => b.top)) - button.bottom < 20, `${where}: it can go down to them`);
      await client.waitForTimeout(600);
      await openMenu(client);
      noneOver([...all, await box(client, '#menu'), await box(client, '#menu-button')], `${where}, the list`);
      await closeWithMenu(client);
    }
    assert.ok((await sent()).every((e) => e.type === 'release-all'), where);
    assert.equal(await client.evaluate(() => document.documentElement.scrollWidth - window.innerWidth), 0, where);
  }
  assert.deepEqual(errors, []);
});

test('Extra keys and the phone\'s keyboard leave the pad its room', { timeout: 90000 }, async (t) => {
  const { client, errors, size } = await start(t);
  for (const s of [...SIZES, { width: 420, height: 300, insets: NONE }]) {
    const where = nameOf(s);
    await size(s);
    await fromMenu(client, '#keys-toggle');
    // On a stage too low for them the keys scroll, and there is no room for the hint.
    noneOver(await boxes(client, `${BUTTONS}, #keys, #pad-hint${SIZES.includes(s) ? ', #menu-button' : ''}`), `${where}, keys`);
    await fromMenu(client, '#keys-toggle');
    await keyboard(client, s.width > s.height ? 210 : s.height * 0.4);
    const shown = await boxes(client, BUTTONS);
    // Sideways there is no room for them.
    assert.deepEqual(shown.map((b) => b.id), s.width > s.height ? [] : ['pad-left', 'pad-right'], where);
    const stage = await box(client, '#stage');
    for (const b of shown) assert.ok(b.height >= 56 && b.bottom <= stage.bottom, where);
    const pad = (shown[0]?.top ?? stage.bottom) - s.insets.top;
    assert.ok(!shown.length || pad >= 120, `${where}: ${pad}`);
    noneOver([...shown, await box(client, '#menu-button')], `${where}, keyboard`);
    await keyboard(client, 0);
    assert.equal((await boxes(client, BUTTONS)).length, 8, `${where}: back again`);
  }
  // With both, the mouse buttons stay as long as the pad keeps 120 px.
  await size(SIZES[0]);
  await fromMenu(client, '#keys-toggle');
  const keys = await box(client, '#keys');
  await keyboard(client, 844 - Math.ceil(keys.bottom) - 120 - 74);
  assert.equal((await boxes(client, BUTTONS)).length, 2);
  noneOver([...await boxes(client, BUTTONS), await box(client, '#keys')], 'keys and keyboard');
  await keyboard(client, 844 - Math.ceil(keys.bottom) - 120 - 64);
  assert.equal((await boxes(client, BUTTONS)).length, 0);
  assert.deepEqual(errors, []);
});

test('a finger on Left and another on the pad drag on the PC; two on the pad scroll meanwhile', { timeout: 60000 }, async (t) => {
  const { client, errors, touch, clear, sent } = await start(t);
  const hold = { ...middle(await box(client, '#pad-left')), id: 1 };
  const at = (x, y, id = 2) => ({ x, y, id });
  await clear();
  await touch('touchStart', [hold]);
  await touch('touchStart', [hold, at(200, 200)]);
  for (let i = 1; i <= 5; i++) await touch('touchMove', [hold, at(200, 200 + i * 20)]);
  await client.waitForTimeout(50);
  let got = await sent();
  assert.deepEqual(got.filter((e) => e.type === 'mouse-button').map((e) => [e.button, e.down]), [[0, true]]);
  const down = got.findIndex((e) => e.type === 'mouse-button');
  assert.ok(got.slice(down).filter((e) => e.type === 'mouse-rel').reduce((sum, e) => sum + e.dy, 0) > 100, 'it moves while the button is down');
  // The other finger lifts; the button is still held, also by a finger that slid off it.
  await touch('touchEnd', [at(200, 300)]);
  const slid = { x: 100, y: 500, id: 1 };
  await touch('touchMove', [slid]);
  assert.equal((await sent()).filter((e) => e.type === 'mouse-button').length, 1);
  await touch('touchStart', [slid, at(150, 200), at(220, 200, 3)]);
  for (let i = 1; i <= 6; i++) await touch('touchMove', [slid, at(150, 200 + i * 20), at(220, 200 + i * 20, 3)]);
  got = await sent();
  assert.ok(got.some((e) => e.type === 'wheel'), 'two fingers scroll');
  assert.equal(got.filter((e) => e.type === 'mouse-button').length, 1);
  await touch('touchEnd', [at(150, 320), at(220, 320, 3)]);
  assert.equal((await sent()).filter((e) => e.type === 'mouse-button').length, 1, 'still held');
  await touch('touchEnd', []);
  assert.deepEqual((await sent()).filter((e) => e.type === 'mouse-button').map((e) => [e.button, e.down]), [[0, true], [0, false]]);
  assert.equal(await client.isVisible('#pad-hint'), false);
  // Taps: Right by its button, and one on the pad.
  await client.waitForTimeout(500);
  await clear();
  await client.tap('#pad-right');
  await client.touchscreen.tap(200, 250);
  await client.waitForTimeout(400);
  assert.deepEqual((await sent()).filter((e) => e.type === 'mouse-button').map((e) => [e.button, e.down]), [[2, true], [2, false], [0, true], [0, false]]);
  assert.deepEqual(errors, []);
});

test('Left or Right held, the finger on the pad only moves, also after a rest or a tap', { timeout: 60000 }, async (t) => {
  const { client, errors, touch, clear, sent } = await start(t);
  const presses = async () => (await sent()).filter((e) => e.type === 'mouse-button').map((e) => [e.button, e.down]);
  const at = (y) => ({ x: 200, y, id: 2 });
  for (const [selector, button] of [['#pad-left', 0], ['#pad-right', 2]]) {
    const hold = { ...middle(await box(client, selector)), id: 1 };
    for (const before of ['rest', 'tap']) {
      const where = `${selector}, ${before}`;
      await client.waitForTimeout(600);
      if (before === 'tap') await client.touchscreen.tap(200, 200);
      await touch('touchStart', [hold]);
      await touch('touchStart', [hold, at(200)]);
      // Longer than a touch and hold.
      if (before === 'rest') await client.waitForTimeout(600);
      for (let i = 1; i <= 3; i++) await touch('touchMove', [hold, at(200 + i * 20)]);
      const early = before === 'tap' ? [[0, true], [0, false]] : [];
      assert.deepEqual(await presses(), [...early, [button, true]], where);
      // The button's finger first: that ends the drag.
      await touch('touchEnd', [hold]);
      await touch('touchMove', [at(290)]);
      assert.deepEqual(await presses(), [...early, [button, true], [button, false]], where);
      assert.equal(await client.locator('#pad .down').count(), 0, where);
      await touch('touchEnd', []);
      assert.equal((await presses()).length, early.length + 2, where);
      await clear();
    }
  }
  assert.deepEqual(errors, []);
});

test('a finger still on a button after the link dropped and came back presses nothing as it lifts', { timeout: 120000 }, async (t) => {
  const { host, client, errors, touch, clear, sent } = await start(t);
  const took = async () => (await sent()).filter((e) => e.type !== 'release-all').map((e) => e.down);
  for (const [selector, when, before] of [['#pad-left', 'before the drop', [true]], ['[data-media="MediaPlayPause"]', 'while it is grey', []]]) {
    await client.waitForTimeout(600);
    const finger = [middle(await box(client, selector))];
    await clear();
    if (when === 'before the drop') await touch('touchStart', finger);
    await client.waitForTimeout(100);
    await host.evaluate(() => window.__hostPc.close());
    await client.waitForFunction(() => document.getElementById('pad-left').disabled, null, { timeout: 40000, polling: 20 });
    if (when === 'while it is grey') await touch('touchStart', finger);
    await client.waitForFunction(() => !document.getElementById('pad-left').disabled && !document.getElementById('pad').hidden, null, { timeout: 40000 });
    await client.waitForTimeout(400);
    await touch('touchEnd', []);
    assert.deepEqual(await took(), before, `${selector}, ${when}`);
    await client.waitForTimeout(600);
    await clear();
    await client.tap(selector);
    assert.deepEqual(await took(), [true, false], selector);
  }
  assert.deepEqual(errors, []);
});

test('a drop with Extra keys on: its message and Disconnect are clear of the keys', { timeout: 90000 }, async (t) => {
  const { host, client, errors, size } = await start(t);
  await fromMenu(client, '#keys-toggle');
  // It stays away while the test looks.
  await client.evaluate(() => { window.WebSocket = class extends EventTarget { send() {} close() {} }; });
  await host.evaluate(() => window.__hostPc.close());
  await client.waitForSelector('#stage-connect:not([hidden])', { timeout: 40000 });
  for (const s of [...SIZES, { width: 667, height: 375, insets: NONE }, { width: 932, height: 430, insets: NONE }]) {
    const where = nameOf(s);
    await size(s);
    const others = await boxes(client, `#keys, #menu-button, ${BUTTONS}`);
    assert.equal(others.length, 10, where);
    const message = await boxes(client, '#stage-title, #stage-detail, #connect-big');
    assert.ok(message.length >= 2, where);
    for (const { id, ...b } of message) {
      noneOver([{ id, ...b }, ...others], where);
      assert.equal(await client.evaluate(({ x, y }) => document.elementFromPoint(x, y).id, middle(b)), id, where);
    }
  }
  // Too low for the keys and the message: it is not squeezed to nothing.
  await size({ width: 844, height: 390, insets: NONE });
  // Once the page has taken the new size, which sets the height too.
  await boxes(client, '#stage');
  await keyboard(client, 210);
  const low = await box(client, '#stage-connect');
  assert.equal(low.bottom, 180);
  assert.ok(low.height >= 136, JSON.stringify(low));
  assert.deepEqual(errors, []);
});

test('the menu button is seen to go to where it waits, and back', { timeout: 60000 }, async (t) => {
  const { client, errors } = await start(t);
  await client.evaluate(() => {
    window.__glides = [];
    for (const ev of ['transitionend', 'transitioncancel']) {
      document.getElementById('menu-button').addEventListener(ev, (e) => { if (e.propertyName === 'transform') window.__glides.push(ev); });
    }
  });
  const glides = async () => {
    await client.waitForTimeout(600);
    return client.evaluate(() => window.__glides.splice(0));
  };
  await glides();
  await fromMenu(client, '#connect');
  assert.deepEqual(await glides(), ['transitionend'], 'disconnected');
  await client.tap('#connect-big');
  await padUp(client);
  assert.deepEqual(await glides(), ['transitionend'], 'connected');
  assert.deepEqual(errors, []);
});

test('the buttons are read in the order they are in upright, by names that are not keys', { timeout: 60000 }, async (t) => {
  const { client, errors } = await start(t);
  const names = [];
  for (const b of await client.locator(BUTTONS).all()) {
    await b.focus();
    names.push(await client.evaluate(() => document.activeElement.getAttribute('aria-label')));
  }
  assert.deepEqual(names, ['Volume down', 'Mute', 'Volume up', 'Previous track', 'Play or pause', 'Next track', 'Left mouse button', 'Right mouse button']);
  const order = await boxes(client, BUTTONS);
  assert.ok(order.every((b, i) => !i || b.top > order[i - 1].top || b.left > order[i - 1].left), JSON.stringify(order));
  assert.deepEqual(errors, []);
});

test('each media key reaches the PC as one press and one release', { timeout: 60000 }, async (t) => {
  const { client, errors, touch, clear, sent } = await start(t);
  for (const { id, ...b } of (await boxes(client, BUTTONS)).filter((b) => !b.id.startsWith('pad-'))) {
    await clear();
    // Longer than a phone's long press.
    await touch('touchStart', [middle(b)]);
    await client.waitForTimeout(700);
    await touch('touchEnd', []);
    assert.deepEqual((await sent()).map((e) => [e.type, e.usage, e.down]), [['key', hidUsage(id), true], ['key', hidUsage(id), false]], id);
    await clear();
    await client.tap(`[data-media="${id}"]`);
    assert.equal((await sent()).length, 2, `${id}, a short tap`);
  }
  assert.deepEqual(errors, []);
});

test('there and back from the list; a reload keeps the view, and the PC hears nothing about pictures', { timeout: 90000 }, async (t) => {
  const { host, client, errors, clear } = await start(t, { pad: false });
  const media = () => host.evaluate(() => window.mockLog.filter((e) => e.ev === 'client-connected').map((e) => e.media));
  const controls = () => host.evaluate(() => [...new Set(window.mockLog.filter((e) => e.ev === 'control').map((e) => e.type))]);
  const list = () => client.$$eval('#menu :is(button, select)', (els) => els.filter((el) => el.checkVisibility()).map((el) => el.textContent.trim()));
  await openMenu(client);
  assert.ok((await list()).includes('Trackpad only'));
  await clear();
  await client.tap('#pad-toggle');
  await padUp(client);
  assert.deepEqual(await media(), ['none']);
  assert.equal(await client.evaluate(() => document.getElementById('video').srcObject), null);
  await openMenu(client);
  assert.deepEqual(await list(), ['Disconnect', 'Keyboard', 'Extra keys', 'Esc', 'Paste', 'Send clipboard', 'Show screen', 'Fullscreen', 'Settings']);
  await closeWithMenu(client);
  await client.reload();
  await padUp(client);
  assert.deepEqual(await media(), ['none', 'none']);
  // Longer than the watchdog waits for a picture.
  await client.waitForTimeout(4000);
  assert.deepEqual(await controls(), []);
  assert.equal(await client.isVisible('#stage-connect'), false);

  await fromMenu(client, '#pad-toggle');
  await screenUp(client);
  assert.equal((await media()).at(-1), null);
  await client.reload();
  await screenUp(client);
  assert.equal((await media()).at(-1), null);

  // From the stage: the second button is the other view, the big one the last.
  await fromMenu(client, '#connect');
  assert.equal(await client.textContent('#pad-connect'), 'Use as trackpad');
  await client.tap('#pad-connect');
  await padUp(client);
  await fromMenu(client, '#connect');
  assert.equal(await client.isVisible('#pad'), false);
  assert.equal(await client.textContent('#pad-connect'), 'Show screen');
  await client.tap('#connect-big');
  await padUp(client);
  assert.deepEqual(errors, []);
});

test('a PC that is too old says so, and Show screen instead opens its picture', { timeout: 60000 }, async (t) => {
  const { host, client, errors, clear } = await start(t, { pad: false });
  await host.evaluate(() => { window.mockOldHost = true; });
  await clear();
  await fromMenu(client, '#pad-toggle');
  await client.waitForFunction(() => document.getElementById('stage-title').textContent === "This PC can't be used as a trackpad yet");
  await client.waitForTimeout(500);
  assert.equal(await host.evaluate(() => window.mockLog.some((e) => e.ev === 'pc' && e.state === 'connected')), false, 'it was not answered');
  await client.tap('#connect-big');
  await screenUp(client);
  assert.deepEqual(errors, []);
});

test('every control is within three taps here too, and Settings has the speed', { timeout: 60000 }, async (t) => {
  const { client, errors } = await start(t);
  // On screen by themselves.
  assert.equal((await boxes(client, BUTTONS)).length, 8);
  for (const s of SIZES) {
    await client.setViewportSize({ width: s.width, height: s.height });
    await openSettings(client); // two taps
    assert.equal(await client.isVisible('#pad-speed'), true);
    assert.equal(await client.isDisabled('#autotune'), true);
    await closePanel(client);
  }
  await openSettings(client);
  assert.deepEqual(await client.$$eval('#pad-speed option', (els) => els.map((el) => el.textContent)), ['1x', '1.5x', '2x', '3x', '4x']);
  await client.selectOption('#pad-speed', '3');
  await closePanel(client);
  await client.reload();
  await padUp(client);
  assert.equal(await client.inputValue('#pad-speed'), '3');
  assert.deepEqual(errors, []);
});
