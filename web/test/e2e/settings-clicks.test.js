// Every control in the toolbar and its panels is at most three clicks from the closed state, and
// the settings panel fits small screens. Controls are taken from the DOM, so a new one is covered
// without being listed here.
import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';

const serverJs = fileURLToPath(new URL('../../dev/server.mjs', import.meta.url));
const CONTROLS = 'button, select, input:not([type="hidden"]):not([type="file"]), textarea, summary, a[href], [role="button"]';
// What opens each panel. A control anywhere else must be on screen without opening anything.
const OPENERS = { more: '#more-toggle', files: '#files-toggle', keys: '#keys-toggle' };
// Offered only in some states (a shared file, a finished auto-tune, ...): shown by the test.
const STATE_DEPENDENT = ['pc-quick', 'clipboard', 'display-quick', 'sas', 'files-toggle', 'to-host', 'autotune-keep', 'diag-save', 'unpair', 'zoom-reset', 'zoom-pan', 'touch-paste', 'keys-sas'];
// Need a host: shown only when not connected. Connected, they must be on screen by themselves.
const NEEDS_HOST = ['popout'];
// Disabled when not connected, and why: enabled by the test then. Anything else that is disabled
// needs another click first, and fails.
const DISABLED_WITHOUT_HOST = {
  display: 'the host lists its displays on connect',
  'display-quick': 'mirrors Display',
  display2: 'needs the host to have two displays',
  'clip-enabled': 'until the host says it shares its clipboard',
  'update-host': 'until the host says it allows updates',
};
// Touch screens have their own button for this over the stream.
const REPLACED_ON_TOUCH = ['fullscreen'];

const VIEWPORTS = [
  { name: 'desktop', roots: ['bar'], context: { viewport: { width: 1280, height: 720 } } },
  { name: 'phone', roots: ['bar', 'touchbar', 'keys'], context: { viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true } },
];

for (const [n, { name, roots, context }] of VIEWPORTS.entries()) {
  test(`${name}: every control is within three clicks, connected or not`, { timeout: 120000 }, async (t) => {
    const port = 21000 + n * 500 + Math.floor(Math.random() * 500);
    const base = `http://127.0.0.1:${port}`;
    const server = spawn(process.execPath, [serverJs, String(port)], { stdio: ['ignore', 'pipe', 'inherit'] });
    t.after(() => server.kill());
    await new Promise((r) => server.stdout.once('data', r));

    const browser = await chromium.launch({ args: ['--autoplay-policy=no-user-gesture-required', '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows', '--use-fake-ui-for-media-stream', '--use-fake-device-for-media-stream'] });
    t.after(() => browser.close());
    const host = await (await browser.newContext()).newPage();
    await host.goto(`${base}/dev/mock-host.html`);
    await host.waitForFunction(() => window.mockLog?.some((e) => e.ev === 'signaling-open'));

    const ctx = await browser.newContext(context);
    const client = await ctx.newPage();
    const errors = [];
    client.on('pageerror', (e) => errors.push(e.message));
    // Fullscreen would cover the toolbar for the rest of the run.
    await client.addInitScript(() => { Element.prototype.requestFullscreen = () => Promise.reject(new Error('not in this test')); });
    let clicks = 0;
    // A confirm is one more click to accept; dismissing keeps the pairing and settings.
    client.on('dialog', (d) => { clicks++; d.dismiss().catch(() => {}); });
    client.on('popup', (p) => p.close().catch(() => {}));
    client.on('filechooser', () => {});

    await client.goto(`${base}/?diag`);
    await client.waitForSelector('#pair:not([hidden])');
    await client.click('#pair-start');
    await host.waitForFunction(() => window.mockPairingCode);
    await client.fill('#pair-code', await host.evaluate(() => window.mockPairingCode));
    await client.click('#pair-confirm');
    await client.waitForFunction(() => document.body.classList.contains('connected'), null, { timeout: 15000 });

    const setConnected = async (on) => {
      // A running auto-tune owns the status; stop it first.
      await client.evaluate(() => {
        const b = document.getElementById('autotune');
        if (b.textContent === 'Stop auto-tune') { b.disabled = false; b.click(); }
      });
      await client.waitForFunction(() => document.getElementById('autotune').textContent !== 'Stop auto-tune', null, { timeout: 20000 });
      if (await client.evaluate(() => document.body.classList.contains('connected')) !== on) await client.click('#connect');
      if (!on) return;
      await client.waitForFunction(() => document.getElementById('status').dataset.state === 'connected'
        && document.getElementById('display').options.length === 2, null, { timeout: 20000 });
      // So that Update host asks to confirm, as it does when the host allows it.
      await host.evaluate(() => window.__control.send(JSON.stringify({ type: 'remoteUpdate', enabled: true })));
      await client.waitForSelector('#update-host:not([disabled])', { state: 'attached' });
    };
    const toClosedState = () => client.evaluate(() => {
      document.body.classList.remove('fake-fs');
      for (const id of ['more', 'files']) {
        if (document.body.classList.contains(`${id}-open`)) document.getElementById(`${id}-toggle`).click();
      }
      if (!document.getElementById('keys').hidden) document.getElementById('keys-toggle').click();
      document.activeElement?.blur();
    });
    const offer = (connected) => client.evaluate(([hidden, disabled]) => {
      for (const id of hidden) document.getElementById(id).hidden = false;
      for (const id of disabled) document.getElementById(id).disabled = false;
    }, connected ? [STATE_DEPENDENT, []] : [[...STATE_DEPENDENT, ...NEEDS_HOST], Object.keys(DISABLED_WITHOUT_HOST)]);
    const press = async (locator) => {
      clicks++;
      await (context.hasTouch ? locator.tap({ timeout: 3000 }) : locator.click({ timeout: 3000 }));
    };

    for (const connected of [false, true]) {
      await setConnected(connected);
      const controls = await client.evaluate(([roots, selector]) => roots.flatMap((root) => [...document.getElementById(root).querySelectorAll(selector)]
        .map((el, i) => ({ root, i, id: el.id, tag: el.tagName, panel: el.closest('#more, #files, #keys')?.id ?? null,
          label: el.id || `${root} ${el.tagName} "${el.textContent.trim()}"` }))), [roots, CONTROLS]);
      assert.ok(controls.length > 30, `only ${controls.length} controls found`);
      const counts = {};
      for (const c of controls) {
        if (context.hasTouch && REPLACED_ON_TOUCH.includes(c.id)) continue;
        const where = `${connected ? 'connected' : 'not connected'}: ${c.label}`;
        await setConnected(connected).catch((e) => { throw new Error(`before ${where}, after ${Object.keys(counts).at(-1)}: ${e.message}`); });
        await toClosedState();
        await offer(connected);
        clicks = 0;
        const target = client.locator(`#${c.root}`).locator(CONTROLS).nth(c.i);
        if (c.panel) {
          await press(client.locator(OPENERS[c.panel]));
          await offer(connected);
        }
        assert.ok(await target.isVisible(), `${where} is folded away`);
        if (connected && c.id === 'popout') assert.equal(await client.inputValue('#display2'), 'off', 'Pop out is counted with the second monitor off');
        await press(target);
        if (c.tag === 'SELECT') clicks++; // choosing the option
        // A confirm arrives as an event: let it be counted.
        await client.evaluate(() => 0);
        counts[c.label] = clicks;
        assert.ok(clicks <= 3, `${where} takes ${clicks} clicks`);
      }
      assert.equal(counts['reset-settings'], 3, 'the confirm is counted');
      if (connected) {
        assert.equal(counts['update-host'], 3, 'the confirm is counted');
        assert.equal(counts.popout, 2);
      }
    }
    assert.deepEqual(errors, []);
  });
}

test('settings panel: notes are linked and it fits small screens', { timeout: 60000 }, async (t) => {
  const port = 22000 + Math.floor(Math.random() * 500);
  const server = spawn(process.execPath, [serverJs, String(port)], { stdio: ['ignore', 'pipe', 'inherit'] });
  t.after(() => server.kill());
  await new Promise((r) => server.stdout.once('data', r));
  const browser = await chromium.launch();
  t.after(() => browser.close());

  for (const [width, height] of [[320, 568], [390, 844], [844, 390], [1280, 720]]) {
    const size = `${width}x${height}`;
    const small = width < 900;
    const page = await browser.newPage({ viewport: { width, height }, isMobile: small, hasTouch: small });
    await page.goto(`http://127.0.0.1:${port}/`);
    await page.waitForSelector('#pair:not([hidden])');
    // Unpaired, the toolbar is hidden.
    await page.evaluate(() => { document.body.classList.remove('unpaired'); document.getElementById('pair').hidden = true; });
    await page.click('#more-toggle');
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
