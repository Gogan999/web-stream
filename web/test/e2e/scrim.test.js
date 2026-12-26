// A press on the stream while Settings, Files or the menu button's list is open closes the panel and does nothing else: the
// host gets no part of it.
import test from 'node:test';
import assert from 'node:assert/strict';
import { chromium } from 'playwright';
import { startDevServer } from '../lib/dev-server.js';
import { dropFiles, fromMenu, openMenu } from '../lib/menu.js';

const DESKTOP = { viewport: { width: 1280, height: 720 } };
// Sideways, so the stream shows beside the panel.
const PHONE = { viewport: { width: 844, height: 390 }, isMobile: true, hasTouch: true };
const MODES = [
  { name: 'desktop window', context: DESKTOP, panels: ['more', 'files'] },
  { name: 'desktop fullscreen', context: DESKTOP, fullscreen: true, panels: ['more', 'files'] },
  { name: 'touch window', context: PHONE, panels: ['more', 'files', 'menu'] },
  { name: 'Android fullscreen', context: PHONE, fullscreen: true, panels: ['more', 'files', 'menu'] },
  { name: 'iPhone fill-window', context: PHONE, fullscreen: true, fake: true, panels: ['more', 'files', 'menu'] },
];

for (const { name, context, fullscreen, fake, panels } of MODES) {
  test(`${name}: closing a panel on the stream sends the host nothing`, { timeout: 90000 }, async (t) => {
    const base = await startDevServer(t);
    // Scrollbars stay, to be dragged.
    const browser = await chromium.launch({ ignoreDefaultArgs: ['--hide-scrollbars'], args: ['--autoplay-policy=no-user-gesture-required', '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows'] });
    t.after(() => browser.close());
    const host = await (await browser.newContext()).newPage();
    await host.goto(`${base}/dev/mock-host.html`);
    await host.waitForFunction(() => window.mockLog?.some((e) => e.ev === 'signaling-open'));
    const ctx = await browser.newContext(context);
    // The first-connection gesture card would take the presses aimed at the stream under it.
    await ctx.addInitScript(() => localStorage.setItem('ws-gestures-seen', '1'));
    const client = await ctx.newPage();
    const errors = [];
    client.on('pageerror', (e) => errors.push(e.message));
    if (fake) await client.addInitScript(() => { Element.prototype.requestFullscreen = () => Promise.reject(new Error('iPhone')); });
    await client.goto(`${base}/`);
    await client.waitForSelector('#pair:not([hidden])');
    await client.click('#pair-start');
    await host.waitForFunction(() => window.mockPairingCode);
    await client.fill('#pair-code', await host.evaluate(() => window.mockPairingCode));
    await client.click('#pair-confirm');
    await client.waitForFunction(() => document.getElementById('status').dataset.state === 'connected'
      && document.getElementById('video').videoWidth > 0, null, { timeout: 20000 });
    const touch = !!context.hasTouch;
    if (panels.includes('files')) {
      await host.evaluate(() => window.mockShareFile(1, 'note.txt', 'hi'));
      await client.waitForSelector('#files-toggle:not([hidden])');
    }
    if (fullscreen) {
      await (touch ? fromMenu(client, '#touch-fullscreen') : client.click('#fullscreen'));
      await client.waitForFunction(() => document.body.classList.contains('immersive'));
    }

    const cdp = await ctx.newCDPSession(client);
    const fingers = (type, ...points) => cdp.send('Input.dispatchTouchEvent', { type, touchPoints: points.map(([x, y], id) => ({ x, y, id })) });
    const [x, y] = [150, context.viewport.height - 100];
    const presses = touch ? {
      tap: () => client.touchscreen.tap(x, y),
      drag: async () => {
        await fingers('touchStart', [x, y]);
        for (let i = 1; i <= 5; i++) await fingers('touchMove', [x + i * 20, y - i * 10]);
        // Coming to rest first: after a flick, Chromium takes the next tap as stopping it.
        await client.waitForTimeout(300);
        await fingers('touchMove', [x + 100, y - 50]);
        await fingers('touchEnd');
      },
      'long press': async () => {
        await fingers('touchStart', [x, y]);
        await client.waitForTimeout(800);
        await fingers('touchEnd');
      },
      'two-finger tap': async () => {
        await fingers('touchStart', [x, y], [x + 80, y]);
        await fingers('touchEnd');
      },
    } : {
      click: () => client.mouse.click(x, y),
      drag: async () => {
        await client.mouse.move(x, y);
        await client.mouse.down();
        await client.mouse.move(x + 100, y - 60, { steps: 5 });
        await client.mouse.up();
      },
      'right-click': () => client.mouse.click(x, y, { button: 'right' }),
    };
    const open = async (panel) => {
      if (panel === 'menu') await openMenu(client);
      else if (panel === 'files' && fullscreen) await dropFiles(host, client);
      else if (panel === 'files') await (touch ? client.tap('#files-toggle') : client.click('#files-toggle'));
      else if (!fullscreen) await (touch ? client.tap('#more-toggle') : client.click('#more-toggle'));
      else if (touch) await fromMenu(client, '#touch-settings');
      else await client.keyboard.press('Control+Alt+Shift+KeyO');
      await client.waitForSelector(`#${panel}`, { state: 'visible', timeout: 3000 });
    };
    const sent = async () => (await host.evaluate(() => window.mockLog)).filter((e) => e.ev === 'input');
    // Pointer mode matters: Desktop sends where the mouse is, Game captures it on a click.
    for (const mode of ['relative', 'absolute']) {
      await client.evaluate((m) => {
        const select = document.getElementById('mouse-mode');
        select.value = m;
        select.dispatchEvent(new Event('change'));
      }, mode);
      for (const panel of panels) {
        for (const [gesture, press] of Object.entries(presses)) {
          const where = `${mode}, ${panel}, ${gesture}`;
          await open(panel);
          // Whatever opening sent (the shortcut's own keys, letting go of everything).
          await client.waitForTimeout(200);
          await host.evaluate(() => { window.mockLog.length = 0; });
          await press();
          await client.waitForSelector(`#${panel}`, { state: 'hidden', timeout: 3000 }).catch(() => assert.fail(`${where}: still open`));
          await client.waitForTimeout(600); // past a hold and a tap-and-drag
          // The desktop mouse resting on the stream may move on; a press may not arrive.
          assert.deepEqual(await sent(), [], where);
          assert.equal(await client.evaluate(() => document.pointerLockElement), null, where);
        }
      }
    }
    // A drag that began in the panel and ends on the stream is not a press on the stream.
    const middle = async (selector) => {
      const b = await client.locator(selector).boundingBox();
      return [b.x + b.width / 2, b.y + b.height / 2];
    };
    const release = async ([fromX, fromY]) => {
      if (touch) {
        await fingers('touchStart', [fromX, fromY]);
        for (let i = 1; i <= 5; i++) await fingers('touchMove', [fromX + (x - fromX) * i / 5, fromY + (y - fromY) * i / 5]);
        await fingers('touchEnd');
      } else {
        await client.mouse.move(fromX, fromY);
        await client.mouse.down();
        await client.mouse.move(x, y, { steps: 5 });
        await client.mouse.up();
      }
    };
    for (const panel of panels) {
      const drags = { text: () => middle({ more: '#set-display-h', files: '#from-host h2', menu: '#touch-settings' }[panel]) };
      if (!touch && panel === 'more') {
        drags.scrollbar = async () => {
          const bar = await client.evaluate(() => {
            const more = document.getElementById('more');
            const box = more.getBoundingClientRect();
            const width = more.offsetWidth - more.clientWidth - 2;
            return { width, x: box.right - 1 - width / 2, y: box.top + 80 };
          });
          assert.ok(bar.width > 5, `no scrollbar to drag: ${bar.width}`);
          return [bar.x, bar.y];
        };
      }
      for (const [what, from] of Object.entries(drags)) {
        const where = `${panel}, ${what} dragged to the stream`;
        await open(panel);
        const start = await from();
        await client.waitForTimeout(200);
        await host.evaluate(() => { window.mockLog.length = 0; });
        await release(start);
        await client.waitForTimeout(400);
        assert.equal(await client.isVisible(`#${panel}`), true, `${where}: closed`);
        // Desktop mode: the released mouse resting on the stream stays unsent while the panel is up.
        assert.deepEqual(await sent(), [], where);
        // A press on the stream still closes it.
        await (touch ? client.touchscreen.tap(x, y) : client.mouse.click(x, y));
        await client.waitForSelector(`#${panel}`, { state: 'hidden', timeout: 3000 });
      }
    }
    // With nothing open the same press does reach the host.
    await host.evaluate(() => { window.mockLog.length = 0; });
    await (touch ? client.touchscreen.tap(x, y) : client.mouse.click(x, y));
    await host.waitForFunction(() => window.mockLog.some((e) => e.type === 'mouse-button'));
    assert.deepEqual(errors, []);
  });
}
