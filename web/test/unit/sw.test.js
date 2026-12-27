// The service worker against stand-ins for its globals: what the page gets when the PC, or the
// tunnel in front of it, answers or not, and what is kept for the next time.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const source = readFileSync(new URL('../../sw.js', import.meta.url), 'utf8');
const ORIGIN = 'https://pc.example.com';
const SHELL = [...source.slice(source.indexOf('const SHELL'), source.indexOf('];')).matchAll(/'([^']+)'/g)].map((m) => m[1]);
// What a page load asks for after the page itself.
const FILES = SHELL.filter((name) => /\.(css|js)$/.test(name));
const OLD_CACHE = 'web-stream-shell-v1';

const nameOf = (url) => new URL(url).pathname.slice(1) || 'index.html';
const settle = () => new Promise((resolve) => { setImmediate(() => setImmediate(resolve)); });

// `kept` is the version stored before, 'none' for none. The PC serves `pc.version`; `pc.answers`
// changes that per file: a status, 'fail', or 'slow' until pc.arrive() (true: every file).
async function worker({ kept = 'A', others = {} } = {}) {
  const stores = new Map(Object.entries(others).map(([key, files]) => [key, new Map(Object.entries(files))]));
  const pc = { version: 'B', answers: {}, all: undefined, asked: [], waiting: [], putFails: () => false, now: 1000 };
  pc.arrive = async () => { for (const go of pc.waiting.splice(0)) go(); await settle(); };
  const href = (r) => new URL(typeof r === 'string' ? r : r.url, `${ORIGIN}/`).href;
  const handle = (files) => ({
    match: async (r) => (files.has(href(r)) ? new Response(files.get(href(r))) : undefined),
    keys: async () => [...files.keys()].map((url) => ({ url })),
    put: async (r, res) => {
      const text = await res.text();
      if (pc.putFails(nameOf(href(r)))) throw new Error('QuotaExceededError');
      files.set(href(r), text);
    },
  });
  const caches = {
    keys: async () => [...stores.keys()],
    open: async (key) => {
      if (!stores.has(key)) stores.set(key, new Map());
      return handle(stores.get(key));
    },
    delete: async (key) => stores.delete(key),
  };
  const fetch = async (request) => {
    const name = nameOf(href(request));
    pc.asked.push(name);
    const answer = await pc.hold ?? pc.all ?? pc.answers[name] ?? 200;
    if (answer === 'fail') throw new TypeError('Failed to fetch');
    if (answer === 'slow') await new Promise((resolve) => { pc.waiting.push(resolve); });
    return typeof answer === 'number' && answer !== 200 ? new Response(`error ${answer}`, { status: answer }) : new Response(`${pc.version} ${name}`);
  };
  const timers = new Set();
  const wait = async () => { for (const fn of [...timers]) fn(); await settle(); };
  const handlers = {};
  let skipped = 0;
  const self = {
    addEventListener: (type, fn) => { handlers[type] = fn; }, location: { origin: ORIGIN },
    skipWaiting: async () => { skipped++; }, clients: { claim: async () => {} },
  };
  const scope = {
    self, caches, fetch,
    setTimeout: (fn, ms) => { assert.equal(ms, 4000); timers.add(fn); return fn; }, clearTimeout: (fn) => timers.delete(fn),
    Date: { now: () => pc.now++ },
  };
  new Function(...Object.keys(scope), source)(...Object.values(scope));

  const extend = async (type) => {
    let work;
    handlers[type]({ waitUntil: (p) => { work = p; } });
    await work;
  };
  // What a page gets; undefined when the worker leaves the request to the browser.
  const request = (path, { client = '', opens = '', ...init } = {}) => {
    let answer;
    const e = {
      request: { method: 'GET', mode: 'cors', url: `${ORIGIN}/${path}`, ...init }, clientId: client, resultingClientId: opens,
      respondWith: (p) => { answer = p; }, waitUntil: (p) => { p.catch(() => {}); },
    };
    handlers.fetch(e);
    answer?.catch(() => {});
    return answer;
  };
  let clients = 0;
  // Opens the page at `path`: its answer, and `get` for the files it asks for.
  const open = (path = '?autoconnect') => {
    const client = `client-${++clients}`;
    return { page: request(path, { mode: 'navigate', opens: client }), get: (name) => request(name, { client }) };
  };
  // The text and names of what would be used without the PC.
  const usable = async () => {
    const before = pc.all;
    pc.all = 'fail';
    const { page, get } = open();
    const files = {};
    try {
      files['index.html'] = await (await page).text();
      for (const name of SHELL) files[name] ??= await (await get(name)).text();
    } catch {
      return Object.keys(files).length ? files : null;
    } finally {
      pc.all = before;
    }
    return files;
  };
  const w = { pc, stores, open, request, wait, usable, install: () => extend('install'), activate: () => extend('activate'), skipped: () => skipped };
  if (kept !== 'none') {
    pc.version = kept;
    await w.install();
    Object.assign(pc, { version: 'B', asked: [] });
  }
  return w;
}

const whole = (version) => Object.fromEntries(SHELL.map((name) => [name, `${version} ${name}`]));
const text = async (answer) => (await answer).text();

for (const status of [500, 502, 530]) {
  test(`a ${status} from the tunnel opens the app from cache, and leaves the cache alone`, async () => {
    const w = await worker();
    w.pc.all = status;
    const { page, get } = w.open();
    assert.equal((await page).status, 200);
    assert.equal(await text(page), 'A index.html');
    assert.equal(await text(get('js/main.js')), 'A js/main.js');
    assert.deepEqual(await w.usable(), whole('A'));
  });

  test(`a ${status} with nothing cached is shown as it is and never stored`, async () => {
    const w = await worker({ kept: 'none' });
    w.pc.all = status;
    const { page, get } = w.open();
    assert.equal((await page).status, status);
    assert.equal(await text(page), `error ${status}`);
    assert.equal((await get('js/main.js')).status, status);
    assert.equal(w.stores.size, 0);
  });
}

test('a page opened from the cache gets every file from there, also when the PC answers again', async () => {
  const w = await worker();
  w.pc.answers['index.html'] = 530;
  const { page, get } = w.open();
  assert.equal(await text(page), 'A index.html');
  for (const name of FILES) assert.equal(await text(get(name)), `A ${name}`);
  assert.deepEqual(w.pc.asked, ['index.html']);
  // Twice, as a script and as a module.
  assert.equal(await text(get('js/guard.js')), 'A js/guard.js');
});

test('a file that is not cached keeps its 5xx answer, not the page', async () => {
  const w = await worker();
  w.pc.all = 502;
  const { page, get } = w.open();
  await page;
  assert.equal((await get('js/unknown.js')).status, 502);
});

test('a page opened from the network waits for its files instead of taking old ones', async () => {
  const w = await worker();
  w.pc.answers['js/main.js'] = 'slow';
  const { page, get } = w.open();
  assert.equal(await text(page), 'B index.html');
  const main = get('js/main.js');
  let done = false;
  main.then(() => { done = true; });
  await w.wait();
  assert.equal(done, false);
  await w.pc.arrive();
  assert.equal(await text(main), 'B js/main.js');

  w.pc.answers['js/main.js'] = 'fail';
  await assert.rejects(get('js/main.js'), /Failed to fetch/);
  w.pc.answers['js/main.js'] = 502;
  assert.equal((await get('js/main.js')).status, 502);
});

for (const how of ['fail', 530]) {
  test(`when the network gives out halfway (${how}), only the guard still comes from the cache`, async () => {
    const w = await worker();
    const { page, get } = w.open();
    assert.equal(await text(page), 'B index.html');
    w.pc.all = how;
    assert.equal(await text(get('js/guard.js')), 'A js/guard.js');
    for (const name of FILES.filter((n) => n !== 'js/guard.js')) {
      if (how === 'fail') await assert.rejects(get(name), /Failed to fetch/);
      else assert.equal((await get(name)).status, how);
    }
    // The rest of the load coming after all doesn't make the old guard part of the new version.
    w.pc.all = undefined;
    for (const name of FILES.filter((n) => n !== 'js/guard.js')) await get(name);
    await settle();
    assert.deepEqual(await w.usable(), whole('A'));

    const none = await worker({ kept: 'none' });
    const first = none.open();
    await first.page;
    none.pc.all = how;
    if (how === 'fail') await assert.rejects(first.get('js/guard.js'), /Failed to fetch/);
    else assert.equal((await first.get('js/guard.js')).status, how);
  });
}

test('two pages open at once each keep to their own version', async () => {
  const w = await worker();
  w.pc.answers['index.html'] = 530;
  const first = w.open();
  await first.page;
  w.pc.answers = {};
  const second = w.open();
  await second.page;
  assert.equal(await text(first.get('js/main.js')), 'A js/main.js');
  assert.equal(await text(second.get('js/main.js')), 'B js/main.js');
});

test('no answer in time opens the app from cache; the PC\'s version is stored once it does answer', async () => {
  const w = await worker();
  w.pc.answers['index.html'] = 'slow';
  const { page, get } = w.open();
  await w.wait();
  assert.equal(await text(page), 'A index.html');
  assert.equal(await text(get('js/main.js')), 'A js/main.js');
  assert.deepEqual(w.pc.asked, ['index.html']);
  w.pc.answers = {};
  await w.pc.arrive();
  await settle();
  assert.deepEqual(await w.usable(), whole('B'));
  // The page that is open stays as it is.
  assert.equal(await text(get('js/zoom.js')), 'A js/zoom.js');
});

test('with nothing cached a slow page is waited for', async () => {
  const w = await worker({ kept: 'none' });
  w.pc.answers['index.html'] = 'slow';
  const { page } = w.open();
  await w.wait();
  await w.pc.arrive();
  assert.equal(await text(page), 'B index.html');

  w.pc.answers['index.html'] = 'fail';
  await assert.rejects(w.open().page, /Failed to fetch/);
});

for (const kept of ['A', 'none']) {
  const having = kept === 'A' ? 'over a version from before' : 'with nothing cached';

  test(`what a page load fetched is stored once it is complete, ${having}`, async () => {
    const w = await worker({ kept });
    const before = kept === 'A' ? whole('A') : null;
    const { page, get } = w.open();
    await page;
    for (const name of FILES.slice(0, -1)) await get(name);
    await settle();
    assert.deepEqual(await w.usable(), before);
    w.pc.asked.length = 0;
    await get(FILES.at(-1));
    await settle();
    const icons = SHELL.filter((name) => !/\.(html|css|js)$/.test(name));
    // Nothing is downloaded again, and the icons only when there are none.
    assert.deepEqual(w.pc.asked, [FILES.at(-1), ...(kept === 'A' ? [] : icons)]);
    const now = await w.usable();
    assert.deepEqual(now, { ...whole('B'), ...(kept === 'A' ? Object.fromEntries(icons.map((name) => [name, `A ${name}`])) : {}) });
    assert.equal(w.stores.size, 1);
  });

  for (const bad of [404, 502, 'fail']) {
    test(`a load with a file that came as ${bad} is not stored, ${having}`, async () => {
      const w = await worker({ kept });
      w.pc.answers['js/zoom.js'] = bad;
      const { page, get } = w.open();
      await page;
      for (const name of FILES) await get(name).catch(() => {});
      await settle();
      assert.deepEqual(await w.usable(), kept === 'A' ? whole('A') : null);
    });
  }
}

test('a 404 is passed on', async () => {
  const w = await worker();
  const { page, get } = w.open();
  await page;
  w.pc.answers['js/main.js'] = 404;
  assert.equal(await text(get('js/main.js')), 'error 404');
});

test('a version that could not be written in full is never used', async () => {
  const w = await worker();
  // No room for one file, then a worker stopped halfway: only some files are there.
  w.pc.putFails = (name) => name === 'js/zoom.js';
  const { page, get } = w.open();
  await page;
  for (const name of FILES) await get(name);
  await settle();
  assert.deepEqual(await w.usable(), whole('A'));
  assert.equal(w.stores.size, 1);

  w.stores.set('web-stream-shell-v2-9000', new Map([[`${ORIGIN}/js/main.js`, 'B js/main.js']]));
  assert.deepEqual(await w.usable(), whole('A'));
});

test('index.html is the last file written', async () => {
  const w = await worker();
  const order = [];
  w.pc.putFails = (name) => { order.push(name); return false; };
  await w.install();
  assert.equal(order.length, SHELL.length);
  assert.equal(order.at(-1), 'index.html');
});

test('a newer version wins although the clock was set back', async () => {
  const w = await worker();
  const [[key, files]] = w.stores;
  w.pc.now = 5;
  await w.install();
  w.stores.set(key, files); // the worker was stopped before it deleted this one
  assert.deepEqual(await w.usable(), whole('B'));
});

test('installing stores a whole version, or leaves what was there, and takes over either way', async () => {
  const w = await worker();
  for (const [i, bad] of ['fail', 404, 530].entries()) {
    w.pc.answers['js/zoom.js'] = bad;
    await w.install();
    assert.deepEqual(await w.usable(), whole('A'));
    assert.equal(w.skipped(), 2 + i);
  }
  w.pc.answers = {};
  await w.install();
  assert.deepEqual(await w.usable(), whole('B'));
});

test('a failed download with nothing stored does not leave the worker from before in charge', async () => {
  const w = await worker({ kept: 'none' });
  w.pc.answers['js/zoom.js'] = 'fail';
  await w.install();
  assert.equal(w.skipped(), 1);
  assert.equal(w.stores.size, 0);
  // The next complete page load is stored.
  w.pc.answers = {};
  const { page, get } = w.open();
  await page;
  for (const name of FILES) await get(name);
  await settle();
  assert.deepEqual(await w.usable(), whole('B'));
});

test('activating deletes the cache of the versions before, and only that', async () => {
  const w = await worker({ others: { [OLD_CACHE]: { [`${ORIGIN}/index.html`]: 'old page' } } });
  assert.equal(w.stores.has(OLD_CACHE), true);
  await w.activate();
  assert.equal(w.stores.has(OLD_CACHE), false);
  assert.deepEqual(await w.usable(), whole('A'));
});

test('a page the worker did not open gets the cache when there is no answer in time, or a 5xx', async () => {
  const w = await worker();
  assert.equal(await text(w.request('js/main.js', { client: 'other' })), 'B js/main.js');
  w.pc.answers['js/main.js'] = 'slow';
  const late = w.request('js/main.js', { client: 'other' });
  await w.wait();
  assert.equal(await text(late), 'A js/main.js');
  w.pc.answers['js/main.js'] = 530;
  assert.equal(await text(w.request('js/main.js')), 'A js/main.js');
  w.pc.answers['js/unknown.js'] = 'fail';
  await assert.rejects(w.request('js/unknown.js'), /Failed to fetch/);
  assert.deepEqual(await w.usable(), whole('A'));
});

test('files that come late to a page the worker did not open lead to one new version for the next time', async () => {
  const w = await worker();
  w.pc.answers = { 'js/main.js': 'slow', 'js/zoom.js': 'slow' };
  const files = ['js/main.js', 'js/zoom.js'].map((name) => w.request(name, { client: 'other' }));
  await w.wait();
  assert.deepEqual(await Promise.all(files.map(text)), ['A js/main.js', 'A js/zoom.js']);
  assert.deepEqual(await w.usable(), whole('A'));
  Object.assign(w.pc, { answers: {}, asked: [] });
  await w.pc.arrive();
  await settle();
  assert.equal(w.pc.asked.length, SHELL.length);
  assert.deepEqual(await w.usable(), whole('B'));

  // And again after that one, but not for a late error.
  for (const [status, version] of [[404, 'B'], [200, 'C']]) {
    w.pc.version = 'C';
    let arrive;
    w.pc.hold = new Promise((resolve) => { arrive = () => resolve(status); });
    const late = w.request('js/main.js', { client: 'other' });
    await w.wait();
    assert.equal(await text(late), 'B js/main.js');
    w.pc.hold = null;
    arrive();
    await settle();
    await settle();
    assert.deepEqual(await w.usable(), whole(version));
  }
});

test('the API, the socket, the CA and other origins never go through the cache', async () => {
  const w = await worker();
  w.pc.all = 530;
  for (const path of ['api/session', 'ws', 'ca.crt']) assert.equal(w.request(path), undefined, path);
  assert.equal(w.request('', { url: 'https://other.example.com/index.html' }), undefined);
  assert.equal(w.request('index.html', { method: 'POST' }), undefined);
});
