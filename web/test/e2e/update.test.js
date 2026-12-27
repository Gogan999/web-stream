// The saved app is opened right after the PC was updated: the service worker of the version installed
// before still answers, over a slow connection. The page may come up with files of both versions,
// and has to end up working. With E2E_WEBKIT=1 in Safari's engine too.
import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { execFileSync } from 'node:child_process';
import { readFile } from 'node:fs/promises';
import { extname } from 'node:path';
import { fileURLToPath } from 'node:url';
import * as playwright from 'playwright';

// The version installed before the worker kept versions apart.
const INSTALLED = 'e8dadcb';
const web = fileURLToPath(new URL('../../', import.meta.url));
const git = (...args) => execFileSync('git', args, { cwd: web, maxBuffer: 1e8, stdio: ['ignore', 'pipe', 'ignore'] });
const old = new Map();
try {
  for (const path of git('ls-tree', '-r', '--name-only', INSTALLED, '.').toString().split('\n')) {
    if (/^(index\.html|style\.css|sw\.js|manifest\.webmanifest|js\/.*|icons\/.*)$/.test(path)) old.set(path, git('show', `${INSTALLED}:./${path}`));
  }
} catch { /* a shallow clone doesn't have it */ }
const skip = !old.size && `needs commit ${INSTALLED}`;

const TYPES = { '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css', '.png': 'image/png', '.webmanifest': 'application/manifest+json' };
const engines = ['chromium', ...(process.env.E2E_WEBKIT === '1' ? ['webkit'] : [])];
// Over the 4 s an old worker waits.
const SLOW_MS = 5500;

// A PC that answers every question with "not paired", so a page that works shows its pairing form.
async function start(t, engine) {
  const pc = { updated: false, slow: new Set(), broken: new Set(), status: 0, hangs: false, asked: [], after: null };
  const server = http.createServer(async (req, res) => {
    const path = new URL(req.url, 'http://x').pathname;
    if (pc.hangs) return;
    if (pc.status) return res.writeHead(pc.status, { 'content-type': 'text/html' }).end('<h1>Error 1033</h1>');
    if (path === '/api/session') return res.writeHead(401, { 'content-type': 'application/json' }).end('{"paired":false}');
    const name = pc.updated && path === '/api/guard.js' ? 'js/guard.js' : path.slice(1) || 'index.html';
    pc.asked.push(name);
    if (pc.slow.has(name)) await new Promise((r) => { setTimeout(r, SLOW_MS); });
    const body = pc.updated ? await readFile(`${web}${name}`).catch(() => null) : old.get(name);
    if (!body || pc.broken.has(name)) return res.writeHead(404).end();
    res.writeHead(200, { 'content-type': TYPES[extname(name)], 'cache-control': 'no-store' }).end(body);
    pc.after?.(name);
  });
  await new Promise((r) => { server.listen(0, '127.0.0.1', r); });
  t.after(() => { server.closeAllConnections(); server.close(); });
  const browser = await playwright[engine].launch();
  t.after(() => browser.close());
  const context = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true });
  const base = `http://127.0.0.1:${server.address().port}/?autoconnect`;
  const open = async (hash = '') => {
    const page = await context.newPage();
    page.loads = 0;
    page.on('domcontentloaded', () => { page.loads++; });
    await page.goto(base + hash);
    return page;
  };
  return { pc, open };
}

// The installed app, opened twice so that its worker answers, then closed; then the PC is updated.
async function installed(t, engine) {
  const { pc, open } = await start(t, engine);
  const first = await open();
  await first.evaluate(() => navigator.serviceWorker.ready);
  await first.waitForSelector('#pair:not([hidden])');
  await first.close();
  const second = await open();
  await second.waitForSelector('#pair:not([hidden])');
  assert.equal(await second.evaluate(() => !!navigator.serviceWorker.controller), true);
  assert.deepEqual(await second.evaluate(() => caches.keys()), ['web-stream-shell-v1']);
  await second.close();
  pc.updated = true;
  return { pc, open };
}

// All of the new version, started.
async function started(page) {
  await page.waitForFunction(() => window.wsStarted, null, { timeout: 60000 });
  assert.equal(await page.locator('#menu-help').count(), 1);
  assert.equal(await page.locator('#guard-note').count(), 0);
}

// The same with a PC that answers, and its buttons do something.
async function works(page) {
  await started(page);
  await page.waitForSelector('#pair:not([hidden])');
  await page.tap('#pair-other');
  await page.waitForSelector('#add-pc:not([hidden])');
}

// Waits for one complete version of the new worker's to be all that is stored, other than `before`,
// and returns its name.
async function stored(page, before) {
  for (const end = Date.now() + 30000; Date.now() < end; await page.waitForTimeout(100)) {
    const [key, more] = await page.evaluate(async () => {
      const keys = await caches.keys();
      return keys.length === 1 && await (await caches.open(keys[0])).match('index.html') ? keys : [];
    });
    if (key?.startsWith('web-stream-shell-v2-') && !more && key !== before) return key;
  }
  return assert.fail(`stored: ${await page.evaluate(() => caches.keys())}`);
}

for (const engine of engines) {
  for (const [what, slow] of Object.entries({
    'an old main.js in the new page': ['js/main.js'],
    'a new main.js in the old page': ['index.html'],
    'a missing module in the new page': ['js/menu.js'],
    'a guard as slow as main.js': ['js/guard.js', 'js/main.js'],
  })) {
    test(`${engine}: the first opening after an update: ${what}`, { skip, timeout: 120000 }, async (t) => {
      const { pc, open } = await installed(t, engine);
      pc.slow = new Set(slow);
      const page = await open();
      await works(page);
      assert.ok(page.loads >= 2 && page.loads <= 3, `${page.loads} loads`);
      await stored(page);

      // The PC is off, behind its tunnel: the new version opens from the cache, at once.
      pc.slow.clear();
      pc.status = 530;
      const loads = page.loads;
      await page.reload();
      await page.waitForFunction(() => window.wsStarted && document.getElementById('menu-help'));
      assert.equal(page.loads, loads + 1);
    });
  }

  for (const [what, slow] of Object.entries({ 'an old main.js': 'js/main.js', 'an old page': 'index.html' })) {
    test(`${engine}: a pairing link opened right after an update, with ${what}, is still tried`, { skip, timeout: 120000 }, async (t) => {
      const { pc, open } = await installed(t, engine);
      pc.slow = new Set([slow]);
      const page = await open('#pair=abcdefghijklmnopqrstuvwx');
      await started(page);
      assert.ok(page.loads >= 2, `${page.loads} loads`);
      // This PC doesn't know the link; the page says so.
      await page.waitForFunction(() => /404/.test(document.getElementById('pair-msg').textContent));
      assert.equal(pc.asked.filter((name) => name === 'api/pair/link').length, 1);
    });
  }

  test(`${engine}: a PC that does not answer at all does not hold up the stored version`, { skip, timeout: 120000 }, async (t) => {
    const { pc, open } = await installed(t, engine);
    const page = await open();
    await works(page);
    await stored(page);
    pc.hangs = true;
    await page.reload({ waitUntil: 'commit' });
    await page.waitForFunction(() => window.wsStarted, null, { timeout: 15000 });
  });

  test(`${engine}: a slow load is left alone, and stored without a second download`, { skip, timeout: 120000 }, async (t) => {
    const { pc, open } = await installed(t, engine);
    const first = await open();
    await works(first);
    const before = await stored(first);
    await first.close();
    pc.asked.length = 0;
    pc.slow = new Set(['js/main.js', 'js/guard.js', 'style.css']);
    const page = await open();
    await works(page);
    assert.equal(page.loads, 1);
    await stored(page, before);
    // The guard is both a script of the page and a module of main.js.
    const times = (name) => pc.asked.filter((n) => n === name).length;
    for (const name of ['index.html', 'style.css', 'js/main.js', 'js/menu.js', 'js/session.js']) assert.equal(times(name), 1, name);
  });

  test(`${engine}: a network that gives out halfway through a load ends in the stored version`, { skip, timeout: 120000 }, async (t) => {
    const { pc, open } = await installed(t, engine);
    const first = await open();
    await stored(first);
    await first.close();
    // The page itself still comes, then only the tunnel's error page.
    pc.after = (name) => { if (name === 'index.html') pc.status = 530; };
    const page = await open();
    await started(page);
    assert.equal(page.loads, 2);
    // Its buttons work with the PC still out of reach.
    assert.equal(pc.status, 530);
    await page.tap('#menu-button');
    await page.waitForSelector('#menu:not([hidden])');
  });

  test(`${engine}: files that stay broken end in a message whose button works`, { skip, timeout: 120000 }, async (t) => {
    const { pc, open } = await installed(t, engine);
    pc.broken.add('js/menu.js');
    const page = await open();
    const button = page.locator('#guard-note button');
    await button.waitFor({ timeout: 60000 });
    assert.equal(page.loads, 3);
    await page.waitForTimeout(3000);
    assert.equal(page.loads, 3);
    pc.broken.clear();
    await button.tap();
    await works(page);
    assert.equal(page.loads, 4);
  });
}
