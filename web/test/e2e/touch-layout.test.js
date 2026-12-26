// The page on phones and tablets: finger-sized targets, no sideways overflow, a list that shows all it
// offers, safe areas, and page pinch zoom everywhere but the stream.
import test from 'node:test';
import assert from 'node:assert/strict';
import { chromium } from 'playwright';
import { startDevServer } from '../lib/dev-server.js';
import { ENTRIES } from '../../js/menu.js';
import { closePanel, closeWithMenu, dropFiles, fromMenu, openFiles, openMenu, openSettings } from '../lib/menu.js';

const SIZES = [[320, 568], [390, 844], [844, 390], [667, 375], [1280, 720]];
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
  // The menu button is placed with the next frame after a change of size, before it is drawn.
  await client.evaluate(() => new Promise((r) => { requestAnimationFrame(() => requestAnimationFrame(r)); }));
  const { count, ...got } = await measure(client);
  assert.ok(count >= atLeast, `${where}: only ${count} targets`);
  assert.deepEqual(got, { small: [], outside: [], scroll: 0, panels: [] }, where);
}

test('touch: target sizes and overflow at phone and tablet sizes', { timeout: 120000 }, async (t) => {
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
  await client.waitForSelector('#files-toggle:not([hidden])', { state: 'attached' });

  for (const [width, height] of SIZES) {
    const size = `${width}x${height}`;
    await client.setViewportSize({ width, height });
    await check(client, `${size} connected`);
    assert.equal(await client.isVisible('#bar'), false, size);

    await openSettings(client);
    await client.evaluate(() => { for (const id of ['unpair', 'autotune-keep', 'diag-save']) document.getElementById(id).hidden = false; });
    await check(client, `${size} settings`, 20);
    await closePanel(client);

    await openMenu(client);
    await check(client, `${size} menu`, 13);
    await client.tap('#keys-toggle');
    await check(client, `${size} keys`, 20);
    if (height <= 500) {
      const clear = await client.evaluate(() => (window.innerHeight - document.getElementById('keys').getBoundingClientRect().bottom) / window.innerHeight);
      assert.ok(clear > 0.4, `${size}: ${clear} of the window is below Keys`);
    }
    await fromMenu(client, '#keys-toggle');

    await openFiles(client);
    await check(client, `${size} files`, 2);
    await closePanel(client, 'files');

    await fromMenu(client, '#touch-fullscreen');
    await client.waitForFunction(() => document.body.classList.contains('immersive'));
    await fromMenu(client, '#touch-settings');
    await check(client, `${size} fullscreen settings`, 20);
    await client.tap('#more-close');
    await dropFiles(host, client);
    await check(client, `${size} fullscreen files`, 2);
    await client.tap('#files-close');
    await fromMenu(client, '#touch-fullscreen');
    await client.waitForFunction(() => !document.body.classList.contains('immersive'));
  }
  // Saved PCs, not connected.
  await fromMenu(client, '#connect');
  for (const [width, height] of SIZES) {
    await client.setViewportSize({ width, height });
    await check(client, `${width}x${height} connect screen`, 3);
  }
  assert.deepEqual(errors, []);
});

const NONE = { top: 0, right: 0, bottom: 0, left: 0 };
const NOTCHED = [
  { viewport: { width: 390, height: 844 }, insets: { top: 47, bottom: 34, left: 0, right: 0 } },
  { viewport: { width: 844, height: 390 }, insets: { top: 0, bottom: 21, left: 47, right: 47 } },
];

test('touch: the list with all it can offer fits; on the smallest phone it scrolls, with its head line in sight', { timeout: 90000 }, async (t) => {
  const { host, ctx, client, errors } = await start(t);
  const cdp = await ctx.newCDPSession(client);
  await pair(host, client);
  // Two more PCs, Ctrl+Alt+Del, a file and a zoomed picture.
  await client.evaluate(() => {
    localStorage.setItem('ws-gestures-seen', '1');
    localStorage.setItem('ws-hosts', JSON.stringify(['LIVING-ROOM', 'OFFICE'].map((name, i) => ({ id: `p${i}`, origin: `https://pc${i}.invalid:8443`, token: 't', name }))));
  });
  await client.reload();
  await client.waitForFunction(() => document.getElementById('stage-connect').hidden && document.getElementById('video').videoWidth > 0
    && document.getElementById('display').options.length === 2, null, { timeout: 20000 });
  await host.evaluate(() => {
    window.__control.send(JSON.stringify({ type: 'capabilities', clipboard: true, sas: true, hostName: 'MOCK-PC', version: '0.0.0' }));
    window.mockShareFile(1, 'notes.txt', 'hi');
  });
  const touch = (type, spread) => cdp.send('Input.dispatchTouchEvent', { type, touchPoints: spread ? [{ x: 150 - spread, y: 400, id: 1 }, { x: 150 + spread, y: 400, id: 2 }] : [] });
  await touch('touchStart', 30);
  for (let i = 1; i <= 8; i++) await touch('touchMove', 30 + i * 6);
  await touch('touchEnd');
  await client.waitForFunction((n) => [...document.querySelectorAll('#menu :is(button, select)')].filter((el) => !el.hidden).length === n, ENTRIES.length, { timeout: 5000 });

  for (const { viewport, insets } of [...NOTCHED, { viewport: { width: 320, height: 568 }, insets: NONE }]) {
    const size = `${viewport.width}x${viewport.height}`;
    await client.setViewportSize(viewport);
    await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets });
    await client.waitForTimeout(100);
    await openMenu(client);
    await check(client, `${size} full list`, ENTRIES.length + 1);
    const look = () => client.evaluate((i) => {
      const menu = document.getElementById('menu');
      const box = menu.getBoundingClientRect();
      const inSight = (el) => {
        const b = el.getBoundingClientRect();
        return b.left >= Math.max(box.left, i.left) && b.right <= Math.min(box.right, innerWidth - i.right)
          && b.top >= Math.max(box.top, i.top) && b.bottom <= Math.min(box.bottom, innerHeight - i.bottom)
          && el.contains(document.elementFromPoint(b.left + b.width / 2, b.top + b.height / 2));
      };
      const entries = [...menu.querySelectorAll('button, select')];
      return {
        order: entries.map((el) => el.id),
        missing: entries.filter((el) => !inSight(el)).map((el) => el.id),
        cut: entries.filter((el) => el.scrollWidth > el.clientWidth + 1).map((el) => el.id),
        head: ['menu-pc', 'status', 'connect'].every((id) => inSight(document.getElementById(id))),
        scrolls: menu.scrollHeight - menu.clientHeight,
      };
    }, insets);
    const top = await look();
    assert.deepEqual([top.order, top.cut, top.head], [ENTRIES.map((e) => e.id), [], true], size);
    if (viewport.width > 320) {
      assert.deepEqual([top.missing, top.scrolls], [[], 0], size);
    } else {
      assert.ok(top.scrolls > 0, `${size}: it needs no scrolling`);
      await client.evaluate(() => { document.getElementById('menu').scrollTop = 1e4; });
      const end = await look();
      assert.equal(end.head, true, `${size}: the head line scrolled away`);
      assert.deepEqual(top.missing.filter((id) => end.missing.includes(id)), [], `${size}: never in sight`);
    }
    await closeWithMenu(client);
  }
  assert.deepEqual(errors, []);
});

test('touch: safe areas stay clear', { timeout: 90000 }, async (t) => {
  const { host, ctx, client, errors } = await start(t);
  // Full screen on iPhone: the page's own fill-window mode.
  await client.evaluate(() => { Element.prototype.requestFullscreen = () => Promise.reject(new Error('iPhone')); });
  const cdp = await ctx.newCDPSession(client);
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
  for (const { viewport, insets } of NOTCHED) {
    await client.setViewportSize(viewport);
    await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets });
    await clear('#status', insets, 'the status over the form');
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
  // Sideways the button may use the strip beside the safe area, but only below the notch, which
  // reaches 105 px from the middle; and never what the home indicator needs.
  const buttonClear = async (insets, where) => {
    const b = await client.locator('#menu-button').boundingBox();
    const { width, height } = client.viewportSize();
    assert.ok(b.y + b.height <= height - insets.bottom - 7.5 && b.x + b.width <= width - 7.5, `${where}: ${JSON.stringify(b)}`);
    assert.ok(b.x + b.width <= width - insets.right + 0.5 || b.y >= height / 2 + 105 - 0.5, `${where}: ${JSON.stringify(b)}`);
  };
  for (const { viewport, insets } of NOTCHED) {
    const size = `${viewport.width}x${viewport.height}`;
    await client.setViewportSize(viewport);
    await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets });
    // As the page opens, without fullscreen, the picture has the whole window too.
    for (const where of [size, `${size} fill-window`]) {
      if (where !== size) await fromMenu(client, '#touch-fullscreen');
      await host.evaluate(() => window.__control.send(JSON.stringify({ type: 'error', message: 'just so you know, in words enough to take the whole width of a phone held upright' })));
      await client.waitForSelector('#message-line', { state: 'visible', timeout: 3000 });
      await clear('#message-line', insets, `${where} message`);
      await client.evaluate(() => document.getElementById('stats-toggle').click());
      await fromMenu(client, '#keys-toggle');
      assert.equal(await client.isVisible('#stats'), true);
      await clear('#keys button, #stats', insets, where);
      await buttonClear(insets, where);
      await openMenu(client);
      await clear('#menu, #menu button, #menu select, #menu-head > *', insets, `${where} menu`);
      await client.tap('#touch-settings');
      await clear('#more, #more .head > *', insets, `${where} settings`);
      await client.tap('#more-close');
      await dropFiles(host, client);
      await clear('#files, #files .head > *', insets, `${where} files`);
      await client.tap('#files-close');
      await fromMenu(client, '#keys-toggle');
      await client.evaluate(() => document.getElementById('stats-toggle').click());
    }
    await fromMenu(client, '#touch-fullscreen');
  }
  assert.deepEqual(errors, []);
});

test('touch: one button over the stream, clear of the picture; its list leaves it free, and Settings takes its place', { timeout: 90000 }, async (t) => {
  const { host, ctx, client, errors } = await start(t);
  await client.evaluate(() => { Element.prototype.requestFullscreen = () => Promise.reject(new Error('iPhone')); });
  const cdp = await ctx.newCDPSession(client);
  await pair(host, client);
  await client.tap('#gesture-ok');
  const over = (a, b) => client.evaluate(([a, b]) => {
    const [p, q] = [a, b].map((s) => document.querySelector(s).getBoundingClientRect());
    return Math.max(0, Math.min(p.right, q.right) - Math.max(p.left, q.left)) * Math.max(0, Math.min(p.bottom, q.bottom) - Math.max(p.top, q.top));
  }, [a, b]);
  // The pixels of a 16:9 picture, wherever the video is, that the button covers.
  const covered = () => client.evaluate(() => {
    const v = document.getElementById('video').getBoundingClientRect();
    const b = document.getElementById('menu-button').getBoundingClientRect();
    const w = Math.min(v.width, v.height * 16 / 9);
    const h = w * 9 / 16;
    const [x, y] = [v.left + (v.width - w) / 2, v.top + (v.height - h) / 2];
    return Math.max(0, Math.min(b.right, x + w) - Math.max(b.left, x)) * Math.max(0, Math.min(b.bottom, y + h) - Math.max(b.top, y));
  });
  for (const fill of [false, true]) {
    if (fill) await fromMenu(client, '#touch-fullscreen');
    for (const [width, height] of SIZES) {
      await client.setViewportSize({ width, height });
      const upright = height > width;
      const notch = Math.min(width, height) === 390 ? [upright ? { top: 47, right: 0, bottom: 34, left: 0 } : { top: 0, right: 47, bottom: 21, left: 47 }] : [];
      for (const insets of [NONE, ...notch]) {
        const where = `${width}x${height}${fill ? ' filled' : ''}${insets === NONE ? '' : ', notch'}`;
        await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets });
        await client.waitForTimeout(100);
        assert.deepEqual(await client.evaluate(() => [...document.querySelectorAll('#stage button, #stage select')].filter((el) => el.checkVisibility()).map((el) => el.id)), ['menu-button'], where);
        if (Math.min(width, height) === 390) assert.equal(await covered(), 0, where);
        await openMenu(client);
        assert.equal(await over('#menu', '#menu-button'), 0, `${where}: the list is over the button`);
        const out = await client.evaluate((i) => {
          const b = document.getElementById('menu').getBoundingClientRect();
          return b.left < i.left || b.top < i.top || b.right > innerWidth - i.right || b.bottom > innerHeight - i.bottom;
        }, insets);
        assert.equal(out, false, `${where}: the list is outside the safe area`);
        assert.equal(await client.evaluate(() => { const m = document.getElementById('menu'); return m.scrollHeight - m.clientHeight; }), 0, `${where}: the list scrolls`);
        await client.tap('#touch-settings');
        assert.equal(await client.isVisible('#menu-button'), false, where);
        // Nearly the whole height that the safe area leaves.
        const left = await client.evaluate((i) => {
          const s = document.getElementById('stage').getBoundingClientRect();
          return s.bottom - i.bottom - Math.max(s.top, i.top) - document.getElementById('more').offsetHeight;
        }, insets);
        assert.ok(left >= 0 && left <= 12.5, `${where}: Settings leave ${left} px of the height`);
        await client.tap('#more-close');
        assert.equal(await client.isVisible('#more'), false, where);
        assert.equal(await client.isVisible('#menu-button'), true, where);
      }
      await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets: NONE });
    }
  }
  assert.deepEqual(errors, []);
});

test('touch: the button and its open list follow the stage and the turned phone', { timeout: 90000 }, async (t) => {
  const { host, client, errors } = await start(t);
  await client.evaluate(() => { Element.prototype.requestFullscreen = () => Promise.reject(new Error('iPhone')); });
  await pair(host, client);
  await client.tap('#gesture-ok');
  await fromMenu(client, '#touch-fullscreen');
  await client.evaluate(() => { window.__resizes = 0; window.addEventListener('resize', () => { window.__resizes++; }); });
  const look = () => client.evaluate(async () => {
    await new Promise((r) => { requestAnimationFrame(() => requestAnimationFrame(r)); });
    const box = (id) => { const b = document.getElementById(id).getBoundingClientRect(); return { left: b.left, top: b.top, right: b.right, bottom: b.bottom }; };
    const menu = document.getElementById('menu');
    return { button: box('menu-button'), menu: menu.checkVisibility() ? box('menu') : null, stage: box('stage'), columns: menu.style.getPropertyValue('--columns') };
  });
  // What is left of the page above an iOS keyboard changes the stage alone.
  const stageHeight = (px) => client.evaluate((px) => document.documentElement.style.setProperty('--app-height', px), px);
  const cut = async () => {
    await stageHeight('500px');
    const l = await look();
    assert.equal(l.stage.bottom, 500);
    assert.equal(l.button.bottom, 492);
    return l;
  };
  assert.equal((await look()).button.bottom, 804);
  await cut();
  await stageHeight('');
  assert.equal((await look()).button.bottom, 804);
  await openMenu(client);
  assert.equal((await look()).menu.bottom, 804 - 44 - 8);
  assert.equal((await cut()).menu.bottom, 492 - 44 - 8);
  await stageHeight('');
  const upright = await look();
  assert.equal(upright.menu.bottom, 804 - 44 - 8);
  assert.equal(upright.columns, '2');
  assert.equal(await client.evaluate(() => window.__resizes), 0, 'the window kept its size');

  await client.setViewportSize({ width: 844, height: 390 });
  const side = await look();
  assert.ok(side.menu, 'the list is still open');
  assert.equal(side.columns, '4');
  assert.equal(side.button.top + 22, 328);
  assert.ok(Math.abs(side.menu.right - (side.button.left - 8)) < 0.5 && side.menu.left >= 8 && side.menu.top >= 8 && side.menu.bottom <= 382, JSON.stringify(side));
  await client.setViewportSize({ width: 390, height: 844 });
  assert.deepEqual(await look(), upright);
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

  await openSettings(client);
  await pinch(...await middle('#set-video-h'), 2);
  assert.ok(await scale() > 1.3, `settings zoomed to ${await scale()}`);
  await client.waitForFunction(() => document.body.classList.contains('page-zoomed'));
  await client.evaluate(() => document.getElementById('more-close').click());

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

