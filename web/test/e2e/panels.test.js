// Settings, Files and the menu button's list hold the keyboard and mouse while open, close on Esc and hand focus back; and
// the list of touch gestures, in Settings and on the first touch connection.
import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdir } from 'node:fs/promises';
import { chromium } from 'playwright';
import { startDevServer } from '../lib/dev-server.js';
import { closeWithMenu, dropFiles, fromMenu, openFiles, openMenu, openSettings } from '../lib/menu.js';

const ARGS = ['--autoplay-policy=no-user-gesture-required', '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows'];
const DESKTOP = { viewport: { width: 1280, height: 720 } };
const touchScreen = (width, height) => ({ viewport: { width, height }, isMobile: true, hasTouch: true });
const PHONE = touchScreen(390, 844);
const LANDSCAPE = touchScreen(844, 390);
// Set to a directory to keep pictures of the gesture help.
const SHOTS = process.env.HELP_SHOTS;

async function start(t, context, { fake = false, init = null } = {}) {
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
  if (fake) await client.addInitScript(() => { Element.prototype.requestFullscreen = () => Promise.reject(new Error('iPhone')); });
  if (init) await client.addInitScript(init);
  await client.goto(`${base}/`);
  await client.waitForSelector('#pair:not([hidden])');
  await client.click('#pair-start');
  await host.waitForFunction(() => window.mockPairingCode);
  await client.fill('#pair-code', await host.evaluate(() => window.mockPairingCode));
  await client.click('#pair-confirm');
  await live(client);
  await host.waitForFunction(() => window.mockLog.some((e) => e.ev === 'handoff'));
  const press = (selector) => (context.hasTouch ? client.tap(selector) : client.click(selector));
  const clear = () => host.evaluate(() => { window.mockLog.length = 0; });
  // What reached the host, apart from letting go of everything.
  const sent = async () => (await host.evaluate(() => window.mockLog)).filter((e) => e.ev === 'input' && e.type !== 'release-all');
  return { host, client, errors, press, clear, sent };
}

const live = (client) => client.waitForFunction(() => document.getElementById('stage-connect').hidden
  && document.getElementById('video').videoWidth > 0, null, { timeout: 20000 });
const focused = (client) => client.evaluate(() => document.activeElement.id || document.activeElement.tagName);
const isOpen = (client, panel) => client.evaluate((c) => document.body.classList.contains(c), `${panel}-open`);
const share = async (host, client) => {
  await host.evaluate(() => window.mockShareFile(1, 'note.txt', 'hi'));
  await client.waitForSelector('#files-toggle:not([hidden])', { state: 'attached' });
};
const enterFullscreen = async (client, press, button) => {
  if (button === '#touch-fullscreen') await openMenu(client);
  await press(button);
  await client.waitForFunction(() => document.body.classList.contains('immersive'));
};

// Keys, Tab and Esc with a panel open: Tab walks its controls, Esc closes it, the host hears nothing.
async function panelKeys({ client, clear, sent }, panel, where) {
  await client.waitForTimeout(200);
  await clear();
  await client.keyboard.press('a');
  const seen = new Set();
  for (let i = 0; i < 3; i++) {
    await client.keyboard.press('Tab');
    assert.equal(await client.evaluate((id) => document.getElementById(id).contains(document.activeElement), panel), true, `${where}: Tab ${i + 1} is at ${await focused(client)}`);
    seen.add(await client.evaluate(() => document.activeElement.outerHTML));
  }
  if (panel !== 'files') assert.equal(seen.size, 3, `${where}: Tab does not move`);
  // Both ways round.
  const ends = await client.evaluate((id) => {
    const controls = [...document.getElementById(id).querySelectorAll('button, select, input')]
      .filter((el) => !el.disabled && el.getClientRects().length);
    controls.forEach((el, i) => { el.dataset.end = i === 0 ? 'first' : i === controls.length - 1 ? 'last' : ''; });
    controls[0].focus();
    return controls.length;
  }, panel);
  const end = () => client.evaluate(() => document.activeElement.dataset.end);
  await client.keyboard.press('Shift+Tab');
  assert.equal(await end(), ends > 1 ? 'last' : 'first', `${where}: Shift+Tab from the first`);
  await client.keyboard.press('Tab');
  assert.equal(await end(), 'first', `${where}: Tab from the last`);
  for (const [key, into] of [['Shift+Tab', ends > 1 ? 'last' : 'first'], ['Tab', 'first']]) {
    await client.evaluate(() => document.activeElement.blur());
    await client.keyboard.press(key);
    assert.equal(await end(), into, `${where}: ${key} from outside the panel`);
  }
  await client.keyboard.press('Escape');
  assert.equal(await isOpen(client, panel), false, `${where}: Esc`);
  await client.waitForTimeout(300);
  assert.deepEqual(await sent(), [], where);
}

// With no panel open a key reaches the host.
async function keyArrives({ host, client, clear }) {
  await clear();
  await client.keyboard.press('b');
  await host.waitForFunction(() => window.mockLog.some((e) => e.type === 'key'));
}

test('desktop: Settings and Files hold the keys, close on Esc and give focus back', { timeout: 120000 }, async (t) => {
  const page = await start(t, DESKTOP);
  const { host, client, errors } = page;
  await share(host, client);
  await client.evaluate(() => {
    const mode = document.getElementById('mouse-mode');
    mode.value = 'absolute';
    mode.dispatchEvent(new Event('change'));
  });
  // The pointer rests on the stream, so the keys are the host's until a panel takes them.
  const restOnStage = () => client.mouse.move(200, 500);
  for (const [panel, toggle] of [['more', 'more-toggle'], ['files', 'files-toggle']]) {
    await client.click(`#${toggle}`);
    await restOnStage();
    await panelKeys(page, panel, panel);
    assert.equal(await focused(client), toggle, `${panel}: after Esc`);
    await client.click(`#${toggle}`);
    await client.click(`#${toggle}`);
    assert.equal(await isOpen(client, panel), false);
    assert.equal(await focused(client), toggle, `${panel}: after its button`);
  }
  // Opened by the hotkey there is no opener: the stage.
  await restOnStage();
  await client.keyboard.press('Control+Alt+Shift+KeyO');
  await panelKeys(page, 'more', 'hotkey');
  assert.equal(await focused(client), 'stage');
  await restOnStage();
  await keyArrives(page);
  // The menu button is for touch; its list opens with a shortcut, without what types.
  assert.equal(await client.isVisible('#menu-button'), false);
  await client.keyboard.press('Control+Alt+Shift+KeyB');
  await client.waitForTimeout(200);
  await page.clear();
  assert.deepEqual(await client.$$eval('#menu button', (els) => els.filter((el) => el.checkVisibility()).map((el) => el.textContent)), ['Fullscreen', 'Settings']);
  assert.equal(await focused(client), 'touch-fullscreen');
  await client.keyboard.press('a');
  await client.keyboard.press('Escape');
  assert.equal(await isOpen(client, 'menu'), false);
  assert.equal(await focused(client), 'stage');
  await client.waitForTimeout(300);
  assert.deepEqual(await page.sent(), []);
  // Enter held on an entry: the pointer rests on the stream, so what follows would be the host's.
  await restOnStage();
  await client.keyboard.press('Control+Alt+Shift+KeyB');
  await client.waitForTimeout(200);
  await page.clear();
  for (let i = 0; i < 4; i++) await client.keyboard.down('Enter');
  await client.waitForFunction(() => document.body.classList.contains('immersive'));
  await client.keyboard.down('Enter');
  await client.keyboard.up('Enter');
  await client.waitForTimeout(300);
  assert.deepEqual((await page.sent()).filter((e) => e.type === 'key'), []);
  await keyArrives(page);
  await client.keyboard.press('Control+Alt+Shift+KeyF');
  await client.waitForFunction(() => !document.body.classList.contains('immersive'));
  await restOnStage();
  await keyArrives(page);

  // Going into fullscreen closes a panel, which then holds nothing.
  await client.click('#files-toggle');
  await client.keyboard.press('Control+Alt+Shift+KeyF');
  await client.waitForFunction(() => document.body.classList.contains('immersive'));
  assert.equal(await isOpen(client, 'files'), false);
  await restOnStage();
  await keyArrives(page);
  await client.mouse.move(600, 10);
  await client.click('#fs-settings');
  // The pointer rests where the button is while Esc closes the panel.
  const button = await client.locator('#fs-settings').boundingBox();
  await client.mouse.move(button.x + button.width / 2, button.y + button.height / 2);
  await panelKeys(page, 'more', 'fullscreen');
  assert.equal(await client.isVisible('#fs-settings'), false);
  assert.equal(await focused(client), 'stage');
  await page.clear();
  await client.mouse.down();
  await client.mouse.up();
  await host.waitForFunction(() => window.mockLog.some((e) => e.type === 'mouse-button' && !e.down), null, { timeout: 5000 });
  assert.deepEqual(errors, []);
});

// The panels are gone and Tab is the pairing form's.
async function formHasKeys(client, form, field) {
  await client.waitForSelector(`#${form}:not([hidden])`);
  for (const panel of ['more', 'files']) assert.equal(await isOpen(client, panel), false, `${panel} under ${form}`);
  await client.focus(`#${field}`);
  await client.keyboard.press('Tab');
  const next = await focused(client);
  assert.notEqual(next, field, 'Tab does not move');
  assert.equal(await client.evaluate((id) => document.getElementById(id).contains(document.activeElement), form), true, `Tab is at ${next}`);
  await client.keyboard.press('Shift+Tab');
  assert.equal(await focused(client), field, 'Shift+Tab does not come back');
}

// Pairs again without the pointer; no panel comes back and the host hears the keys.
async function pairByKeyboard(page) {
  const { host, client } = page;
  await host.evaluate(() => { window.mockPairingCode = null; });
  await client.focus('#pair-start');
  await client.keyboard.press('Enter');
  await host.waitForFunction(() => window.mockPairingCode);
  await client.waitForSelector('#pair-code:focus');
  await client.keyboard.type(await host.evaluate(() => window.mockPairingCode));
  await client.keyboard.press('Enter');
  await live(client);
  for (const panel of ['more', 'files']) assert.equal(await isOpen(client, panel), false, `${panel} after pairing`);
  await client.evaluate(() => {
    const mode = document.getElementById('mouse-mode');
    mode.value = 'absolute';
    mode.dispatchEvent(new Event('change'));
  });
  await client.mouse.move(200, 500);
  await keyArrives(page);
}

const revoke = async (host) => {
  await host.waitForFunction(() => window.__control?.readyState === 'open');
  await host.evaluate(() => window.__control.send(JSON.stringify({ type: 'bye', reason: 'revoked' })));
};

test('unpairing from Settings closes it, and the pairing form has the keys', { timeout: 90000 }, async (t) => {
  const page = await start(t, DESKTOP);
  const { client, errors } = page;
  client.on('dialog', (d) => d.accept());
  await client.click('#more-toggle');
  await client.click('#unpair');
  await formHasKeys(client, 'pair', 'device-name');
  await pairByKeyboard(page);
  assert.deepEqual(errors, []);
});

for (const [panel, toggle] of [['more', 'more-toggle'], ['files', 'files-toggle']]) {
  test(`a revoke with ${panel} open closes it, and the pairing form has the keys`, { timeout: 90000 }, async (t) => {
    const page = await start(t, DESKTOP);
    const { host, client, errors } = page;
    await share(host, client);
    await client.click(`#${toggle}`);
    assert.equal(await isOpen(client, panel), true);
    await client.context().clearCookies();
    await revoke(host);
    await formHasKeys(client, 'pair', 'device-name');
    await pairByKeyboard(page);
    assert.deepEqual(errors, []);
  });
}

test('Add a PC for a saved PC that revoked closes the open panel and takes the keys', { timeout: 90000 }, async (t) => {
  const { client, errors } = await start(t, DESKTOP);
  const other = (await startDevServer(t)).replace('127.0.0.1', 'localhost');
  const host = await (await client.context().browser().newContext()).newPage();
  await host.goto(`${other}/dev/mock-host.html`);
  await host.waitForFunction(() => window.mockLog?.some((e) => e.ev === 'signaling-open'));
  await client.click('#connect');
  await client.click('#pc-add');
  await client.fill('#add-address', other);
  await client.click('#add-start');
  await host.waitForFunction(() => window.mockPairingCode);
  await client.fill('#add-code', await host.evaluate(() => window.mockPairingCode));
  await client.click('#add-confirm');
  await live(client);
  await client.click('#more-toggle');
  await client.route(`${other}/api/session`, (route) => route.fulfill({ status: 401, contentType: 'application/json', body: '{"paired":false}', headers: { 'access-control-allow-origin': '*' } }));
  await revoke(host);
  await client.waitForSelector('#add-pc:not([hidden])');
  assert.equal(await focused(client), 'add-address');
  await formHasKeys(client, 'add-pc', 'add-address');
  assert.deepEqual(errors, []);
});

const TOUCH = [
  { name: 'phone', context: PHONE },
  { name: 'phone sideways', context: LANDSCAPE },
  { name: 'iPhone fill-window', context: PHONE, fake: true, fullscreen: true },
  { name: 'Android fullscreen', context: LANDSCAPE, fullscreen: true },
];
for (const { name, context, fake, fullscreen } of TOUCH) {
  test(`${name}: after touches and the keyboard, Esc closes the panel and the host hears nothing`, { timeout: 120000 }, async (t) => {
    const page = await start(t, context, { fake });
    const { host, client, errors, press } = page;
    await share(host, client);
    await press('#gesture-ok');
    if (fullscreen) await enterFullscreen(client, press, '#touch-fullscreen');
    // Each panel, the button that closes it and how it opens: all from the menu button, which has the
    // focus after them.
    const panels = [
      ['menu', 'menu-button', () => openMenu(client)],
      ['more', 'more-close', () => openSettings(client)],
      ['files', 'files-close', () => openFiles(client)],
    ];
    const { width, height } = context.viewport;
    for (const [panel, close, open] of panels) {
      await client.touchscreen.tap(width / 2, height / 2);
      await fromMenu(client, '#kbd-toggle');
      assert.equal(await focused(client), 'kbd-input');
      await open();
      await panelKeys(page, panel, `${name} ${panel}`);
      assert.equal(await focused(client), 'menu-button');
      await open();
      await press(`#${close}`);
      assert.equal(await isOpen(client, panel), false);
      assert.equal(await focused(client), 'menu-button');

      // A tap on the stream beside the panel closes it and brings up no keyboard.
      await open();
      await client.touchscreen.tap(3, height - 40);
      await client.waitForSelector(`#${panel}`, { state: 'hidden' });
      assert.notEqual(await focused(client), 'kbd-input');
    }
    assert.deepEqual(errors, []);
  });
}

// The panels' own Close button: at the top at every size, however far they are scrolled.
const CLOSING = [
  { name: 'phone', context: PHONE, sizes: [[320, 568], [390, 844], [844, 390], [667, 375], [568, 320]] },
  { name: 'iPhone fill-window', context: PHONE, fake: true, fullscreen: true, sizes: [[320, 568], [390, 844], [844, 390], [667, 375], [568, 320]] },
  { name: 'desktop window', context: DESKTOP, sizes: [[1280, 720], [800, 400]] },
  { name: 'desktop fullscreen', context: DESKTOP, fullscreen: true, sizes: [[1280, 720]] },
];
for (const { name, context, fake, fullscreen, sizes } of CLOSING) {
  test(`${name}: Settings and Files keep their Close button in sight, and it closes them`, { timeout: 120000 }, async (t) => {
    const { host, client, errors, press, clear, sent } = await start(t, context, { fake });
    const touch = !!context.hasTouch;
    // Enough of them to scroll.
    await host.evaluate(() => { for (let i = 1; i <= 30; i++) window.mockShareFile(i, `file ${i}.txt`, 'hi'); });
    await client.waitForFunction(() => document.getElementById('files-toggle').textContent === 'Files (30)');
    if (touch) await press('#gesture-ok');
    if (fullscreen) await enterFullscreen(client, press, touch ? '#touch-fullscreen' : '#fullscreen');
    await client.waitForTimeout(300);
    for (const [width, height] of sizes) {
      if (!fullscreen || touch) await client.setViewportSize({ width, height });
      const open = {
        more: () => (touch ? openSettings(client) : fullscreen ? client.keyboard.press('Control+Alt+Shift+KeyO') : press('#more-toggle')),
        files: () => (touch ? openFiles(client) : fullscreen ? dropFiles(host, client) : press('#files-toggle')),
      };
      for (const panel of ['more', 'files']) {
        const where = `${name} ${width}x${height}, ${panel}`;
        await clear();
        await open[panel]();
        await client.waitForSelector(`#${panel}`, { state: 'visible', timeout: 3000 });
        assert.equal(await client.isVisible('#menu-button'), false, where);
        for (const end of [false, true]) {
          const seen = await client.evaluate(async ([panel, end]) => {
            const el = document.getElementById(panel);
            el.scrollTop = end ? el.scrollHeight : 0;
            await new Promise((r) => { requestAnimationFrame(() => requestAnimationFrame(r)); });
            const close = document.getElementById(`${panel}-close`);
            const b = close.getBoundingClientRect();
            return {
              scrolled: el.scrollTop > 50,
              onTop: [[0.1, 0.1], [0.5, 0.5], [0.9, 0.9]].every(([x, y]) => document.elementFromPoint(b.left + b.width * x, b.top + b.height * y) === close),
              big: b.width >= 43.5 && b.height >= 43.5,
              fits: el.scrollWidth <= el.clientWidth,
              // One row on a phone held sideways.
              low: !document.body.classList.contains('touch') || innerHeight > 500 || close.parentElement.offsetHeight <= 60,
            };
          }, [panel, end]);
          assert.deepEqual(seen, { scrolled: end, onTop: true, big: touch, fits: true, low: true }, where);
        }
        await press(`#${panel}-close`);
        assert.equal(await isOpen(client, panel), false, where);
        assert.equal(await client.isVisible('#menu-button'), touch, where);
        await client.waitForTimeout(200);
        // Only there does a shortcut open Settings, and the keys it starts with go out.
        const shortcut = fullscreen && !touch && panel === 'more';
        assert.deepEqual((await sent()).filter((e) => !shortcut || e.type !== 'key'), [], where);
      }
    }
    assert.deepEqual(errors, []);
  });
}

test('desktop: a click between the controls of a panel does not share the clipboard, closing it does', { timeout: 90000 }, async (t) => {
  const { host, client, errors, clear } = await start(t, DESKTOP);
  await client.context().grantPermissions(['clipboard-read', 'clipboard-write']);
  await client.evaluate(() => { document.getElementById('mouse-mode').value = 'absolute'; document.getElementById('mouse-mode').dispatchEvent(new Event('change')); });
  const shared = async () => {
    await client.waitForTimeout(400);
    return (await host.evaluate(() => window.mockLog)).filter((e) => e.type === 'setClipboard').map((e) => e.text);
  };
  await client.mouse.move(300, 400);
  await client.keyboard.press('Control+Alt+Shift+KeyO');
  await client.evaluate(() => navigator.clipboard.writeText('copied here'));
  await clear();
  await client.click('#set-head .title');
  assert.equal(await focused(client), 'more');
  assert.deepEqual(await shared(), []);
  // Tab goes on into the panel from there.
  await client.keyboard.press('Tab');
  assert.equal(await client.evaluate(() => document.getElementById('more').contains(document.activeElement)), true);
  // Opened with a shortcut, it gives the focus back to the stage.
  await client.keyboard.press('Escape');
  assert.equal(await focused(client), 'stage');
  assert.deepEqual(await shared(), ['copied here']);
  // A press beside the panel focuses the stage while it is still open.
  await client.keyboard.press('Control+Alt+Shift+KeyO');
  await client.click('#set-head .title');
  await client.evaluate(() => navigator.clipboard.writeText('copied later'));
  await client.mouse.move(300, 400);
  await client.mouse.down();
  assert.equal(await focused(client), 'stage');
  assert.equal(await isOpen(client, 'more'), true);
  assert.deepEqual(await shared(), ['copied here']);
  await client.mouse.up();
  await client.waitForSelector('#more', { state: 'hidden' });
  assert.deepEqual(errors, []);
});

test('desktop: after a click between its controls a panel scrolls with the keys, and Tab stays in it', { timeout: 90000 }, async (t) => {
  const { host, client, errors, clear, sent } = await start(t, DESKTOP);
  await host.evaluate(() => { for (let i = 1; i <= 60; i++) window.mockShareFile(i, `file ${i}.txt`, 'hi'); });
  await client.waitForFunction(() => document.getElementById('files-toggle').textContent === 'Files (60)');
  await clear();
  for (const panel of ['files', 'more']) {
    await client.click(`#${panel}-toggle`);
    for (const [key, into] of [['Tab', 0], ['Shift+Tab', -1]]) {
      await client.click(`#${panel} .title`);
      assert.equal(await focused(client), panel);
      await client.keyboard.press(key);
      assert.equal(await client.evaluate(([id, into]) => {
        const controls = [...document.getElementById(id).querySelectorAll('button, select, input')].filter((el) => !el.disabled && el.getClientRects().length);
        return document.activeElement === controls.at(into);
      }, [panel, into]), true, `${panel}: ${key} is at ${await focused(client)}`);
    }
    await client.evaluate((id) => { document.getElementById(id).scrollTop = 0; }, panel);
    await client.click(`#${panel} .title`);
    await client.keyboard.press('PageDown');
    await client.waitForFunction((id) => document.getElementById(id).scrollTop > 100, panel, { timeout: 3000 });
    await client.keyboard.press('Escape');
    assert.deepEqual(await sent(), [], panel);
  }
  assert.deepEqual(errors, []);
});

test('desktop: opened without a pointer, Settings and Files take the focus', { timeout: 90000 }, async (t) => {
  const { host, client, errors, clear, sent } = await start(t, DESKTOP);
  await share(host, client);
  await clear();
  for (const panel of ['more', 'files']) {
    const toggle = `${panel}-toggle`;
    for (const by of ['Enter', 'Space', 'screen reader']) {
      const where = `${panel}, ${by}`;
      await client.focus(`#${toggle}`);
      // A screen reader sends a click and nothing else.
      if (by === 'screen reader') await client.evaluate((id) => document.getElementById(id).click(), toggle);
      else await client.keyboard.press(by);
      assert.equal(await isOpen(client, panel), true, where);
      assert.equal(await client.evaluate((id) => document.activeElement === document.querySelector(`#${id} button`), panel), true, `${where}: at ${await focused(client)}`);
      await client.keyboard.press('Escape');
      assert.equal(await focused(client), toggle, where);
    }
    // The mouse leaves it on the button.
    await client.click(`#${toggle}`);
    assert.equal(await isOpen(client, panel), true);
    assert.equal(await focused(client), toggle);
    await client.click(`#${toggle}`);
  }
  assert.deepEqual(await sent(), []);
  assert.deepEqual(errors, []);
});

// The extra keys type on the host. Where a panel leaves them in sight, a tap only closes it.
const TYPING = [
  { name: 'phone sideways', context: LANDSCAPE },
  { name: 'tablet', context: touchScreen(768, 1024) },
  { name: 'Android fullscreen', context: LANDSCAPE, fullscreen: true },
  { name: 'iPhone fill-window', context: touchScreen(768, 1024), fake: true, fullscreen: true },
];
for (const { name, context, fake, fullscreen } of TYPING) {
  test(`${name}: with a panel open, a tap on a key only closes it`, { timeout: 120000 }, async (t) => {
    const { host, client, errors, press, clear, sent } = await start(t, context, { fake });
    await share(host, client);
    await press('#gesture-ok');
    if (fullscreen) await enterFullscreen(client, press, '#touch-fullscreen');
    await fromMenu(client, '#keys-toggle');
    // The middle of each key that no panel covers.
    const exposed = () => client.evaluate(() => [...document.querySelectorAll('#keys button[data-key^="Arrow"], #keys button[data-key^="F"], #keys button[data-key="Escape"]')]
      .filter((el) => el.getClientRects().length)
      .map((el) => {
        const b = el.getBoundingClientRect();
        const x = b.left + b.width / 2;
        const y = b.top + b.height / 2;
        const top = document.elementFromPoint(x, y);
        return { x, y, covered: !!top.closest('#bar, .panel, #menu-button') };
      })
      .filter((p) => !p.covered));
    const tried = [];
    const panels = [
      ['menu', '#menu-button', () => openMenu(client)],
      ['more', '#more-close', () => openSettings(client)],
      ['files', '#files-close', () => openFiles(client)],
    ];
    for (const [panel, close, open] of panels) {
      await open();
      const [target] = await exposed();
      if (!target) {
        await press(close);
        continue;
      }
      const where = `${name} ${panel}`;
      await client.waitForTimeout(200);
      await clear();
      await client.touchscreen.tap(target.x, target.y);
      await client.waitForSelector(`#${panel}`, { state: 'hidden', timeout: 3000 });
      await client.waitForTimeout(600);
      assert.deepEqual(await sent(), [], where);
      // With the panel gone the same tap types.
      await client.touchscreen.tap(target.x, target.y);
      await host.waitForFunction(() => window.mockLog.some((e) => e.type === 'key' && !e.down), null, { timeout: 5000 })
        .catch(() => assert.fail(`${where}: the next tap sent nothing`));
      tried.push(panel);
    }
    assert.ok(tried.includes('menu') && tried.includes('more'), `${name}: a key was in sight only beside ${tried}`);
    t.diagnostic(`tried ${tried}`);
    assert.deepEqual(errors, []);
  });
}

test('phone: every function is in the list, and only what it is for reaches the host', { timeout: 90000 }, async (t) => {
  const { host, client, errors, press, clear } = await start(t, PHONE, { fake: true });
  await client.context().grantPermissions(['clipboard-read', 'clipboard-write']);
  await press('#gesture-ok');
  await client.waitForTimeout(300);
  // Everything the host got, in every channel, after things have settled; but for the figures the
  // page reports every second by itself.
  const heard = async () => {
    await client.waitForTimeout(400);
    return (await host.evaluate(() => window.mockLog.splice(0))).filter((e) => e.type !== 'clientStats');
  };
  const onlyLetGo = async (what) => {
    assert.deepEqual((await heard()).filter((e) => e.type !== 'release-all'), [], what);
  };
  const keys = async () => (await heard()).filter((e) => e.type === 'key').map((e) => [e.usage, e.down]);

  await clear();
  const inList = () => client.evaluate(() => document.getElementById('menu').contains(document.activeElement));
  await openMenu(client);
  assert.equal(await inList(), false, 'a tap moves no focus into the list');
  await closeWithMenu(client);
  await onlyLetGo('opened and closed');
  // From a keyboard it opens on its first entry.
  assert.equal(await focused(client), 'menu-button');
  await client.keyboard.press('Enter');
  assert.equal(await focused(client), 'kbd-toggle');
  await client.keyboard.press('Escape');
  assert.equal(await focused(client), 'menu-button');
  await onlyLetGo('opened and closed with a keyboard');
  // Held down, a key presses one thing, and its repeats go nowhere.
  const hold = async (key) => {
    for (let i = 0; i < 4; i++) await client.keyboard.down(key);
    await client.keyboard.up(key);
  };
  await hold('Enter');
  assert.equal(await isOpen(client, 'menu'), true);
  assert.equal(await focused(client), 'kbd-toggle');
  for (const key of ['Enter', 'Space']) {
    if (!await isOpen(client, 'menu')) await client.keyboard.press('Control+Alt+Shift+KeyB');
    await client.focus('#kbd-toggle');
    await heard();
    await hold(key);
    assert.equal(await focused(client), 'kbd-input', key);
    await onlyLetGo(`Keyboard chosen by holding ${key}`);
    await client.keyboard.press('Enter');
    assert.deepEqual(await keys(), [[0x28, true], [0x28, false]], `Enter typed after ${key}`);
  }
  await client.keyboard.press('Control+Alt+Shift+KeyB');
  await client.focus('#touch-settings');
  await hold('Enter');
  assert.equal(await isOpen(client, 'more'), true);
  assert.equal(await client.evaluate(() => document.activeElement.dataset.jump), 'set-display', 'the first control of Settings');
  await client.keyboard.press('Escape');
  await heard();
  await openMenu(client);
  await client.touchscreen.tap(30, 400);
  await client.waitForSelector('#menu', { state: 'hidden' });
  await onlyLetGo('closed on the picture');

  // iOS opens the keyboard only for a focus given while the tap is being handled.
  await client.evaluate(() => {
    let inTap = false;
    window.addEventListener('click', () => { inTap = true; }, { capture: true });
    window.addEventListener('click', () => { inTap = false; });
    document.getElementById('kbd-input').addEventListener('focus', () => { window.__openedInTap = inTap; });
  });
  await fromMenu(client, '#kbd-toggle');
  assert.equal(await client.evaluate(() => window.__openedInTap), true);
  assert.equal(await focused(client), 'kbd-input');
  assert.equal(await isOpen(client, 'menu'), false);
  await onlyLetGo('Keyboard');
  await client.evaluate(() => document.activeElement.blur());
  await fromMenu(client, '#keys-toggle');
  assert.equal(await client.isVisible('#keys'), true);
  assert.equal(await focused(client), 'menu-button');
  await onlyLetGo('Extra keys on');
  await fromMenu(client, '#keys-toggle');
  assert.equal(await client.isVisible('#keys'), false);
  await fromMenu(client, '#touch-settings');
  assert.equal(await isOpen(client, 'more'), true);
  assert.equal(await isOpen(client, 'menu'), false);
  await press('#more-close');
  await fromMenu(client, '#touch-fullscreen');
  assert.equal(await client.evaluate(() => document.body.classList.contains('immersive')), true);
  await openMenu(client);
  assert.equal(await client.textContent('#touch-fullscreen'), 'Exit fullscreen');
  await press('#touch-fullscreen');
  assert.equal(await client.evaluate(() => document.body.classList.contains('immersive')), false);
  await onlyLetGo('Extra keys off, Settings, Fullscreen');

  await client.evaluate(() => document.activeElement.blur());
  await fromMenu(client, '#touch-esc');
  assert.equal(await focused(client), 'menu-button');
  assert.deepEqual(await keys(), [[0x29, true], [0x29, false]]);
  await client.evaluate(() => navigator.clipboard.writeText('from the phone'));
  await client.evaluate(() => document.activeElement.blur());
  await fromMenu(client, '#touch-paste');
  assert.equal(await focused(client), 'menu-button');
  assert.deepEqual(await keys(), [[0xe0, true], [0x19, true], [0x19, false], [0xe0, false]]);

  // The shortcut opens it on its first entry and gives the focus to the stream.
  await fromMenu(client, '#kbd-toggle');
  await client.keyboard.press('Control+Alt+Shift+KeyB');
  assert.equal(await focused(client), 'kbd-toggle');
  await client.keyboard.press('Control+Alt+Shift+KeyB');
  assert.equal(await isOpen(client, 'menu'), false);
  assert.equal(await focused(client), 'stage');
  assert.deepEqual(errors, []);
});

for (const [name, context] of [['upright', PHONE], ['sideways', LANDSCAPE]]) {
  test(`phone ${name}: what a desktop has on its toolbar works from the list`, { timeout: 90000 }, async (t) => {
    const init = () => {
      localStorage.setItem('ws-gestures-seen', '1');
      navigator.mediaDevices.getUserMedia = async () => new AudioContext().createMediaStreamDestination().stream;
      // iOS lets the page read the clipboard only while the tap is being handled.
      let inTap = false;
      window.addEventListener('click', () => { inTap = true; }, { capture: true });
      window.addEventListener('click', () => { inTap = false; });
      window.__reads = [];
      const read = navigator.clipboard.readText.bind(navigator.clipboard);
      navigator.clipboard.readText = () => { window.__reads.push(inTap); return read(); };
    };
    const { host, client, errors, clear } = await start(t, context, { init });
    await client.context().grantPermissions(['clipboard-read', 'clipboard-write']);
    // A second PC, whose connection comes to nothing once the test says so.
    let fail;
    await client.routeWebSocket(/127\.0\.0\.1:9\//, (ws) => { fail = () => ws.close(); });
    await client.evaluate(() => localStorage.setItem('ws-hosts', JSON.stringify([{ id: 'other', origin: 'https://127.0.0.1:9', token: 'x', name: 'OTHER' }])));
    await client.reload();
    await live(client);
    await client.waitForSelector('#display-quick:not([hidden])', { state: 'attached' });
    await host.evaluate(() => window.__control.send(JSON.stringify({ type: 'capabilities', clipboard: true, sas: true, hostName: 'MOCK-PC', version: '0.0.0' })));
    await share(host, client);
    await client.waitForSelector('#sas:not([hidden])', { state: 'attached' });
    assert.equal(await client.isVisible('#bar'), false);
    const told = async (type) => (await host.waitForFunction((type) => window.mockLog.find((e) => e.ev === 'control' && e.type === type), type, { timeout: 5000 })).jsonValue();
    const offered = () => client.$$eval('#menu :is(button, select)', (els) => els.filter((el) => el.checkVisibility()).map((el) => (el.tagName === 'SELECT' ? el.id : el.textContent)));

    // These stay in the list, to see what came of it.
    await clear();
    await openMenu(client);
    assert.deepEqual(await offered(), ['Disconnect', 'Keyboard', 'Extra keys', 'Esc', 'Paste', 'Send clipboard', 'display-quick', 'Touch: Trackpad', 'Mic', 'Files (1)', 'Trackpad only', 'Ctrl+Alt+Del', 'Fullscreen', 'Settings', 'pc-quick']);
    await client.selectOption('#display-quick', '1');
    assert.equal((await told('selectDisplay')).id, 1);
    await client.tap('#mouse-toggle');
    assert.equal(await client.textContent('#mouse-toggle'), 'Touch: Direct');
    await client.tap('#mic-toggle');
    assert.equal((await told('setMicEnabled')).enabled, true);
    assert.equal(await client.getAttribute('#mic-toggle', 'aria-pressed'), 'true');
    assert.equal(await isOpen(client, 'menu'), true);

    // These close it.
    await client.tap('#sas');
    await told('secureAttention');
    assert.equal(await isOpen(client, 'menu'), false);
    await client.evaluate(() => navigator.clipboard.writeText('from the phone'));
    await client.evaluate(() => { window.__reads.length = 0; });
    await fromMenu(client, '#clipboard');
    assert.equal((await told('setClipboard')).text, 'from the phone');
    assert.equal(await isOpen(client, 'menu'), false);
    await fromMenu(client, '#touch-paste');
    await host.waitForFunction(() => window.mockLog.some((e) => e.type === 'key' && e.usage === 0x19), null, { timeout: 5000 });
    assert.deepEqual(await client.evaluate(() => window.__reads), [true, true]);
    await openFiles(client);
    assert.deepEqual([await isOpen(client, 'menu'), await client.locator('#files').getByText('note.txt').isVisible()], [false, true]);
    await client.tap('#files-close');

    await openMenu(client);
    await client.focus('#pc-quick');
    await client.selectOption('#pc-quick', 'other');
    await client.waitForFunction(() => /OTHER/.test(document.getElementById('stage-title').textContent), null, { timeout: 5000 });
    assert.deepEqual([await isOpen(client, 'menu'), await client.textContent('#menu-pc')], [true, 'OTHER'], 'open while it connects');
    // Out of the way of the stage's button and its PCs once that has failed.
    await client.waitForTimeout(300);
    assert.equal(await isOpen(client, 'menu'), true);
    await fail();
    await client.waitForSelector('#menu', { state: 'hidden', timeout: 20000 });
    assert.equal(await focused(client), 'menu-button');
    assert.equal(await client.evaluate(() => document.getElementById('connect-big').dataset.act !== 'cancel' && document.getElementById('pcs').checkVisibility()), true);
    await client.locator('#pc-list button', { hasText: 'MOCK-PC' }).first().tap();
    await live(client);
    await fromMenu(client, '#connect');
    await client.waitForFunction(() => document.getElementById('stage-title').textContent === 'Not connected');
    await openMenu(client);
    assert.deepEqual(await offered(), ['Fullscreen', 'Settings']);
    assert.deepEqual(errors, []);
  });
}

test('a first touch on a connected hybrid device brings up the card', { timeout: 90000 }, async (t) => {
  // Its main pointer is a mouse, so it keeps its toolbar.
  const { host, client, errors } = await start(t, DESKTOP);
  assert.equal(await client.isVisible(card), false);
  assert.equal(await client.isVisible('#menu-button'), false);
  const cdp = await client.context().newCDPSession(client);
  const tap = async (x, y) => {
    await cdp.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x, y }] });
    await cdp.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
  };
  await tap(400, 300);
  await client.waitForSelector(card, { timeout: 3000 });
  assert.deepEqual([await client.isVisible('#menu-button'), await client.isVisible('#bar')], [true, true]);
  assert.equal(await client.evaluate(() => document.getElementById('connect').closest('#bar') !== null), true);
  await client.click('#gesture-ok');
  // The list has what the toolbar lacks.
  await client.click('#menu-button');
  assert.deepEqual(await client.$$eval('#menu :is(button, select)', (els) => els.filter((el) => el.checkVisibility()).map((el) => el.textContent)),
    ['Keyboard', 'Extra keys', 'Esc', 'Paste', 'Trackpad only', 'Fullscreen', 'Settings']);
  assert.equal(await client.evaluate(() => document.getElementById('kbd-toggle').getBoundingClientRect().top - document.getElementById('menu').getBoundingClientRect().top), 9, 'the border and the space above the first entry');
  await client.click('#menu-button');
  // A message is still the toolbar's.
  await share(host, client);
  await client.waitForFunction(() => /^Host shared /.test(document.getElementById('status').textContent));
  assert.equal(await client.isVisible('#message-line'), false);
  assert.deepEqual(errors, []);
});

test('a tablet whose mouse goes keeps the focus on the menu button, or on the stage without one', { timeout: 90000 }, async (t) => {
  const { client, errors } = await start(t, DESKTOP);
  const cdp = await client.context().newCDPSession(client);
  // The main pointer: a finger or a mouse.
  const finger = async (enabled) => {
    await cdp.send('Emulation.setTouchEmulationEnabled', { enabled });
    await client.waitForFunction((on) => matchMedia('(pointer: coarse)').matches === on, enabled);
    await client.waitForTimeout(100);
  };
  await client.focus('#mic-toggle');
  await finger(true);
  assert.equal(await client.isVisible('#bar'), false);
  assert.equal(await focused(client), 'menu-button', 'from the toolbar');
  await client.focus('#stage');
  await finger(false);
  assert.equal(await client.isVisible('#bar'), true);
  assert.equal(await focused(client), 'stage', 'nothing took it away');
  await client.click('#more-toggle');
  await client.focus('#mic');
  await finger(true);
  assert.equal(await isOpen(client, 'more'), false);
  assert.equal(await focused(client), 'menu-button', 'from Settings');
  await finger(false);
  await client.click('#connect');
  await client.click('#pc-add');
  await client.focus('#add-address');
  await finger(true);
  assert.equal(await focused(client), 'add-address', 'a form keeps it');
  assert.deepEqual(errors, []);
});

const card = '#gesture-card';
const rows = (client, list) => client.$$eval(`#${list} dt`, (els) => els.map((el) => el.textContent));
// The card is inside the window and leaves the middle third of the stage clear. On the smallest
// phones it scrolls to fit under that.
async function cardIsClear(client, where, scrolls = false) {
  const bad = await client.evaluate(() => {
    const c = document.getElementById('gesture-card').getBoundingClientRect();
    const s = document.getElementById('stage').getBoundingClientRect();
    const over = c.left < s.left + s.width * 2 / 3 && c.right > s.left + s.width / 3
      && c.top < s.top + s.height * 2 / 3 && c.bottom > s.top + s.height / 3;
    const out = c.left < 0 || c.top < 0 || c.right > innerWidth || c.bottom > innerHeight;
    const el = document.getElementById('gesture-card');
    return { over, out, scrolls: el.scrollHeight > el.clientHeight + 1 };
  });
  assert.deepEqual(bad, { over: false, out: false, scrolls }, where);
  const apart = await client.evaluate(() => {
    const [c, b] = ['gesture-card', 'menu-button'].map((id) => document.getElementById(id).getBoundingClientRect());
    return c.right <= b.left || c.bottom <= b.top;
  });
  assert.equal(apart, true, `${where}: the card and the menu button overlap`);
}
const shot = async (client, name) => {
  if (!SHOTS) return;
  await mkdir(SHOTS, { recursive: true });
  await client.screenshot({ path: `${SHOTS}/${name}.png` });
};

for (const { name, context, fake, fullscreen } of [...TOUCH, { name: 'tablet', context: touchScreen(768, 1024) }, { name: 'small phone', context: touchScreen(320, 568) }]) {
  test(`${name}: the gestures show once, and stay two taps away`, { timeout: 120000 }, async (t) => {
    const { host, client, errors, press, clear, sent } = await start(t, context, { fake });
    const file = name.replaceAll(' ', '-');
    await client.waitForSelector(card);
    if (fullscreen) await enterFullscreen(client, press, '#touch-fullscreen');
    await client.waitForTimeout(500);
    const small = name === 'small phone';
    await cardIsClear(client, name, small);
    const cued = () => client.$eval(card, (el) => getComputedStyle(el, '::after').content !== 'none');
    assert.equal(await cued(), small, `${name}: the cue to scroll`);
    await shot(client, `${file}-card`);
    await clear();
    if (small) {
      // A swipe on the card reaches the last gesture, and the cue goes.
      const cdp = await client.context().newCDPSession(client);
      const box = await client.locator(card).boundingBox();
      const [x, y] = [box.x + box.width / 3, box.y + box.height - 40];
      for (let swipe = 0; swipe < 3; swipe++) {
        await cdp.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x, y }] });
        for (let i = 1; i <= 8; i++) await cdp.send('Input.dispatchTouchEvent', { type: 'touchMove', touchPoints: [{ x, y: y - i * 12 }] });
        await client.waitForTimeout(300);
        await cdp.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
      }
      await client.waitForFunction(() => !document.getElementById('gesture-card').classList.contains('more'), null, { timeout: 3000 });
      await shot(client, `${file}-card-end`);
    }
    // Neither the card nor its button is the stream.
    await press('#gesture-title');
    await press('#gesture-ok');
    await client.waitForSelector(card, { state: 'hidden' });
    await client.waitForTimeout(600);
    assert.deepEqual(await sent(), []);

    // Settings, then Controls.
    await openSettings(client);
    await press('#set-jump [data-jump="set-controls"]');
    const whole = () => client.evaluate(() => {
      const panel = document.getElementById('more').getBoundingClientRect();
      const list = document.getElementById('gesture-list').getBoundingClientRect();
      return list.height > 0 && list.top >= panel.top && list.bottom <= panel.bottom + 0.5;
    });
    await shot(client, `${file}-settings`);
    assert.equal(await whole(), true, `${name}: the list is not all in view`);
    assert.ok((await rows(client, 'gesture-list')).includes('Touch and hold, then drag'));
    await shot(client, `${file}-settings`);
    await client.selectOption('#mouse-mode', 'absolute');
    assert.ok((await rows(client, 'gesture-list')).includes('Touch and hold'));
    assert.match(await client.textContent('#gesture-head'), /Direct/);

    await client.reload();
    await live(client);
    await host.waitForTimeout(500);
    assert.equal(await client.isVisible(card), false, 'seen before');
    assert.deepEqual(errors, []);
  });
}

test('phone: with storage blocked the gesture card still comes up, and can be dismissed', { timeout: 90000 }, async (t) => {
  const init = () => {
    for (const method of ['getItem', 'setItem']) Storage.prototype[method] = () => { throw new DOMException('blocked', 'SecurityError'); };
  };
  const { client, errors, press } = await start(t, PHONE, { init });
  await client.waitForSelector(card);
  await press('#gesture-ok');
  await client.waitForSelector(card, { state: 'hidden' });
  // Not again in this page, reconnecting included.
  await fromMenu(client, '#connect');
  await press('#connect-big');
  await live(client);
  await client.waitForTimeout(500);
  assert.equal(await client.isVisible(card), false);
  assert.deepEqual(errors, []);
});

test('phone: with all storage blocked the page still loads and connects', { timeout: 90000 }, async (t) => {
  const init = () => {
    Object.defineProperty(window, 'localStorage', { configurable: true, get() { throw new DOMException('blocked', 'SecurityError'); } });
  };
  const { client, errors, press } = await start(t, PHONE, { init });
  assert.equal(await client.evaluate(() => { try { return !window.localStorage; } catch { return true; } }), true, 'storage is not blocked');
  // What was saved holds until the page goes.
  await client.waitForSelector(card);
  await press('#gesture-ok');
  await fromMenu(client, '#connect');
  await press('#connect-big');
  await live(client);
  await client.waitForTimeout(500);
  assert.equal(await client.isVisible(card), false);
  assert.deepEqual(errors, []);
});

test('small phone: the scroll cue follows the list when the mouse mode changes', { timeout: 90000 }, async (t) => {
  const { client, errors } = await start(t, touchScreen(320, 568));
  await client.waitForSelector(card);
  const state = () => client.$eval(card, (el) => ({
    more: el.classList.contains('more'),
    below: el.scrollHeight - el.scrollTop - el.clientHeight > 1,
  }));
  // To the shorter list, to its end, and back to the longer one: the card's box stays as it is.
  await openMenu(client);
  await client.tap('#mouse-toggle');
  await client.$eval(card, (el) => { el.scrollTop = el.scrollHeight; });
  await client.waitForFunction(() => !document.getElementById('gesture-card').classList.contains('more'));
  await client.tap('#mouse-toggle');
  await client.waitForTimeout(300);
  assert.deepEqual(await state(), { more: true, below: true });
  assert.deepEqual(errors, []);
});

test('desktop: no gesture help', { timeout: 90000 }, async (t) => {
  const { client, errors } = await start(t, DESKTOP);
  await client.click('#more-toggle');
  assert.equal(await client.isVisible(card), false);
  assert.equal(await client.isVisible('#gestures'), false);
  assert.deepEqual(errors, []);
});
