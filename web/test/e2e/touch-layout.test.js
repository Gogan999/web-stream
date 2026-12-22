// The page on phones and tablets: finger-sized targets, no sideways overflow, a short toolbar, safe
// areas, and page pinch zoom everywhere but the stream.
import test from 'node:test';
import assert from 'node:assert/strict';
import { chromium } from 'playwright';
import { startDevServer } from '../lib/dev-server.js';

const SIZES = [[320, 568], [390, 844], [844, 390], [1280, 720]];
// A checkbox is tapped by its label. Links inside a sentence are exempt from a minimum size.
const TARGETS = 'button, select, input:not([type="hidden"]):not([type="file"]):not([type="checkbox"]), label:has(> input[type="checkbox"])';

async function start(t) {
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
  await client.goto(`${base}/`);
  await client.waitForSelector('#pair:not([hidden])');
  return { host, ctx, client, errors };
}

async function pair(host, client) {
  await client.tap('#pair-start');
  await host.waitForFunction(() => window.mockPairingCode);
  await client.fill('#pair-code', await host.evaluate(() => window.mockPairingCode));
  await client.tap('#pair-confirm');
  await client.waitForFunction(() => document.getElementById('status').dataset.state === 'connected'
    && document.getElementById('video').videoWidth > 0, null, { timeout: 20000 });
}

// Visible targets under 44x44, and anything that reaches past the window's sides.
const measure = (client) => client.evaluate((selector) => {
  const shown = [...document.querySelectorAll(selector)].filter((el) => el.checkVisibility());
  const name = (el) => el.id || el.textContent.trim().slice(0, 30) || el.tagName;
  return {
    count: shown.length,
    small: shown.filter((el) => {
      const b = el.getBoundingClientRect();
      return b.width < 43.5 || b.height < 43.5;
    }).map((el) => `${name(el)} ${el.getBoundingClientRect().width}x${el.getBoundingClientRect().height}`),
    outside: shown.filter((el) => !el.closest('.fkeys')).filter((el) => {
      const b = el.getBoundingClientRect();
      return b.left < -0.5 || b.right > window.innerWidth + 0.5;
    }).map(name),
    scroll: document.documentElement.scrollWidth - window.innerWidth,
    panels: [...document.querySelectorAll('.panel, #pair, #add-pc')].filter((el) => el.checkVisibility()).map((el) => el.scrollWidth - el.clientWidth).filter((n) => n > 0),
  };
}, TARGETS);

async function check(client, where, atLeast = 1) {
  const { count, ...got } = await measure(client);
  assert.ok(count >= atLeast, `${where}: only ${count} targets`);
  assert.deepEqual(got, { small: [], outside: [], scroll: 0, panels: [] }, where);
}

const toolbar = (client) => client.evaluate(() => {
  const middles = [...document.querySelectorAll('#bar > :not(.panel):not(.spacer)')].filter((el) => el.checkVisibility())
    .map((el) => { const b = el.getBoundingClientRect(); return b.top + b.height / 2; }).sort((a, b) => a - b);
  return { rows: middles.filter((y, i) => i === 0 || y - middles[i - 1] > 10).length, height: document.getElementById('bar').offsetHeight };
});

test('touch: target sizes, overflow and toolbar rows at phone and tablet sizes', { timeout: 120000 }, async (t) => {
  const { host, client, errors } = await start(t);
  for (const [width, height] of SIZES) {
    await client.setViewportSize({ width, height });
    await check(client, `${width}x${height} pair form`, 4);
    await client.evaluate(() => document.getElementById('pair-other').click());
    await check(client, `${width}x${height} add a PC`, 4);
    await client.evaluate(() => document.getElementById('add-cancel').click());
    await client.waitForSelector('#pair:not([hidden])');
  }
  await client.setViewportSize({ width: 390, height: 844 });
  await pair(host, client);
  await host.evaluate(() => window.mockShareFile(1, 'a-rather-long-file-name-from-the-host.txt', 'hi'));
  await client.waitForSelector('#files-toggle:not([hidden])');
  await client.evaluate(() => { document.getElementById('files-toggle').hidden = true; });

  for (const [width, height] of SIZES) {
    const size = `${width}x${height}`;
    await client.setViewportSize({ width, height });
    await check(client, `${size} connected`, 6);
    const usual = await toolbar(client);
    assert.equal(usual.rows, width >= 390 ? 1 : usual.rows, size);
    assert.ok(usual.rows <= 2, `${size}: ${usual.rows} rows`);

    await client.tap('#more-toggle');
    await client.evaluate(() => { for (const id of ['unpair', 'autotune-keep', 'diag-save']) document.getElementById(id).hidden = false; });
    await check(client, `${size} settings`, 20);
    await client.tap('#more-toggle');

    await client.tap('#keys-toggle');
    await check(client, `${size} keys`, 20);
    if (height <= 500) {
      const clear = await client.evaluate(() => (window.innerHeight - document.getElementById('keys').getBoundingClientRect().bottom) / window.innerHeight);
      assert.ok(clear > 0.4, `${size}: ${clear} of the window is below Keys`);
    }
    await client.tap('#keys-toggle');

    // Everything the toolbar can hold at once.
    const offered = ['pc-quick', 'clipboard', 'display-quick', 'sas', 'files-toggle'];
    await client.evaluate((ids) => { for (const id of ids) document.getElementById(id).hidden = false; }, offered);
    await check(client, `${size} full toolbar`, 8);
    const full = await toolbar(client);
    assert.ok(full.rows <= 2, `${size}: full toolbar takes ${full.rows} rows`);
    await client.tap('#files-toggle');
    await check(client, `${size} files`, 8);
    await client.tap('#files-toggle');
    await client.evaluate((ids) => { for (const id of ids) document.getElementById(id).hidden = true; }, offered.filter((id) => id !== 'clipboard'));

    await client.tap('#touch-fullscreen');
    await client.waitForFunction(() => document.body.classList.contains('immersive'));
    await client.tap('#touch-settings');
    await check(client, `${size} fullscreen settings`, 20);
    await client.tap('#touch-settings');
    await client.tap('#touch-fullscreen');
    await client.waitForFunction(() => !document.body.classList.contains('immersive'));
  }
  // Saved PCs, not connected.
  await client.tap('#connect');
  for (const [width, height] of SIZES) {
    await client.setViewportSize({ width, height });
    await check(client, `${width}x${height} connect screen`, 3);
  }
  assert.deepEqual(errors, []);
});

test('touch: safe areas stay clear', { timeout: 90000 }, async (t) => {
  const { host, ctx, client, errors } = await start(t);
  // Full screen on iPhone: the page's own fill-window mode.
  await client.evaluate(() => { Element.prototype.requestFullscreen = () => Promise.reject(new Error('iPhone')); });
  const cdp = await ctx.newCDPSession(client);
  const layouts = [
    { viewport: { width: 390, height: 844 }, insets: { top: 47, bottom: 34, left: 0, right: 0 } },
    { viewport: { width: 844, height: 390 }, insets: { top: 0, bottom: 21, left: 47, right: 47 } },
  ];
  const clear = async (selectors, insets, where) => {
    const bad = await client.evaluate(([selectors, i]) => [...document.querySelectorAll(selectors)]
      .filter((el) => el.checkVisibility() && !el.closest('.fkeys'))
      // What a scrolled panel has moved out of its box is clipped, not under the notch.
      .filter((el) => {
        const panel = el.parentElement.closest('.panel');
        const b = el.getBoundingClientRect();
        return !panel || (b.top < panel.getBoundingClientRect().bottom && b.bottom > panel.getBoundingClientRect().top);
      })
      .filter((el) => {
        const b = el.getBoundingClientRect();
        const panel = el.parentElement.closest('.panel')?.getBoundingClientRect();
        const bottom = panel ? Math.min(b.bottom, panel.bottom) : b.bottom;
        return b.left < i.left - 0.5 || b.right > window.innerWidth - i.right + 0.5
          || b.top < i.top - 0.5 || bottom > window.innerHeight - i.bottom + 0.5;
      }).map((el) => el.id || el.textContent.trim().slice(0, 30)), [selectors, insets]);
    assert.deepEqual(bad, [], where);
  };
  for (const { viewport, insets } of layouts) {
    await client.setViewportSize(viewport);
    await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets });
    // The form scrolls: its end must come clear of the home indicator.
    await client.evaluate(() => { document.getElementById('pair').scrollTop = 1e6; });
    await clear('#pair-other', insets, 'pair form');
    const sides = await client.$$eval('#pair > *', (els, i) => els.filter((el) => el.checkVisibility()).filter((el) => {
      const b = el.getBoundingClientRect();
      return b.left < i.left - 0.5 || b.right > window.innerWidth - i.right + 0.5;
    }).length, insets);
    assert.equal(sides, 0, 'pair form sides');
  }
  await pair(host, client);
  for (const { viewport, insets } of layouts) {
    const size = `${viewport.width}x${viewport.height}`;
    await client.setViewportSize(viewport);
    await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets });
    await clear('#bar > :not(.panel)', insets, `${size} toolbar`);
    await client.tap('#more-toggle');
    await clear('.panel#more', insets, `${size} settings`);
    await client.tap('#more-toggle');
    await client.tap('#touch-fullscreen');
    await client.evaluate(() => document.getElementById('stats-toggle').click());
    await client.tap('#keys-toggle');
    await clear('#touchbar button, #keys button, #stats', insets, `${size} fill-window`);
    await client.tap('#touch-settings');
    await clear('#more', insets, `${size} fill-window settings`);
    await client.tap('#touch-settings');
    await client.tap('#keys-toggle');
    await client.evaluate(() => document.getElementById('stats-toggle').click());
    await client.tap('#touch-fullscreen');
  }
  assert.deepEqual(errors, []);
});

test('touch: pinch zooms page UI, never the stream, and a zoomed page can be left', { timeout: 90000 }, async (t) => {
  const { host, ctx, client, errors } = await start(t);
  const cdp = await ctx.newCDPSession(client);
  // Two fingers moving apart (factor over 1) or together, centred on x, y.
  const pinch = async (x, y, factor) => {
    const touch = (type, spread) => cdp.send('Input.dispatchTouchEvent', {
      type, touchPoints: spread === undefined ? [] : [{ x: x - spread, y, id: 1 }, { x: x + spread, y, id: 2 }],
    });
    const [from, to] = factor > 1 ? [40, 40 * factor] : [40 / factor, 40];
    await touch('touchStart', from);
    for (let i = 1; i <= 10; i++) await touch('touchMove', from + (to - from) * i / 10);
    await touch('touchEnd');
    await client.waitForTimeout(300);
  };
  const scale = () => client.evaluate(() => window.visualViewport.scale);
  const middle = async (selector) => {
    const b = await client.locator(selector).boundingBox();
    return [Math.round(b.x + b.width / 2), Math.round(b.y + b.height / 2)];
  };

  await pinch(...await middle('#pair h1'), 2);
  assert.ok(await scale() > 1.3, `pair form zoomed to ${await scale()}`);
  await pinch(195, 200, 0.2);
  assert.ok(await scale() < 1.01);

  await pair(host, client);
  await pinch(...await middle('#video'), 2);
  assert.ok(await scale() < 1.01, 'the stream keeps its pinch');

  await client.tap('#more-toggle');
  await pinch(...await middle('#set-video-h'), 2);
  assert.ok(await scale() > 1.3, `settings zoomed to ${await scale()}`);
  await client.waitForFunction(() => document.body.classList.contains('page-zoomed'));
  await client.evaluate(() => document.getElementById('more-toggle').click());

  // Zoomed, the stream pinches the page back and sends the host nothing.
  await host.evaluate(() => { window.mockLog.length = 0; });
  const view = await client.evaluate(() => {
    const v = window.visualViewport;
    return [Math.round(v.width * v.scale / 2), Math.round(v.height * v.scale / 2)];
  });
  await pinch(...view, 0.2);
  await client.waitForFunction(() => !document.body.classList.contains('page-zoomed'));
  assert.ok(await scale() < 1.01);
  await client.waitForTimeout(300);
  const sent = (await host.evaluate(() => window.mockLog)).filter((e) => ['mouse-button', 'mouse-rel', 'mouse-abs', 'wheel', 'key'].includes(e.type));
  assert.deepEqual(sent, []);
  assert.deepEqual(errors, []);
});

test('touch: a page reloaded while zoomed can still be left, and zooming lets go of the host', { timeout: 90000 }, async (t) => {
  const { host, ctx, client, errors } = await start(t);
  const cdp = await ctx.newCDPSession(client);
  await pair(host, client);
  const zoomed = () => client.evaluate(() => document.body.classList.contains('page-zoomed'));

  // A finger held still presses the button (Trackpad); the zoom must release it.
  const b = await client.locator('#video').boundingBox();
  await cdp.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x: b.x + b.width / 2, y: b.y + b.height / 2 }] });
  await host.waitForFunction(() => window.mockLog.some((e) => e.type === 'mouse-button' && e.down));
  await host.evaluate(() => { window.mockLog.length = 0; });
  await cdp.send('Emulation.setPageScaleFactor', { pageScaleFactor: 2 });
  await client.waitForFunction(() => document.body.classList.contains('page-zoomed'));
  await host.waitForFunction(() => window.mockLog.some((e) => e.type === 'release-all'));
  await cdp.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });

  await client.reload();
  await client.waitForFunction(() => document.getElementById('status').dataset.state === 'connected', null, { timeout: 20000 });
  assert.ok(await client.evaluate(() => window.visualViewport.scale) > 1.3, 'the reload kept the zoom');
  assert.equal(await zoomed(), true);
  assert.equal(await client.evaluate(() => getComputedStyle(document.getElementById('video')).touchAction), 'auto');
  assert.deepEqual(errors, []);
});

