// The menu button under a finger: a tap or a drag, where it may be left, what it remembers, its faint
// look and its first-time help (js/menu.js, js/uistate.js and main.js).
import test from 'node:test';
import assert from 'node:assert/strict';
import { chromium } from 'playwright';
import { startDevServer } from '../lib/dev-server.js';
import { closePanel, closeWithMenu, fromMenu, openMenu, openSettings } from '../lib/menu.js';

const ARGS = ['--autoplay-policy=no-user-gesture-required', '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows'];
const touchScreen = (width, height) => ({ viewport: { width, height }, isMobile: true, hasTouch: true });
const UPRIGHT = { width: 390, height: 844 };
const SIDEWAYS = { width: 844, height: 390 };
const PHONE = touchScreen(390, 844);
const NONE = { top: 0, right: 0, bottom: 0, left: 0 };
const NOTCH = { top: 0, right: 47, bottom: 21, left: 47 };
const SIZES = [[320, 568], [390, 844], [844, 390], [667, 375]];
const BUTTON = '#menu-button';
const HELP = '#menu-help';
const CARD = '#gesture-card';

// A paired phone with a live picture, on the page's own fill-window mode. `stored` is what its
// localStorage holds before the first visit; `card`: the gesture card is still to come.
async function start(t, context = PHONE, { stored = {}, card = false } = {}) {
  const base = await startDevServer(t);
  const browser = await chromium.launch({ args: ARGS });
  t.after(() => browser.close());
  const host = await (await browser.newContext()).newPage();
  await host.goto(`${base}/dev/mock-host.html`);
  await host.waitForFunction(() => window.mockLog?.some((e) => e.ev === 'signaling-open'));
  const ctx = await browser.newContext(context);
  const client = await ctx.newPage();
  const errors = [];
  client.on('pageerror', (e) => errors.push(e.message));
  await client.addInitScript(() => { Element.prototype.requestFullscreen = () => Promise.reject(new Error('iPhone')); });
  await client.addInitScript((items) => {
    if (localStorage.getItem('test-stored')) return;
    localStorage.setItem('test-stored', '1');
    for (const [key, value] of Object.entries(items)) localStorage.setItem(key, value);
  }, { ...(card ? {} : { 'ws-gestures-seen': '1' }), ...stored });
  await client.goto(`${base}/`);
  await client.waitForSelector('#pair:not([hidden])');
  await client.click('#pair-start');
  await host.waitForFunction(() => window.mockPairingCode);
  await client.fill('#pair-code', await host.evaluate(() => window.mockPairingCode));
  await client.click('#pair-confirm');
  await live(client);
  const cdp = await ctx.newCDPSession(client);
  // At the start and for a move, every finger that is down. At the end those that lift, or none for all.
  const touch = (type, touchPoints) => cdp.send('Input.dispatchTouchEvent', { type, touchPoints });
  const clear = () => host.evaluate(() => { window.mockLog.length = 0; });
  // What reached the PC, once things have settled, apart from letting go of everything.
  const sent = async () => {
    await client.waitForTimeout(300);
    return (await host.evaluate(() => window.mockLog)).filter((e) => e.ev === 'input' && e.type !== 'release-all');
  };
  return { host, client, errors, cdp, touch, clear, sent };
}

const live = (client) => client.waitForFunction(() => document.getElementById('stage-connect').hidden
  && document.getElementById('video').videoWidth > 0, null, { timeout: 20000 });
const isOpen = (client, panel) => client.evaluate((c) => document.body.classList.contains(c), `${panel}-open`);
const stored = (client, key = 'ws-ui') => client.evaluate((k) => localStorage.getItem(k), key);
const place = async (client) => JSON.parse(await stored(client)).button;
// The boxes of what is shown, null for what is not. The button is where it will stay.
const boxes = (client, ...selectors) => client.evaluate(async (selectors) => {
  await new Promise((r) => { requestAnimationFrame(() => requestAnimationFrame(r)); });
  await Promise.all(document.getElementById('menu-button').getAnimations().map((a) => a.finished));
  return selectors.map((s) => {
    const el = document.querySelector(s);
    if (!el.checkVisibility()) return null;
    const b = el.getBoundingClientRect();
    return { left: b.left, top: b.top, right: b.right, bottom: b.bottom };
  });
}, selectors);
const middle = async (client) => {
  const [b] = await boxes(client, BUTTON);
  return { x: (b.left + b.right) / 2, y: (b.top + b.bottom) / 2 };
};
const apart = (a, b) => a.right <= b.left || b.right <= a.left || a.bottom <= b.top || b.bottom <= a.top;
const near = (a, b, what) => assert.ok(Math.abs(a.x - b.x) < 0.6 && Math.abs(a.y - b.y) < 0.6, `${what}: ${JSON.stringify([a, b])}`);

// Drags the button until the finger is at x, y, and lets go unless told not to.
async function drag({ client, touch }, x, y, { lift = true } = {}) {
  const from = await middle(client);
  await touch('touchStart', [from]);
  for (let i = 1; i <= 4; i++) await touch('touchMove', [{ x: from.x + (x - from.x) * i / 4, y: from.y + (y - from.y) * i / 4 }]);
  if (lift) await touch('touchEnd', []);
}

test('9 px is a tap, 11 px a drag; it goes to the nearer side, sends the PC nothing and is remembered', { timeout: 90000 }, async (t) => {
  const page = await start(t);
  const { client, errors, touch, clear, sent } = page;
  const settings = await stored(client, 'ws-stream-settings');
  await clear();
  const usual = await middle(client);
  const move = async (px) => {
    await touch('touchStart', [usual]);
    await touch('touchMove', [{ x: usual.x - px, y: usual.y }]);
    await touch('touchEnd', []);
    await client.waitForTimeout(100);
  };
  await move(9);
  assert.equal(await isOpen(client, 'menu'), true);
  near(await middle(client), usual, 'a tap does not move it');
  await closeWithMenu(client);
  assert.deepEqual(await place(client), { upright: null, sideways: null });
  await client.waitForTimeout(600);
  await move(11);
  assert.equal(await isOpen(client, 'menu'), false);
  near(await middle(client), usual, 'back to its side');
  await openMenu(client);
  await closeWithMenu(client);
  // However long a tap lasts.
  await touch('touchStart', [usual]);
  await client.waitForTimeout(1200);
  await touch('touchEnd', []);
  await client.waitForTimeout(700);
  assert.equal(await isOpen(client, 'menu'), true, 'a long tap');
  await closeWithMenu(client);
  await client.waitForTimeout(600);
  assert.deepEqual(await sent(), []);

  // Across the picture and let go over it.
  await drag(page, 150, 420);
  assert.equal(await isOpen(client, 'menu'), false);
  const upright = await middle(client);
  assert.deepEqual([upright.x, Math.round(upright.y)], [30, 420]);
  // The first tap after a drag is one like any other, on the button and elsewhere.
  await client.waitForTimeout(600);
  await client.evaluate(() => document.getElementById('menu-button').click());
  await client.tap('#touch-settings');
  assert.equal(await isOpen(client, 'more'), true, 'the tap after a drag was lost');
  await closePanel(client);
  await drag(page, 150, 420);
  await openMenu(client);
  await closeWithMenu(client);
  await client.setViewportSize(SIDEWAYS);
  const side = await middle(client);
  assert.ok(side.x > 422, 'sideways it has a place of its own');
  await drag(page, 380, 100);
  const sideways = await middle(client);
  assert.ok(sideways.x < 80 && Math.abs(sideways.y - 100) < 0.6, JSON.stringify(sideways));
  await client.setViewportSize(UPRIGHT);
  near(await middle(client), upright, 'turned back');
  assert.deepEqual(await sent(), []);

  await client.reload();
  await live(client);
  near(await middle(client), upright, 'upright after a reload');
  await client.setViewportSize(SIDEWAYS);
  near(await middle(client), sideways, 'sideways after a reload');
  assert.equal(await stored(client, 'ws-stream-settings'), settings);
  await fromMenu(client, '#touch-fullscreen');
  near(await middle(client), sideways, 'in fullscreen');
  assert.deepEqual(errors, []);
});

test('it cannot be left under the notch, off the window or near the top', { timeout: 90000 }, async (t) => {
  const page = await start(t, touchScreen(844, 390));
  const { client, errors, cdp } = page;
  await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets: NOTCH });
  for (const fill of [false, true]) {
    if (fill) await fromMenu(client, '#touch-fullscreen');
    for (const x of [2, 842]) {
      for (const y of [2, 60, 120, 195, 260, 388]) {
        await drag(page, x, y);
        const where = `${fill ? 'filled' : 'window'}, let go at ${x},${y}`;
        const [b, stage] = await boxes(client, BUTTON, '#stage');
        const edge = x < 422 ? b.left : 844 - b.right;
        assert.ok(edge >= 8, `${where}: ${JSON.stringify(b)}`);
        assert.ok(b.top >= stage.top + 20 - 0.01 && b.bottom <= 390 - 21 - 8 + 0.01, `${where}: ${JSON.stringify(b)}`);
        assert.ok(edge >= 47 || Math.abs((b.top + b.bottom) / 2 - 195) >= 127, `${where}: under the notch, ${JSON.stringify(b)}`);
      }
    }
  }
  assert.deepEqual(errors, []);
});

test('with a finger resting on the picture, the button still takes its own', { timeout: 90000 }, async (t) => {
  const page = await start(t);
  const { host, client, errors, touch, clear } = page;
  const heard = async () => {
    await client.waitForTimeout(300);
    return (await host.evaluate(() => window.mockLog.splice(0))).filter((e) => e.ev === 'input').map((e) => e.type);
  };
  await client.evaluate(() => {
    window.__opened = 0;
    window.__clicks = 0;
    new MutationObserver((changes) => {
      const open = (names) => ` ${names} `.includes(' menu-open ');
      changes.forEach((c, i) => { if (!open(c.oldValue) && open(changes[i + 1]?.oldValue ?? document.body.className)) window.__opened++; });
    }).observe(document.body, { attributeFilter: ['class'], attributeOldValue: true });
    document.getElementById('menu-button').addEventListener('click', () => { window.__clicks++; });
  });
  const rest = { x: 195, y: 420, id: 1 };
  const button = { ...await middle(client), id: 2 };
  await clear();
  await touch('touchStart', [rest]);
  await touch('touchStart', [rest, button]);
  await touch('touchEnd', [button]);
  assert.equal(await isOpen(client, 'menu'), true);
  // Neither the tap nor the finger still there does anything on the PC; opening a list lets go of
  // what was held.
  await touch('touchMove', [{ ...rest, x: 260 }]);
  await touch('touchEnd', []);
  await client.waitForTimeout(700);
  assert.equal(await isOpen(client, 'menu'), true, 'still open');
  assert.equal(await client.evaluate(() => window.__opened), 1);
  assert.deepEqual(await heard(), ['release-all']);
  t.diagnostic(`clicks for that tap: ${await client.evaluate(() => window.__clicks)}`);
  // One finger, whose click follows: closed once, opened once.
  await closeWithMenu(client);
  await client.waitForTimeout(700);
  assert.equal(await isOpen(client, 'menu'), false);
  await openMenu(client);
  await client.waitForTimeout(700);
  assert.deepEqual([await isOpen(client, 'menu'), await client.evaluate(() => window.__opened)], [true, 2]);
  await closeWithMenu(client);
  await client.waitForTimeout(700);

  // The button dragged away under one finger, the other goes on moving the PC's pointer.
  await heard();
  const moved = { ...rest, x: 240 };
  await touch('touchStart', [rest]);
  await touch('touchMove', [moved]);
  await host.waitForFunction(() => window.mockLog.some((e) => e.type === 'mouse-rel'));
  await heard();
  await touch('touchStart', [moved, button]);
  for (const y of [700, 600, 500]) await touch('touchMove', [moved, { ...button, y }]);
  await touch('touchEnd', [{ ...button, y: 500 }]);
  assert.deepEqual(await heard(), []);
  near(await middle(client), { x: button.x, y: 500 }, 'dragged');
  await touch('touchMove', [{ ...moved, x: 280 }]);
  await touch('touchEnd', []);
  assert.deepEqual([...new Set(await heard())], ['mouse-rel']);
  assert.deepEqual(errors, []);
});

test('a second finger, a cancelled touch and a turned phone during a drag', { timeout: 90000 }, async (t) => {
  const page = await start(t);
  const { client, errors, touch } = page;
  // The first finger keeps it.
  await drag(page, 100, 500, { lift: false });
  const first = { x: 100, y: 500, id: 0 };
  await touch('touchStart', [first, { x: 110, y: 505, id: 1 }]);
  await touch('touchMove', [first, { x: 300, y: 200, id: 1 }]);
  await touch('touchEnd', [{ x: 300, y: 200, id: 1 }]);
  near(await middle(client), { x: 100, y: 500 }, 'still under the first finger');
  assert.equal(await isOpen(client, 'menu'), false);
  await touch('touchEnd', []);
  near(await middle(client), { x: 30, y: 500 }, 'let go');

  await drag(page, 300, 300, { lift: false });
  await touch('touchCancel', []);
  near(await middle(client), { x: 360, y: 300 }, 'cancelled');
  assert.equal(await isOpen(client, 'menu'), false);

  // Turned, the drag is over: kept where it had got to, and the finger moves nothing more.
  await drag(page, 60, 600, { lift: false });
  await client.setViewportSize(SIDEWAYS);
  const side = await middle(client);
  assert.ok(side.x > 422, 'its own place sideways');
  await touch('touchMove', [{ x: 300, y: 100 }]);
  near(await middle(client), side, 'the drag is over');
  await touch('touchEnd', []);
  assert.equal((await place(client)).sideways, null);
  await client.setViewportSize(UPRIGHT);
  near(await middle(client), { x: 30, y: 600 }, 'turned back');
  await openMenu(client);
  assert.equal(await isOpen(client, 'menu'), true);
  assert.deepEqual(errors, []);
});

test('with its list open, or the page zoomed, it does not move', { timeout: 90000 }, async (t) => {
  const page = await start(t);
  const { client, errors, cdp, touch } = page;
  const usual = await middle(client);
  await openMenu(client);
  await drag(page, 100, 300);
  near(await middle(client), usual, 'the list open');
  assert.equal(await isOpen(client, 'menu'), true);
  await closeWithMenu(client);
  // Up where a page zoomed at its corner still shows it.
  await drag(page, 40, 200);
  const spot = await middle(client);
  const kept = await stored(client);
  await cdp.send('Emulation.setPageScaleFactor', { pageScaleFactor: 1.5 });
  await client.waitForFunction(() => document.body.classList.contains('page-zoomed'));
  const at = () => client.evaluate(() => document.getElementById('menu-button').style.transform);
  const before = await at();
  await client.evaluate(() => document.getElementById('menu-button').addEventListener('pointerdown', () => { window.__pressed = true; }));
  await touch('touchStart', [spot]);
  for (let i = 1; i <= 5; i++) await touch('touchMove', [{ x: spot.x + 20 * i, y: spot.y - 20 * i }]);
  await touch('touchEnd', []);
  await client.waitForTimeout(300);
  assert.equal(await client.evaluate(() => window.__pressed), true);
  assert.equal(await at(), before, 'the page zoomed');
  assert.equal(await stored(client), kept);
  assert.deepEqual(errors, []);
});

test('faint after 3 s over a live picture, but not with more contrast; no movement of its own when reduced', { timeout: 90000 }, async (t) => {
  const page = await start(t);
  const { client, errors, touch } = page;
  const look = () => client.evaluate(() => {
    const s = getComputedStyle(document.getElementById('menu-button'), '::before');
    return [Number(s.opacity), s.transform === 'none' ? 1 : new DOMMatrix(s.transform).a];
  });
  const FULL = [1, 1];
  const FAINT = [0.5, 0.82];
  const wait = (ms) => client.waitForTimeout(ms);
  // Some time after the 3 s, which a busy machine or a hitch in the picture can stretch.
  const faint = async (what) => {
    for (let i = 0; i < 50 && String(await look()) !== String(FAINT); i++) await wait(200);
    assert.deepEqual(await look(), FAINT, what);
  };
  await openMenu(client);
  await wait(3500);
  assert.deepEqual(await look(), FULL, 'with the list open');
  await closeWithMenu(client);
  await wait(2000);
  assert.deepEqual(await look(), FULL, 'after 2 s');
  await faint('left alone');
  const [b] = await boxes(client, BUTTON);
  assert.deepEqual([b.right - b.left, b.bottom - b.top], [44, 44], 'its touch area stays');
  await touch('touchStart', [{ x: b.left + 22, y: b.top + 22 }]);
  await wait(3500);
  assert.deepEqual(await look(), FULL, 'under a finger');
  await touch('touchCancel', []);
  await faint('left alone again');
  await client.touchscreen.tap(195, 420);
  await wait(300);
  assert.deepEqual(await look(), FAINT, 'touching the picture');
  await client.emulateMedia({ contrast: 'more' });
  await wait(300);
  assert.deepEqual(await look(), FULL, 'more contrast');
  await client.emulateMedia({ contrast: 'no-preference' });
  await wait(300);
  assert.deepEqual(await look(), FAINT);
  await client.keyboard.press('Control+Alt+Shift+KeyB');
  await client.keyboard.press('Escape');
  await client.evaluate(() => document.getElementById('menu-button').focus());
  await wait(3500);
  assert.deepEqual(await look(), FULL, 'with the keyboard on it');
  await client.evaluate(() => document.activeElement.blur());
  await wait(500);
  assert.deepEqual(await look(), FULL, 'the keyboard has only just left it');
  await faint('left alone again');
  await fromMenu(client, '#connect');
  await wait(3500);
  assert.deepEqual(await look(), FULL, 'not connected');
  await client.tap('#connect-big');
  await live(client);
  await wait(300);
  assert.deepEqual(await look(), FULL, 'the picture has only just come');

  // What moves or fades by itself once the finger lifts.
  const moves = async (x) => {
    await drag(page, x, 500, { lift: false });
    await client.evaluate(() => {
      window.__moves = [];
      document.addEventListener('transitionrun', (e) => { if (e.target.id === 'menu-button') window.__moves.push(e.pseudoElement + e.propertyName); });
    });
    await touch('touchEnd', []);
    await wait(500);
    return client.evaluate(() => window.__moves);
  };
  assert.ok((await moves(100)).includes('transform'), 'it glides');
  await client.emulateMedia({ reducedMotion: 'reduce' });
  await wait(300);
  assert.deepEqual(await moves(300), []);
  assert.equal((await middle(client)).x, 360, 'at its side all the same');
  assert.deepEqual(errors, []);
});

test('after taps alone the button goes faint without a ring; a keyboard on it keeps both', { timeout: 90000 }, async (t) => {
  const page = await start(t);
  const { client, errors } = page;
  // As a phone has it: no mouse or key since the page was opened, which the browser would remember.
  await client.reload();
  await live(client);
  await fromMenu(client, '#touch-fullscreen');
  const look = () => client.evaluate(() => {
    const b = document.getElementById('menu-button');
    return { opacity: getComputedStyle(b, '::before').opacity, ring: getComputedStyle(b).outlineStyle, focused: document.activeElement === b };
  });
  const faint = async (what) => {
    assert.equal((await look()).ring, 'none', `${what}: at once`);
    for (let i = 0; i < 50 && (await look()).opacity !== '0.5'; i++) await client.waitForTimeout(200);
    const { opacity, ring } = await look();
    assert.deepEqual([opacity, ring], ['0.5', 'none'], what);
  };
  assert.equal((await look()).focused, true, 'the focus is given back after an entry');
  await faint('closed by an entry');
  await openMenu(client);
  await client.touchscreen.tap(195, 150);
  await client.waitForSelector('#menu', { state: 'hidden' });
  await faint('closed on the picture');
  await openMenu(client);
  await closeWithMenu(client);
  await faint('closed by the button');
  await fromMenu(client, '#touch-settings');
  await client.tap('#more-close');
  await faint('Settings closed by its button');
  // The same for the other places script gives the focus to.
  await fromMenu(client, '#touch-settings');
  await client.tap('[data-jump="set-audio"]');
  const ring = () => client.evaluate(() => [document.activeElement.id, getComputedStyle(document.activeElement).outlineStyle]);
  assert.deepEqual(await ring(), ['set-audio', 'none']);
  await client.tap('#more-close');
  await fromMenu(client, '#touch-fullscreen');

  // A key brings the ring back, and full strength with it.
  await openMenu(client);
  await closeWithMenu(client);
  await faint('before the key');
  await client.keyboard.press('Shift');
  await client.waitForTimeout(300);
  assert.deepEqual(await look(), { opacity: '1', ring: 'solid', focused: true });
  await client.keyboard.press('Enter');
  await client.keyboard.press('Escape');
  await client.waitForTimeout(3500);
  assert.deepEqual(await look(), { opacity: '1', ring: 'solid', focused: true });
  assert.deepEqual(errors, []);
});

test('the first-time help: after the card, beside the button, once, and gone with its first use', { timeout: 120000 }, async (t) => {
  const page = await start(t, PHONE, { card: true });
  const { host, client, errors, clear, sent } = page;
  const shown = () => client.isVisible(HELP);
  const beside = async (where) => {
    const [help, button, card, stage] = await boxes(client, HELP, BUTTON, CARD, '#stage');
    assert.ok(help, `${where}: no help`);
    assert.equal(card, null, where);
    assert.ok(apart(help, button), `${where}: ${JSON.stringify([help, button])}`);
    assert.ok(help.left >= 8 && help.right <= stage.right - 8 && help.top >= stage.top + 8 && help.bottom <= stage.bottom - 8, `${where}: ${JSON.stringify(help)}`);
    assert.ok(Math.abs((help.left > button.left ? help.left - button.right : button.left - help.right) - 8) < 0.1, `${where}: ${JSON.stringify([help, button])}`);
  };
  const words = 'Menu: keyboard, keys, settings. Drag it anywhere.';
  // What a screen reader is given to say.
  const listen = () => client.addInitScript(() => {
    window.__said = [];
    document.addEventListener('DOMContentLoaded', () => {
      const live = document.getElementById('announce');
      new MutationObserver(() => window.__said.push(live.textContent)).observe(live, { childList: true, characterData: true, subtree: true });
    });
  });
  const said = () => client.evaluate(() => window.__said);
  await client.waitForSelector(CARD);
  assert.equal(await shown(), false, 'not with the card');
  await client.tap('#gesture-ok');
  assert.equal(await client.textContent(HELP), words);
  await client.waitForFunction((w) => document.getElementById('announce').textContent === w, words, { timeout: 5000 });
  await listen();
  for (const [width, height] of SIZES) {
    await client.setViewportSize({ width, height });
    await beside(`${width}x${height}`);
  }
  // Away with an open panel, and back after it. The menu button would end it for good.
  await client.setViewportSize(UPRIGHT);
  await client.keyboard.press('Control+Alt+Shift+KeyO');
  assert.equal(await shown(), false);
  await closePanel(client);
  await beside('after Settings');
  await clear();
  await drag(page, 100, 600);
  assert.equal(await shown(), false, 'after a drag');
  assert.deepEqual(await sent(), []);
  await client.reload();
  await live(client);
  await client.waitForTimeout(500);
  assert.equal(await shown(), false, 'once per device');

  // Someone who has had the card for long gets it too. It goes with a tap on it or on the button.
  const again = async () => {
    await client.evaluate(() => localStorage.removeItem('ws-ui'));
    await client.reload();
    await live(client);
    await beside('again');
  };
  await again();
  await clear();
  await client.tap(HELP);
  assert.equal(await shown(), false, 'after a tap on it');
  assert.deepEqual(await sent(), []);
  await again();
  await client.waitForFunction((w) => window.__said.includes(w), words, { timeout: 5000 });
  await client.keyboard.press('Control+Alt+Shift+KeyO');
  await closePanel(client);
  await client.waitForTimeout(1500);
  const heard = await said();
  assert.match(heard.at(-2), /^Connected to /, 'heard before it');
  assert.deepEqual(heard.filter((w) => w === words), [words], 'said once');
  assert.equal(heard.at(-1), words);
  await client.reload();
  await live(client);
  await client.waitForTimeout(500);
  assert.equal(await shown(), false, 'once, also when nobody touched it');
  await again();
  await openMenu(client);
  await closeWithMenu(client);
  assert.equal(await shown(), false, 'after a tap on the button');
  // Not again with the next connection.
  await fromMenu(client, '#connect');
  await client.tap('#connect-big');
  await live(client);
  await host.waitForTimeout(500);
  assert.equal(await shown(), false);
  assert.deepEqual(errors, []);
});

test('wherever the button is, the card and the list leave it free, and Settings has the whole stage', { timeout: 180000 }, async (t) => {
  const page = await start(t, PHONE, { card: true });
  const { client, errors } = page;
  await client.waitForSelector(CARD);
  const everywhere = async (check) => {
    // The last one is so small that the card and the list have little room.
    for (const [width, height] of [...SIZES, [480, 320]]) {
      await client.setViewportSize({ width, height });
      for (const right of [false, true]) {
        for (const share of [0.02, 0.35, 0.65, 0.98]) {
          const [stage] = await boxes(client, '#stage');
          await drag(page, right ? width - 40 : 40, stage.top + (stage.bottom - stage.top) * share);
          const at = await middle(client);
          assert.equal(at.x > width / 2, right);
          await check(`${width}x${height}, ${right ? 'right' : 'left'} at ${share}`);
        }
      }
    }
  };
  const inside = (box, stage) => box.left >= 0 && box.right <= stage.right && box.top >= stage.top && box.bottom <= stage.bottom + 0.01;
  await everywhere(async (where) => {
    const [card, button, stage] = await boxes(client, CARD, BUTTON, '#stage');
    assert.ok(apart(card, button), `${where}: ${JSON.stringify([card, button])}`);
    assert.ok(inside(card, stage) && card.right - card.left >= 240, `${where}: ${JSON.stringify(card)}`);
  });
  await client.tap('#gesture-ok');
  await fromMenu(client, '#touch-fullscreen');
  await everywhere(async (where) => {
    await openMenu(client);
    const [menu, button, stage, disconnect] = await boxes(client, '#menu', BUTTON, '#stage', '#connect');
    assert.ok(apart(menu, button) && inside(menu, stage), `${where}, list: ${JSON.stringify([menu, button])}`);
    // A finger that misses the button does not end the session.
    const gap = Math.max(button.left - disconnect.right, disconnect.left - button.right, button.top - disconnect.bottom, disconnect.top - button.bottom);
    assert.ok(gap >= 22, `${where}: Disconnect is ${gap} px from the button`);
    await client.tap('#touch-settings');
    const [more, hidden] = await boxes(client, '#more', BUTTON);
    assert.equal(hidden, null, `${where}: over Settings`);
    assert.ok(inside(more, stage) && more.right - more.left >= 300 && more.bottom - more.top >= stage.bottom - stage.top - 13, `${where}, Settings: ${JSON.stringify(more)}`);
    await client.tap('#more-close');
    assert.equal(await isOpen(client, 'more'), false, where);
    assert.deepEqual(await boxes(client, BUTTON), [button], `${where}: back where it was`);
  });
  assert.deepEqual(errors, []);
});

test('without a connection it waits at the top right, over nothing, and then goes back to its place', { timeout: 120000 }, async (t) => {
  const page = await start(t);
  const { host, client, errors, cdp } = page;
  await drag(page, 40, 500);
  const own = await middle(client);
  const kept = await stored(client);
  // With three PCs saved beside this one.
  await client.evaluate(() => {
    localStorage.setItem('ws-hosts', JSON.stringify([1, 2, 3].map((n) => ({ id: `pc${n}`, origin: `https://pc${n}.invalid`, token: 't', name: `PC ${n}`, added: n }))));
  });
  await client.reload();
  await live(client);
  near(await middle(client), own, 'connected');
  const parked = async (what) => {
    for (const [width, height] of SIZES) {
      const notched = { 390: { top: 47, right: 0, bottom: 34, left: 0 }, 844: NOTCH }[width];
      for (const insets of notched ? [NONE, notched] : [NONE]) {
        const where = `${what}, ${width}x${height}, notch ${insets !== NONE}`;
        await client.setViewportSize({ width, height });
        await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets });
        await client.waitForTimeout(100);
        near(await middle(client), { x: width - insets.right - 30, y: insets.top + 42 }, where);
        const under = await client.evaluate(() => {
          const scroller = document.getElementById('stage-connect');
          scroller.scrollTop = 0;
          const b = document.getElementById('menu-button').getBoundingClientRect();
          return [...scroller.querySelectorAll('p, h1, h2, button')].filter((el) => el.checkVisibility()).filter((el) => {
            const r = el.getBoundingClientRect();
            return r.right > b.left && r.left < b.right && r.bottom > b.top && r.top < b.bottom;
          }).map((el) => el.textContent);
        });
        assert.deepEqual(under, [], where);
      }
      await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets: NONE });
    }
    await client.setViewportSize(UPRIGHT);
  };
  await fromMenu(client, '#connect');
  await client.waitForSelector('#pc-add');
  assert.equal(await client.locator('#stage-connect button:visible').count(), 14);
  await parked('not connected');
  // Dragged, it goes back.
  await drag(page, 60, 700);
  near(await middle(client), { x: 360, y: 42 }, 'after a drag');
  assert.equal(await stored(client), kept);
  await client.tap('#connect-big');
  await live(client);
  near(await middle(client), own, 'connected again');
  // A failure, with all the words it can have.
  await host.waitForFunction(() => window.__control?.readyState === 'open');
  await host.evaluate(() => window.__control.send(JSON.stringify({ type: 'bye', reason: 'replaced' })));
  await client.waitForFunction(() => document.getElementById('stage-title').textContent === 'Another browser took over');
  await parked('failed');

  // It is seen to go, or not where that is not wanted.
  const glides = () => client.evaluate(() => new Promise((done) => {
    const button = document.getElementById('menu-button');
    const from = button.style.transform;
    let runs = false;
    button.addEventListener('transitionrun', (e) => { runs ||= e.propertyName === 'transform' && !e.pseudoElement; });
    const look = () => (button.style.transform === from ? setTimeout(look, 20) : setTimeout(() => done(runs), 300));
    look();
  }));
  for (const reducedMotion of ['no-preference', 'reduce']) {
    await client.emulateMedia({ reducedMotion });
    await client.tap('#connect-big');
    await live(client);
    await client.waitForTimeout(300);
    const moved = glides();
    await fromMenu(client, '#connect');
    assert.equal(await moved, reducedMotion === 'no-preference', reducedMotion);
  }
  assert.deepEqual(errors, []);
});

test('its dots are as bright when it is faint', { timeout: 60000 }, async (t) => {
  const page = await start(t);
  const { client, host, errors } = page;
  await client.evaluate(() => { navigator.mediaDevices.getUserMedia = async () => new AudioContext().createMediaStreamDestination().stream; });
  const dots = () => client.evaluate(() => {
    const b = document.getElementById('menu-button').getBoundingClientRect();
    return ['mic-dot', 'wait-dot'].map((id) => {
      const el = document.getElementById(id);
      if (!el.checkVisibility({ opacityProperty: true })) return null;
      const r = el.getBoundingClientRect();
      let opacity = 1;
      for (let n = el; n; n = n.parentElement) opacity *= getComputedStyle(n).opacity;
      const [red, , blue] = getComputedStyle(el).backgroundColor.match(/\d+/g).map(Number);
      return { opacity, colour: red > blue ? 'red' : 'blue', inside: r.left >= b.left && r.right <= b.right && r.top >= b.top && r.bottom <= b.bottom, px: r.width };
    });
  });
  const dot = (colour) => ({ opacity: 1, colour, inside: true, px: 14 });
  assert.deepEqual(await dots(), [null, null]);
  await openMenu(client);
  await client.tap('#mic-toggle');
  await closeWithMenu(client);
  await client.waitForSelector('#mic-dot', { state: 'visible', timeout: 3000 });
  assert.deepEqual(await dots(), [dot('red'), null]);
  await host.evaluate(() => window.mockShareFile(1, 'notes.txt', 'hi'));
  await client.waitForSelector('#wait-dot', { state: 'visible', timeout: 3000 });
  await client.waitForFunction(() => getComputedStyle(document.getElementById('menu-button'), '::before').opacity === '0.5', null, { timeout: 15000 });
  assert.deepEqual(await dots(), [dot('red'), dot('blue')], 'faint');
  await client.getByRole('button', { name: 'Menu, microphone on, file waiting', exact: true }).tap();
  await client.tap('#files-toggle');
  await client.tap('#files-close');
  assert.deepEqual(await dots(), [dot('red'), null], 'seen');
  await fromMenu(client, '#connect');
  assert.deepEqual(await dots(), [null, null], 'disconnected');
  assert.deepEqual(errors, []);
});

test('the phone keyboard moves it up only as far as needed, and it comes back', { timeout: 90000 }, async (t) => {
  const page = await start(t);
  const { client, errors, cdp } = page;
  await fromMenu(client, '#touch-fullscreen');
  await drag(page, 40, 700);
  const low = await middle(client);
  const kept = await stored(client);
  await fromMenu(client, '#kbd-toggle');
  // iOS: the page is fitted to what the keyboard leaves. Android: the window itself is smaller.
  const ios = (px) => client.evaluate((h) => document.documentElement.style.setProperty('--app-height', h), px ? `${px}px` : '');
  const android = (px) => cdp.send('Emulation.setDeviceMetricsOverride', { width: 390, height: px || 844, deviceScaleFactor: 1, mobile: true });
  for (const [name, keyboard] of Object.entries({ ios, android })) {
    await keyboard(508);
    near(await middle(client), { x: 30, y: 508 - 30 }, `${name}: above the keyboard`);
    await keyboard(760);
    near(await middle(client), low, `${name}: there is room`);
    await keyboard(71);
    assert.deepEqual(await boxes(client, BUTTON), [null], `${name}: no room for it`);
    await keyboard(0);
    near(await middle(client), low, `${name}: back`);
  }
  // The list closes the keyboard: the button stays where the finger was until the keyboard is gone.
  await android(508);
  await openMenu(client);
  near(await middle(client), { x: 30, y: 508 - 30 }, 'the keyboard still going');
  await android(0);
  near(await middle(client), low, 'the keyboard gone');
  assert.equal(await stored(client), kept);
  assert.deepEqual(errors, []);
});

test('two taps on it while the phone keyboard is up open and close the list, whatever moves under them', { timeout: 180000 }, async (t) => {
  const page = await start(t);
  const { client, host, errors, clear, sent } = page;
  // As on iOS: the page is fitted to what the keyboard leaves, and gets the rest back 250 ms after
  // the text field has lost the focus.
  let keyboard = 0;
  await client.evaluate(() => {
    const input = document.getElementById('kbd-input');
    const height = (px) => document.documentElement.style.setProperty('--app-height', px);
    input.addEventListener('focus', () => height(`${window.__left}px`));
    input.addEventListener('blur', () => setTimeout(() => height(''), 250));
  });
  const typing = async () => {
    await client.evaluate((px) => { window.__left = window.innerHeight - px; }, keyboard);
    await fromMenu(client, '#kbd-toggle');
    await client.waitForTimeout(400);
    return middle(client);
  };
  const under = ({ x, y }) => client.evaluate(([x, y]) => document.elementFromPoint(x, y)?.closest('#menu button, #menu select')?.id ?? '', [x, y]);
  // The keyboards that put the button where each entry in its column will be, 30 px above them.
  await openMenu(client);
  const entries = await client.evaluate((x) => [...document.querySelectorAll('#menu :is(button, select)')].map((el) => [el.id, el.getBoundingClientRect()])
    .filter(([, b]) => b.left < x && b.right > x).map(([id, b]) => [id, window.innerHeight - 30 - Math.round((b.top + b.bottom) / 2)]), (await middle(client)).x);
  await closeWithMenu(client);
  assert.ok(entries.length > 3 && entries[0][0] === 'connect', JSON.stringify(entries));
  await clear();
  for (const [entry, px] of entries) {
    keyboard = px;
    for (const gap of [250, 350, 700]) {
      const at = await typing();
      await client.touchscreen.tap(at.x, at.y);
      await client.waitForTimeout(gap);
      if (gap > 300) assert.equal(await under(at), entry);
      await client.touchscreen.tap(at.x, at.y);
      const where = `${entry}, ${gap} ms`;
      await client.waitForTimeout(400);
      assert.deepEqual([await isOpen(client, 'menu'), await isOpen(client, 'more'), await client.textContent('#status')], [false, false, 'Connected'], where);
      assert.equal(await client.evaluate(() => document.activeElement.id), 'menu-button', where);
    }
  }
  assert.deepEqual(await sent(), []);

  // An entry elsewhere works at once.
  [[, keyboard]] = entries;
  let at = await typing();
  await client.touchscreen.tap(at.x, at.y);
  await client.waitForTimeout(350);
  await client.tap('#mouse-toggle');
  assert.equal(await client.textContent('#mouse-toggle'), 'Touch: Direct');
  await closeWithMenu(client);
  // And the one there does once the list has been still for a second.
  at = await typing();
  await client.touchscreen.tap(at.x, at.y);
  await client.waitForTimeout(1400);
  assert.equal(await under(at), 'connect');
  await client.touchscreen.tap(at.x, at.y);
  await client.waitForFunction(() => document.getElementById('stage-title').textContent === 'Not connected');
  assert.deepEqual(errors, []);
});

test('a keyboard that leaves the window wider than tall does not count as turning the phone', { timeout: 90000 }, async (t) => {
  const page = await start(t);
  const { client, errors } = page;
  await client.setViewportSize(SIDEWAYS);
  await drag(page, 800, 100);
  await client.setViewportSize(UPRIGHT);
  await drag(page, 40, 700);
  const low = await middle(client);
  const kept = await place(client);
  await fromMenu(client, '#kbd-toggle');
  await client.setViewportSize({ width: 390, height: 380 });
  assert.equal(await client.evaluate(() => matchMedia('(orientation: portrait)').matches), false);
  const [stage] = await boxes(client, '#stage');
  near(await middle(client), { x: 30, y: stage.bottom - 30 }, 'still the place upright');
  await drag(page, 380, 250);
  assert.deepEqual((await place(client)).sideways, kept.sideways);
  assert.equal((await place(client)).upright.side, 'right');
  await client.setViewportSize(UPRIGHT);
  near(await middle(client), { x: 360, y: 250 }, 'the keyboard gone');
  assert.ok(low.y > 600);
  // Turned with the keyboard away.
  await client.setViewportSize(SIDEWAYS);
  assert.ok((await middle(client)).x > 422);
  near({ x: 0, y: (await middle(client)).y }, { x: 0, y: 100 }, 'turned');
  assert.deepEqual(errors, []);
});

test('Settings moves it to the other side at its usual height, and Reset forgets its places', { timeout: 90000 }, async (t) => {
  const page = await start(t, PHONE, { stored: { 'ws-ui': '{"v":1,"button":{"upright":{"side":"middle","y":4},"sideways":7},"seen":' } });
  const { client, errors } = page;
  client.on('dialog', (d) => d.accept().catch(() => {}));
  const [b] = await boxes(client, BUTTON);
  assert.deepEqual([b.right, b.bottom], [382, 804], 'damaged storage gives the usual place');
  await drag(page, 300, 300);
  const settings = async (button) => {
    await openSettings(client);
    await client.tap(button);
    await closePanel(client);
    return middle(client);
  };
  near(await settings('#menu-side'), { x: 30, y: 782 }, 'to the left');
  assert.equal(await client.textContent('#message-line'), 'Menu button moved to the left');
  near(await settings('#menu-side'), { x: 360, y: 782 }, 'to the right');
  await drag(page, 60, 300);
  await client.setViewportSize(SIDEWAYS);
  const usual = await middle(client);
  await drag(page, 60, 200);
  await settings('#reset-settings');
  near(await middle(client), usual, 'reset, sideways');
  await client.setViewportSize(UPRIGHT);
  near(await middle(client), { x: 360, y: 782 }, 'reset, upright');
  assert.deepEqual(JSON.parse(await stored(client)), { v: 1, button: { upright: null, sideways: null }, seen: { button: true, handle: false } });
  assert.deepEqual(errors, []);
});

test('a mouse drags it too, and its click opens the list once', { timeout: 90000 }, async (t) => {
  const page = await start(t, { viewport: { width: 1280, height: 720 }, hasTouch: true });
  const { client, errors, clear, sent } = page;
  await client.touchscreen.tap(400, 300);
  await client.waitForSelector(BUTTON);
  await client.waitForTimeout(300);
  await clear();
  const at = await middle(client);
  await client.mouse.move(at.x, at.y);
  await client.mouse.down({ button: 'right' });
  await client.mouse.move(at.x - 300, at.y - 200, { steps: 3 });
  await client.mouse.up({ button: 'right' });
  assert.equal(await isOpen(client, 'menu'), false, 'the right button');
  near(await middle(client), at, 'the right button');
  await client.mouse.move(at.x, at.y);
  await client.mouse.down();
  await client.mouse.move(500, 400, { steps: 5 });
  await client.mouse.up();
  await client.waitForTimeout(100);
  assert.equal(await isOpen(client, 'menu'), false);
  const left = await middle(client);
  assert.ok(left.x < 80 && Math.abs(left.y - 400) < 0.6, JSON.stringify(left));
  assert.deepEqual(await sent(), []);
  await client.mouse.click(left.x, left.y);
  await client.waitForTimeout(100);
  assert.equal(await isOpen(client, 'menu'), true);
  assert.deepEqual(errors, []);
});
