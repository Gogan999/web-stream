// The page opens while its PC does not answer for a moment, as when a phone's network or tunnel is
// still coming up: it asks again by itself.
import test from 'node:test';
import assert from 'node:assert/strict';
import { chromium } from 'playwright';
import { startDevServer } from '../lib/dev-server.js';

const PHONE = { viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true };

// Fails the page's first `failing` questions to its PC, each time it is opened.
async function start(t, failing) {
  const base = await startDevServer(t);
  const browser = await chromium.launch({ args: ['--autoplay-policy=no-user-gesture-required', '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows'] });
  t.after(() => browser.close());
  const host = await (await browser.newContext()).newPage();
  await host.goto(`${base}/dev/mock-host.html`);
  await host.waitForFunction(() => window.mockLog?.some((e) => e.ev === 'signaling-open'));
  const client = await (await browser.newContext(PHONE)).newPage();
  const errors = [];
  client.on('pageerror', (e) => errors.push(e.message));
  let asked = 0;
  await client.route('**/api/session', (route) => {
    asked++;
    return asked <= failing ? route.abort() : route.continue();
  });
  // Every title of the stage and everything a screen reader is told.
  await client.addInitScript(() => {
    window.__titles = [];
    window.__said = [];
    addEventListener('DOMContentLoaded', () => {
      for (const [id, log] of [['stage-title', window.__titles], ['announce', window.__said]]) {
        const el = document.getElementById(id);
        new MutationObserver(() => { if (el.textContent && log.at(-1) !== el.textContent) log.push(el.textContent); }).observe(el, { childList: true });
      }
    });
  });
  const open = async () => {
    asked = 0;
    await client.goto(`${base}/`);
  };
  return { host, client, errors, open, asked: () => asked };
}

test('one failed request: a new device gets the pairing form, and a paired one connects', { timeout: 60000 }, async (t) => {
  const { host, client, errors, open, asked } = await start(t, 1);
  await open();
  await client.waitForSelector('#pair:not([hidden])', { timeout: 5000 });
  assert.equal(asked(), 2);
  assert.deepEqual(await client.evaluate(() => window.__titles.slice(0, -1)), ['Checking the PC…']);
  assert.equal(await client.evaluate(() => window.__said.length), 1);
  await client.tap('#pair-start');
  await host.waitForFunction(() => window.mockPairingCode);
  await client.fill('#pair-code', await host.evaluate(() => window.mockPairingCode));
  await client.tap('#pair-confirm');
  const live = () => client.waitForFunction(() => document.getElementById('stage-connect').hidden
    && document.getElementById('video').videoWidth > 0, null, { timeout: 20000 });
  await live();

  await open();
  await live();
  assert.equal(asked(), 2);
  assert.equal(await client.isVisible('#pair'), false);
  assert.deepEqual(errors, []);
});

test('no answer at all: unreachable after four requests, once', { timeout: 60000 }, async (t) => {
  const { client, errors, open, asked } = await start(t, Infinity);
  await open();
  await client.waitForFunction(() => /^Can't reach /.test(document.getElementById('stage-title').textContent), null, { timeout: 15000 });
  assert.equal(asked(), 4);
  const titles = await client.evaluate(() => window.__titles);
  assert.deepEqual([titles.length, titles[0]], [2, 'Checking the PC…']);
  assert.equal(await client.evaluate(() => window.__said.length), 1);
  await client.waitForTimeout(5000);
  assert.equal(asked(), 4);
  assert.deepEqual(errors, []);
});
