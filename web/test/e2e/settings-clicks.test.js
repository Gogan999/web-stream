// Every control in the toolbar, its panels and the menu button's list is at most three clicks from
// the closed state, in a window and in fullscreen; on a touch screen, where the list is the way in,
// choosing or confirming may be a fourth. And the settings panel fits small screens. Controls are
// taken from the DOM, so a new one is covered without being listed here.
import test from 'node:test';
import assert from 'node:assert/strict';
import { chromium } from 'playwright';
import { startDevServer } from '../lib/dev-server.js';
import { fromMenu, openMenu, openSettings } from '../lib/menu.js';

const CONTROLS = 'button, select, input:not([type="hidden"]):not([type="file"]), textarea, summary, a[href], [role="button"]';
// What opens each panel. A control anywhere else must be on screen without opening anything.
const OPENERS = {
  mouse: { more: ['#more-toggle'], files: ['#files-toggle'] },
  touch: { more: ['#menu-button', '#touch-settings'], files: ['#menu-button', '#files-toggle'], menu: ['#menu-button'], keys: ['#menu-button', '#keys-toggle'] },
};
// Offered only in some states (a finished auto-tune, ...): shown by the test.
const STATE_DEPENDENT = ['autotune-keep', 'diag-save', 'unpair'];
// The toolbar shows these only when connected.
const NEEDS_SESSION = ['clipboard', 'display-quick', 'sas', 'files-toggle'];
// All that a phone's list offers when not connected.
const WITHOUT_SESSION = ['touch-fullscreen', 'touch-settings'];
// Need a host: shown only when not connected. Connected, they must be on screen by themselves.
const NEEDS_HOST = ['popout'];
// Disabled when not connected, and why: enabled by the test then. Anything else that is disabled
// needs another click first, and fails.
const DISABLED_WITHOUT_HOST = {
  display: 'the host lists its displays on connect',
  display2: 'needs the host to have two displays',
  'clip-enabled': 'until the host says it shares its clipboard',
  'update-host': 'until the host says it allows updates',
};
// Left in the toolbar, which a phone does not show; the control named here does the same and is
// counted itself.
const REPLACED_ON_PHONE = { fullscreen: 'touch-fullscreen', 'more-toggle': 'touch-settings' };
// About the menu button and the trackpad, which a mouse does not get: hidden there.
const TOUCH_ONLY = ['menu-side', 'pad-speed'];

const VIEWPORTS = [
  { name: 'desktop', roots: ['bar', 'more', 'files'], context: { viewport: { width: 1280, height: 720 } } },
  { name: 'phone', roots: ['bar', 'more', 'files', 'menu', 'keys'], context: { viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true } },
];

// A dev server, a mock host and a paired, connected client.
async function connectedClient(t, context, prepare = async () => {}) {
  const base = await startDevServer(t);

  const browser = await chromium.launch({ args: ['--autoplay-policy=no-user-gesture-required', '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows', '--use-fake-ui-for-media-stream', '--use-fake-device-for-media-stream'] });
  t.after(() => browser.close());
  const host = await (await browser.newContext()).newPage();
  await host.goto(`${base}/dev/mock-host.html`);
  await host.waitForFunction(() => window.mockLog?.some((e) => e.ev === 'signaling-open'));

  const ctx = await browser.newContext(context);
  const client = await ctx.newPage();
  const errors = [];
  client.on('pageerror', (e) => errors.push(e.message));
  await prepare(client);
  await client.goto(`${base}/?diag`);
  await client.waitForSelector('#pair:not([hidden])');
  await client.click('#pair-start');
  await host.waitForFunction(() => window.mockPairingCode);
  await client.fill('#pair-code', await host.evaluate(() => window.mockPairingCode));
  await client.click('#pair-confirm');
  await client.waitForFunction(() => document.getElementById('status').dataset.state === 'connected'
    && document.getElementById('display').options.length === 2, null, { timeout: 20000 });
  return { host, ctx, client, errors };
}

const noFullscreenApi = (page) => page.addInitScript(() => { Element.prototype.requestFullscreen = () => Promise.reject(new Error('not in this test')); });
const offer = (client, hidden, disabled = []) => client.evaluate(([hidden, disabled]) => {
  for (const id of hidden) document.getElementById(id).hidden = false;
  for (const id of disabled) document.getElementById(id).disabled = false;
}, [hidden, disabled]);

for (const { name, roots, context } of VIEWPORTS) {
  test(`${name}: every control is within three clicks, connected or not`, { timeout: 120000 }, async (t) => {
    // Named in a failure: a bare timeout does not say which control it was on.
    let at = 'setup';
    const named = (e) => { e.message = `${at}: ${e.message}`; throw e; };
    // Fullscreen would cover the toolbar for the rest of the run.
    const { host, ctx, client, errors } = await connectedClient(t, context, noFullscreenApi).catch(named);
    // A second PC, which is off, to switch to.
    await client.evaluate(() => localStorage.setItem('ws-hosts', JSON.stringify([{ id: 'other', origin: 'https://127.0.0.1:9', token: 'x', name: 'OTHER' }])));
    await client.reload();
    const cdp = await ctx.newCDPSession(client);
    const zoomIn = async () => {
      const touch = (type, spread) => cdp.send('Input.dispatchTouchEvent', { type, touchPoints: spread ? [{ x: 150 - spread, y: 300, id: 1 }, { x: 150 + spread, y: 300, id: 2 }] : [] });
      await touch('touchStart', 30);
      for (let i = 1; i <= 8; i++) await touch('touchMove', 30 + i * 6);
      await touch('touchEnd');
      await client.waitForSelector('#zoom-reset:not([hidden])', { state: 'attached', timeout: 3000 });
    };
    let clicks = 0;
    // The list is one level more than the desktop's toolbar.
    const more = context.hasTouch ? 1 : 0;
    // A confirm is one more click to accept; dismissing keeps the pairing and settings.
    client.on('dialog', (d) => { clicks++; d.dismiss().catch(() => {}); });
    client.on('popup', (p) => p.close().catch(() => {}));
    client.on('filechooser', () => {});

    const setConnected = async (on) => {
      // A running auto-tune owns the status; stop it first.
      await client.evaluate(() => {
        const b = document.getElementById('autotune');
        if (b.textContent === 'Stop auto-tune') { b.disabled = false; b.click(); }
      });
      await client.waitForFunction(() => document.getElementById('autotune').textContent !== 'Stop auto-tune', null, { timeout: 20000 });
      if (await client.evaluate(() => document.body.classList.contains('connected')) !== on) {
        if (context.hasTouch) await client.evaluate((id) => document.getElementById(id).click(), on ? 'connect-big' : 'connect');
        else await client.click('#connect');
      }
      if (!on) return;
      // Pressed before, the PC is used as a trackpad, without a picture: back to its screen.
      await client.evaluate(() => { const b = document.getElementById('pad-toggle'); if (b.textContent === 'Show screen') b.click(); });
      await client.waitForFunction(() => document.getElementById('status').dataset.state === 'connected'
        && document.getElementById('display').options.length === 2, null, { timeout: 20000 });
      // So that Update host asks to confirm, as it does when the host allows it; Ctrl+Alt+Del, Files.
      await host.evaluate(() => {
        for (const m of [{ type: 'remoteUpdate', enabled: true }, { type: 'uploads', enabled: true, maxSize: 1 << 20 },
          { type: 'capabilities', clipboard: true, sas: true, hostName: 'MOCK-PC', version: '0.0.0' }]) window.__control.send(JSON.stringify(m));
      });
      // Pressed before, it is off.
      await client.evaluate(() => { const c = document.getElementById('clip-enabled'); if (!c.checked) c.click(); });
      for (const s of ['#update-host:not([disabled])', '#files-toggle:not([hidden])', '#sas:not([hidden])', '#clipboard:not([hidden])']) await client.waitForSelector(s, { state: 'attached' });
    };
    const toClosedState = () => client.evaluate(() => {
      if (document.body.classList.contains('fake-fs')) document.getElementById('fullscreen').click();
      for (const id of ['more', 'files']) {
        if (document.body.classList.contains(`${id}-open`)) document.getElementById(`${id}-close`).click();
      }
      if (document.body.classList.contains('menu-open')) document.getElementById('menu-button').click();
      if (!document.getElementById('keys').hidden) document.getElementById('keys-toggle').click();
      document.activeElement?.blur();
    });
    const setClosed = async (connected) => {
      // First, as an open list takes nothing new.
      await toClosedState();
      await setConnected(connected);
    };
    const offerAll = (connected) => (connected ? offer(client, STATE_DEPENDENT)
      : offer(client, [...STATE_DEPENDENT, ...NEEDS_HOST], Object.keys(DISABLED_WITHOUT_HOST)));
    const press = async (locator) => {
      clicks++;
      await (context.hasTouch ? locator.tap({ timeout: 3000 }) : locator.click({ timeout: 3000 }));
    };

    for (const connected of [false, true]) {
      at = `${connected ? 'connected' : 'not connected'}: before the first control`;
      await setClosed(connected).catch(named);
      const controls = await client.evaluate(([roots, selector]) => roots.flatMap((root) => [...document.getElementById(root).querySelectorAll(selector)]
        .map((el, i) => ({ root, i, id: el.id, tag: el.tagName, panel: el.closest('#more, #files, #menu, #keys')?.id ?? null,
          label: el.id || `${root} ${el.tagName} "${el.textContent.trim()}"` }))), [roots, CONTROLS]);
      assert.ok(controls.length > 30, `only ${controls.length} controls found`);
      const counts = {};
      for (const c of controls) {
        if (context.hasTouch && c.id in REPLACED_ON_PHONE) {
          assert.ok(controls.some((o) => o.id === REPLACED_ON_PHONE[c.id]), `${c.id} has no stand-in`);
          continue;
        }
        const where = `${connected ? 'connected' : 'not connected'}: ${c.label}`;
        if (!context.hasTouch && TOUCH_ONLY.includes(c.id)) {
          assert.equal(await client.evaluate((id) => getComputedStyle(document.getElementById(id).closest('.setting')).display, c.id), 'none', `${where} is offered`);
          continue;
        }
        at = `${where}, closing panels and restoring the connection after ${Object.keys(counts).at(-1)}`;
        await setClosed(connected).catch(named);
        const target = client.locator(`#${c.root}`).locator(CONTROLS).nth(c.i);
        if (context.hasTouch && !connected && c.panel !== 'more' && !WITHOUT_SESSION.includes(c.id)) {
          await openMenu(client);
          // The files themselves are gone, and so is the way to them.
          assert.equal(await client.isVisible(c.panel === 'files' ? '#files-toggle' : `#${c.root} ${c.id ? `#${c.id}` : 'button'} >> nth=0`), false, `${where} is offered`);
          continue;
        }
        if (!connected && (NEEDS_SESSION.includes(c.id) || c.panel === 'files')) {
          assert.equal(await target.isVisible(), false, `${where} is offered`);
          continue;
        }
        if (c.id.startsWith('zoom-') && await client.evaluate(() => document.getElementById('zoom-reset').hidden)) await zoomIn().catch(named);
        await offerAll(connected);
        clicks = 0;
        if (c.panel) {
          at = `${where}, opening ${c.panel}`;
          for (const opener of OPENERS[context.hasTouch ? 'touch' : 'mouse'][c.panel]) {
            await press(client.locator(opener)).catch(named);
            await offerAll(connected);
          }
        }
        assert.ok(await target.isVisible(), `${where} is folded away`);
        assert.ok(clicks < 3, `${where} is reached with click ${clicks + 1}`);
        if (connected && c.id === 'popout') assert.equal(await client.inputValue('#display2'), 'off', 'Pop out is counted with the second monitor off');
        at = `${where}, pressing it`;
        await press(target).catch(named);
        if (c.tag === 'SELECT') clicks++; // choosing the option
        // A confirm arrives as an event: let it be counted.
        await client.evaluate(() => 0);
        counts[c.label] = clicks;
        assert.ok(clicks <= 3 + more, `${where} takes ${clicks} clicks`);
      }
      assert.equal(counts['reset-settings'], 3 + more, 'the confirm is counted');
      if (connected) {
        assert.equal(counts['update-host'], 3 + more, 'the confirm is counted');
        assert.equal(counts.popout, 2 + more);
      }
    }
    assert.deepEqual(errors, []);
  });
}

const PHONE = { viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true };
const FULLSCREEN = [
  { name: 'desktop fullscreen', context: { viewport: { width: 1280, height: 720 } }, fake: false },
  { name: 'Android fullscreen', context: PHONE, fake: false },
  { name: 'iPhone fill-window', context: PHONE, fake: true },
];

const immersive = (client) => client.evaluate(() => document.body.classList.contains('immersive'));
// A confirm or a pop-up drops real fullscreen, some time later: leave for sure, then enter.
async function leaveFullscreen(client) {
  await client.evaluate(async () => {
    if (document.body.classList.contains('fake-fs')) document.getElementById('fullscreen').click();
    else if (document.fullscreenElement) await document.exitFullscreen().catch(() => {});
  });
  await client.waitForFunction(() => !document.fullscreenElement && !document.body.classList.contains('immersive'));
}
async function enterFullscreen(client, touch) {
  if (touch) await fromMenu(client, '#touch-fullscreen');
  else await client.click('#fullscreen');
  await client.waitForFunction(() => document.body.classList.contains('immersive'));
}

for (const { name, context, fake } of FULLSCREEN) {
  test(`${name}: every setting is within three clicks`, { timeout: 120000 }, async (t) => {
    const { client, errors } = await connectedClient(t, context, fake ? noFullscreenApi : undefined);
    const touch = !!context.hasTouch;
    let clicks = 0;
    client.on('dialog', (d) => { clicks++; d.dismiss().catch(() => {}); });
    client.on('popup', (p) => p.close().catch(() => {}));
    client.on('filechooser', () => {});
    const press = async (locator) => {
      clicks++;
      await (touch ? locator.tap({ timeout: 3000 }) : locator.click({ timeout: 3000 }));
    };
    const closed = () => client.evaluate(() => {
      if (document.body.classList.contains('more-open')) document.getElementById('more-toggle').click();
    });
    const enable = () => offer(client, ['autotune-keep', 'diag-save', 'unpair'], ['update-host', 'clip-enabled']);

    const controls = (await client.evaluate((selector) => [...document.querySelectorAll(`#more :is(${selector})`)]
      .map((el) => ({ id: el.id, jump: el.dataset.jump ?? '', tag: el.tagName })), CONTROLS))
      .filter((c) => touch || !TOUCH_ONLY.includes(c.id));
    assert.ok(controls.length > 25, `only ${controls.length} controls found`);
    for (const c of controls) {
      const where = c.id || c.jump;
      await closed();
      // A running auto-tune locks the settings; stop it first.
      await client.evaluate(() => {
        const b = document.getElementById('autotune');
        if (b.textContent === 'Stop auto-tune') b.click();
      });
      await client.waitForFunction(() => document.getElementById('autotune').textContent !== 'Stop auto-tune', null, { timeout: 20000 });
      if (!await client.evaluate(() => document.body.classList.contains('connected'))) await client.evaluate(() => document.getElementById('connect').click());
      await client.waitForFunction(() => document.getElementById('status').dataset.state === 'connected'
        && document.getElementById('display').options.length === 2, null, { timeout: 20000 });
      await leaveFullscreen(client);
      await enterFullscreen(client, touch);
      assert.equal(await client.isVisible('#bar'), !touch, 'the toolbar is not the way in');
      clicks = 0;
      if (touch) {
        await press(client.locator('#menu-button'));
        await press(client.locator('#touch-settings'));
      } else {
        await client.mouse.move(640, 300);
        await client.mouse.move(640, 10);
        await press(client.locator('#fs-settings'));
      }
      await enable();
      const target = client.locator(c.id ? `#${c.id}` : `[data-jump="${c.jump}"]`);
      assert.ok(await target.isVisible(), `${where} is folded away`);
      assert.ok(clicks < 3, `${where} is reached with click ${clicks + 1}`);
      await press(target);
      if (c.tag === 'SELECT') clicks++;
      await client.evaluate(() => 0);
      // The list is one level more than the desktop's button: choosing or confirming is a fourth.
      assert.ok(clicks <= (touch ? 4 : 3), `${where} takes ${clicks} clicks`);
    }
    assert.deepEqual(errors, []);
  });
}

test('fullscreen settings: the shortcut frees a captured mouse, and nothing reaches the host', { timeout: 60000 }, async (t) => {
  const { host, client, errors } = await connectedClient(t, { viewport: { width: 1280, height: 720 } });
  await enterFullscreen(client, false);
  assert.equal(await client.isVisible('#fs-settings'), false);
  await client.mouse.move(640, 400);
  assert.equal(await client.isVisible('#fs-settings'), false, 'only near the top edge');
  await client.mouse.move(640, 10);
  assert.equal(await client.isVisible('#fs-settings'), true);
  await client.waitForSelector('#fs-settings', { state: 'hidden', timeout: 10000 });

  await client.mouse.click(640, 400);
  await client.waitForFunction(() => document.pointerLockElement?.id === 'video');
  await client.keyboard.press('Control+Alt+Shift+KeyO');
  await client.waitForFunction(() => !document.pointerLockElement);
  assert.equal(await client.isVisible('#priority'), true);
  assert.equal(await client.evaluate(() => document.getElementById('more').closest('#stage') !== null), true);

  const sent = async () => {
    await client.waitForTimeout(300);
    return (await host.evaluate(() => window.mockLog)).filter((e) => e.ev === 'input');
  };
  const quiet = async () => {
    // Letting go on opening, and on the lock ending, may still be on the way.
    await sent();
    await host.evaluate(() => { window.mockLog.length = 0; });
    for (const key of ['ArrowDown', 'Tab', 'Space', 'KeyA']) await client.keyboard.press(key);
    await client.click('#set-display-h');
    await client.mouse.wheel(0, 200);
    // Over the stream beside the panel.
    await client.mouse.move(300, 400, { steps: 10 });
    await client.mouse.wheel(0, 200);
    assert.deepEqual(await sent(), []);
  };
  await quiet();
  // The panel scrolls to its last control.
  await client.locator('#reset-settings').scrollIntoViewIfNeeded();
  await client.keyboard.press('Escape');
  assert.equal(await client.isVisible('#priority'), false);

  // Desktop mode, with the mouse resting on the stream beside the panel.
  await client.keyboard.press('Control+Alt+Shift+KeyM');
  await client.mouse.move(300, 400);
  await client.keyboard.press('Control+Alt+Shift+KeyO');
  // The shortcut's own modifiers went out before it opened; let them arrive.
  await sent();
  await host.evaluate(() => { window.mockLog.length = 0; });
  await client.mouse.move(600, 500, { steps: 10 });
  await client.mouse.wheel(0, 200);
  await client.keyboard.press('KeyA');
  assert.deepEqual(await sent(), []);
  await client.keyboard.press('Control+Alt+Shift+KeyO');
  assert.equal(await client.isVisible('#priority'), false);
  await client.keyboard.press('KeyA');
  assert.ok((await sent()).some((e) => e.type === 'key'), 'input resumes once it is closed');

  assert.deepEqual(errors, []);
});

test('settings panel: notes are linked and it fits small screens', { timeout: 60000 }, async (t) => {
  const base = await startDevServer(t);
  const browser = await chromium.launch();
  t.after(() => browser.close());

  for (const [width, height] of [[320, 568], [390, 844], [844, 390], [1280, 720]]) {
    const size = `${width}x${height}`;
    const small = width < 900;
    const page = await browser.newPage({ viewport: { width, height }, isMobile: small, hasTouch: small });
    await page.goto(`${base}/`);
    await page.waitForSelector('#pair:not([hidden])');
    // Unpaired, the toolbar's buttons and the menu button are hidden.
    await page.evaluate(() => { document.body.classList.remove('unpaired'); document.getElementById('pair').hidden = true; });
    if (small) await openSettings(page);
    else await page.click('#more-toggle');
    assert.deepEqual(await page.$$eval('#more [aria-describedby]', (els) => els.filter((el) => !document.getElementById(el.getAttribute('aria-describedby'))).map((el) => el.id)), [], size);
    const fit = await page.evaluate(() => {
      const more = document.getElementById('more');
      const box = more.getBoundingClientRect();
      return {
        inside: box.left >= 0 && box.right <= window.innerWidth && box.bottom <= window.innerHeight,
        sideways: more.scrollWidth - more.clientWidth,
        page: document.documentElement.scrollWidth - window.innerWidth,
        collisions: [...more.querySelectorAll('label > select')].filter((s) => {
          const text = document.createRange();
          text.selectNodeContents(s.parentElement.firstChild);
          const a = text.getBoundingClientRect();
          const b = s.getBoundingClientRect();
          return a.right > b.left && a.bottom > b.top + 1 && a.top < b.bottom - 1;
        }).map((s) => s.id),
      };
    });
    assert.deepEqual(fit, { inside: true, sideways: 0, page: 0, collisions: [] }, size);

    // A shortcut brings its section under the row, and the keyboard carries on from there.
    await page.focus('#set-jump [data-jump="set-audio"]');
    await page.keyboard.press('Enter');
    const gap = await page.evaluate(() => document.getElementById('set-audio').getBoundingClientRect().top - document.getElementById('set-jump').getBoundingClientRect().bottom);
    assert.ok(Math.abs(gap) < 2, `${size}: Audio is ${gap}px from the row`);
    await page.keyboard.press('Tab');
    assert.equal(await page.evaluate(() => document.activeElement.id), 'mic', size);

    // Going up with Shift+Tab, nothing focused ends up under the row.
    await page.evaluate(() => { for (const el of document.querySelectorAll('#more :disabled')) el.disabled = false; });
    await page.focus('#reset-settings');
    const covered = [];
    let seen = 0;
    for (;;) {
      await page.keyboard.press('Shift+Tab');
      const at = await page.evaluate(() => {
        const el = document.activeElement;
        if (!el.closest('#more section')) return null;
        const box = el.getBoundingClientRect();
        return {
          id: el.id,
          visible: box.top >= document.getElementById('set-jump').getBoundingClientRect().bottom - 0.5
            && box.bottom <= document.getElementById('more').getBoundingClientRect().bottom + 0.5,
        };
      });
      if (!at) break;
      seen++;
      if (!at.visible) covered.push(at.id);
    }
    assert.ok(seen > 15, `${size}: only ${seen} controls reached`);
    assert.deepEqual(covered, [], size);
    await page.close();
  }
});
