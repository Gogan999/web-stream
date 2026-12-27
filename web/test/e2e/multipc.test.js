// End-to-end: one page saves a second PC, connects to it, and swaps between PCs.
import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { chromium } from 'playwright';
import { spawnDevServer, startDevServer } from '../lib/dev-server.js';

// The dev server by name: a second origin, with its own cookies.
const asLocalhost = (base) => base.replace('127.0.0.1', 'localhost');

async function mockHost(ctx, base) {
  const page = await ctx.newPage();
  await page.goto(`${base}/dev/mock-host.html`);
  await page.waitForFunction(() => window.mockLog?.some((e) => e.ev === 'signaling-open'));
  return page;
}

const connected = (page) => page.waitForFunction(() => document.getElementById('status').dataset.state === 'connected'
  && document.getElementById('video').videoWidth > 0, null, { timeout: 20000 });

test('a saved second PC pairs by token, connects, survives a reload and swaps', { timeout: 90000 }, async (t) => {
  const baseA = await startDevServer(t);
  const baseB = asLocalhost(await startDevServer(t));

  const browser = await chromium.launch({ args: ['--autoplay-policy=no-user-gesture-required', '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows'] });
  t.after(() => browser.close());
  const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 } });
  const hostA = await mockHost(ctx, baseA);
  const hostB = await mockHost(ctx, baseB);

  const client = await ctx.newPage();
  const errors = [];
  client.on('pageerror', (e) => errors.push(e.message));
  await client.goto(`${baseA}/`);

  await client.waitForSelector('#pair:not([hidden])');
  await client.click('#pair-other');
  await client.waitForSelector('#add-pc:not([hidden])');
  await client.fill('#add-address', baseB);
  await client.click('#add-start');
  await hostB.waitForFunction(() => window.mockPairingCode);
  const codeB = await hostB.evaluate(() => window.mockPairingCode);
  await client.fill('#add-code', codeB);
  await client.click('#add-confirm');
  await connected(client);
  assert.ok(await hostB.evaluate(() => window.mockLog.some((e) => e.ev === 'pc-connected' || e.ev === 'connected' || /connect/.test(e.ev))));

  const saved = await client.evaluate(() => JSON.parse(localStorage.getItem('ws-hosts')));
  assert.equal(saved.length, 1);
  assert.equal(saved[0].origin, baseB);
  assert.ok(saved[0].token);

  await client.reload();
  await connected(client);
  assert.equal(await client.locator('#pair').isHidden(), true);

  await client.click('#connect');
  await client.waitForSelector('#pc-list li');
  await client.click('#pc-list button.pc-connect:has-text("Pair")');
  await client.waitForSelector('#pair:not([hidden])');
  await client.click('#pair-start');
  await hostA.waitForFunction(() => window.mockPairingCode);
  await client.fill('#pair-code', await hostA.evaluate(() => window.mockPairingCode));
  await client.click('#pair-confirm');
  await connected(client);
  assert.equal(await client.locator('#pc-quick').isVisible(), true);
  const options = await client.$$eval('#pc-quick option', (os) => os.map((o) => o.value));
  assert.equal(options.length, 2);
  assert.equal(await client.inputValue('#pc-quick'), 'local');
  await client.selectOption('#pc-quick', saved[0].id);
  await connected(client);
  assert.equal(await client.evaluate(() => JSON.parse(localStorage.getItem('ws-host-last'))), saved[0].id);

  await client.click('#connect');
  client.once('dialog', (d) => d.accept());
  await client.click('#pc-list .pc-remove');
  await client.waitForFunction(() => document.querySelectorAll('#pc-quick option').length === 1);
  assert.deepEqual(await client.evaluate(() => JSON.parse(localStorage.getItem('ws-hosts'))), []);
  assert.deepEqual(errors, []);
});

test('the app opens from cache when its own PC is off, and offers the saved PCs', { timeout: 90000 }, async (t) => {
  const { server: serverA, base } = await spawnDevServer(t);
  const baseA = asLocalhost(base);
  const baseB = await startDevServer(t);
  const browser = await chromium.launch({ args: ['--autoplay-policy=no-user-gesture-required'] });
  t.after(() => browser.close());
  const ctx = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true });
  const hostB = await mockHost(ctx, baseB);
  const client = await ctx.newPage();
  await client.goto(`${baseA}/`);
  await client.evaluate(() => navigator.serviceWorker.ready);
  await client.click('#pair-other');
  await client.fill('#add-address', baseB);
  await client.click('#add-start');
  await hostB.waitForFunction(() => window.mockPairingCode);
  await client.fill('#add-code', await hostB.evaluate(() => window.mockPairingCode));
  await client.click('#add-confirm');
  await connected(client);
  await client.evaluate(() => caches.keys()).then((k) => assert.ok(k.length > 0));

  serverA.kill();
  await new Promise((r) => serverA.once('exit', r));
  // Not until `load`: Chromium holds that back for a live picture that starts before it, and api/guard.js
  // is still asking the PC that is off. The app is in use by then.
  await client.reload({ waitUntil: 'domcontentloaded' });
  await connected(client);
  assert.match(await client.textContent('#status'), /Connected/);

  // The same PC behind a tunnel: the tunnel answers for it, with an error page for everything.
  let refused = 0;
  const tunnel = http.createServer((req, res) => {
    if (!req.url.startsWith('/api/')) refused++;
    res.writeHead(530, { 'content-type': 'text/html' }).end('<h1>Error 1033</h1>');
  });
  t.after(() => { tunnel.closeAllConnections(); tunnel.close(); });
  await new Promise((resolve, reject) => {
    tunnel.once('error', reject);
    tunnel.listen(Number(new URL(baseA).port), '127.0.0.1', resolve);
  });
  await client.reload();
  await connected(client);
  assert.ok(refused > 0, 'the page was asked for through the tunnel');
});
