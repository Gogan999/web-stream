// The guard (js/guard.js) in a page of its own: what it does with a page that starts, starts late, or
// does not start.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { FakeWindow } from '../lib/fake-dom.js';

const source = readFileSync(new URL('../../js/guard.js', import.meta.url), 'utf8');
const PAGE = '<html><head><script src="https://pc.local/js/main.js"></script></head><body><img src="https://pc.local/a.png"></body></html>';
const settle = () => new Promise((resolve) => { setImmediate(() => setImmediate(resolve)); });

function memory() {
  const map = new Map();
  return { getItem: (k) => map.get(k) ?? null, setItem: (k, v) => { map.set(k, String(v)); }, removeItem: (k) => { map.delete(k); }, map };
}

// One tab. `open()` is one load of the page in it. `did` is what the guard did, in order.
function tab({ storage = memory(), api = 401, next = null, update = async () => {} } = {}) {
  const did = [];
  const reloaded = [];
  const reg = {
    installing: null, waiting: null,
    update: () => { did.push('update'); reg.installing = next; return update(); },
    unregister: async () => { did.push('unregister'); return true; },
  };
  const open = ({ serviceWorker = true, href = 'https://pc.local/' } = {}) => {
    const window = new FakeWindow(PAGE);
    const { document } = window;
    const timers = [];
    const scope = {
      window, document,
      navigator: serviceWorker ? { serviceWorker: { getRegistration: async () => reg, getRegistrations: async () => [reg] } } : {},
      location: { href, reload: () => { did.push('reload'); reloaded.push(scope.location.href); } },
      history: { replaceState: (state, title, url) => { scope.location.href = url; } },
      fetch: async (url) => {
        did.push(url);
        if (api === 'fail') throw new TypeError('Failed to fetch');
        return { status: api };
      },
      setTimeout: (fn) => { timers.push(fn); },
    };
    // Reading it throws where the browser blocks it, hence `with`.
    const blockable = {
      get sessionStorage() {
        if (!storage) throw new Error('SecurityError');
        return storage;
      },
    };
    const run = () => new Function('blockable', ...Object.keys(scope), `with (blockable) { ${source} }`)(blockable, ...Object.values(scope));
    run();
    const script = document.documentElement.querySelector('script');
    const say = async (type, at = script) => { at.dispatchEvent(new Event(type)); await settle(); };
    return {
      window, run, location: scope.location,
      starts: () => { window.wsStarted = true; return say('load'); },
      throws: () => say('load'),
      misses: () => say('error'),
      loaded: async () => { window.dispatchEvent(new Event('load')); await settle(); },
      other: () => say('error', document.body.querySelector('img')),
      waits: async () => { for (const fn of timers.splice(0)) fn(); await settle(); },
      timers,
      note: () => document.body.children.find((c) => c.id === 'guard-note') ?? null,
      press: async () => { document.body.querySelector('button').click(); await settle(); },
    };
  };
  return { open, did, storage, reloaded };
}

test('a page that starts is left alone, however long it takes', async () => {
  const { open, did } = tab();
  const page = open();
  await page.other(); // an icon that failed is nothing
  await settle();
  assert.equal(page.timers.length, 0); // and it doesn't look at the clock
  await page.starts();
  assert.deepEqual(did, []);
  assert.equal(page.note(), null);
});

for (const how of ['throws', 'misses']) {
  test(`main.js ${how} once: the worker is updated, the page reloads and starts`, async () => {
    const { open, did, storage } = tab();
    const page = open();
    await page[how]();
    assert.deepEqual(did, ['update', 'reload']);
    assert.match(page.note().textContent, /Loading the app again/);
    await open().starts();
    assert.deepEqual(did, ['update', 'reload']);
    assert.equal(storage.map.size, 0); // the next time counts from the start
  });

  test(`main.js ${how} every time: two reloads, the second without the worker, then a message`, async () => {
    const { open, did } = tab();
    await open()[how]();
    did.length = 0;
    await open()[how]();
    assert.deepEqual(did, ['/api/session', 'unregister', 'reload']);
    did.length = 0;
    for (let i = 0; i < 3; i++) {
      const page = open();
      await page[how]();
      assert.deepEqual(did, []);
      assert.match(page.note().textContent, /could not start.*Reload$/);
    }
  });
}

test('the Reload button works, again and again', async () => {
  const { open, did } = tab();
  await open().throws();
  await open().throws();
  for (let i = 0; i < 2; i++) {
    const page = open();
    await page.throws();
    did.length = 0;
    await page.press();
    assert.deepEqual(did, ['/api/session', 'unregister', 'reload']);
  }
});

for (const api of ['fail', 530]) {
  test(`the worker and its cache stay when the PC does not answer (${api})`, async () => {
    const { open, did } = tab({ api });
    await open().throws();
    did.length = 0;
    await open().throws();
    assert.deepEqual(did, ['/api/session', 'reload']);
  });
}

const blocked = null;
const forgetful = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
const full = { getItem: () => null, setItem: () => { throw new Error('QuotaExceededError'); }, removeItem: () => {} };
const damaged = { getItem: () => 'x', setItem: () => {}, removeItem: () => {} };
for (const [name, storage] of Object.entries({ blocked, forgetful, full, damaged })) {
  test(`with ${name} storage it never reloads by itself, and the button does`, async () => {
    const { open, did } = tab({ storage });
    const page = open();
    await page.throws();
    assert.deepEqual(did, []);
    assert.match(page.note().textContent, /could not start/);
    await page.press();
    assert.equal(did.at(-1), 'reload');
    await open().starts();
  });
}

test('the reload waits for the new worker, but not forever', async () => {
  const next = Object.assign(new EventTarget(), { state: 'installing' });
  const { open, did } = tab({ next });
  await open().throws();
  assert.deepEqual(did, ['update']);
  next.state = 'activated';
  next.dispatchEvent(new Event('statechange'));
  await settle();
  assert.deepEqual(did, ['update', 'reload']);

  const stuck = tab({ update: () => new Promise(() => {}), next: Object.assign(new EventTarget(), { state: 'installing' }) });
  const page = stuck.open();
  await page.throws();
  assert.deepEqual(stuck.did, ['update']);
  await page.waits(); // for the update
  await page.waits(); // for the worker
  assert.deepEqual(stuck.did, ['update', 'reload']);
});

test('a pairing link main.js already took out of the address is back for the reload', async () => {
  const href = 'https://pc.local/?autoconnect#pair=abcdefghijklmnopqrstuvwx';
  const { open, reloaded } = tab();
  for (let i = 0; i < 3; i++) {
    const page = open({ href });
    page.location.href = 'https://pc.local/?autoconnect';
    await page.throws();
    if (i === 2) await page.press(); // the message's button
  }
  assert.deepEqual(reloaded, [href, href, href]);
});

test('an update that fails and a browser without workers still reload', async () => {
  const { open, did } = tab({ update: async () => { throw new TypeError('offline'); } });
  await open().throws();
  assert.deepEqual(did, ['update', 'reload']);
  const none = tab();
  await none.open({ serviceWorker: false }).throws();
  await none.open({ serviceWorker: false }).throws();
  assert.deepEqual(none.did, ['reload', '/api/session', 'reload']);
});

test('coming after main.js is done with, it looks when the page has loaded, and once', async () => {
  const { open, did } = tab();
  const page = open();
  await page.loaded();
  assert.deepEqual(did, ['update', 'reload']);
  await page.throws();
  assert.deepEqual(did, ['update', 'reload']);

  const fine = tab();
  const started = fine.open();
  await started.starts();
  await started.loaded();
  assert.deepEqual(fine.did, []);
});

test('loaded twice, by index.html and by main.js, it acts once', async () => {
  const { open, did } = tab();
  const page = open();
  page.run();
  await page.throws();
  assert.deepEqual(did, ['update', 'reload']);
});
