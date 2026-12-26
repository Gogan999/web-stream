// The service worker against stand-ins for its globals: what the page gets when the PC, or the
// tunnel in front of it, answers or not.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const source = readFileSync(new URL('../../sw.js', import.meta.url), 'utf8');
const ORIGIN = 'https://pc.example.com';

// `network` is a status, or 'timeout' for no answer at all. `files` is what the cache holds.
function worker(network, files = {}) {
  const store = new Map(Object.entries(files).map(([path, text]) => [`${ORIGIN}/${path}`, text]));
  const urlOf = (r) => new URL(typeof r === 'string' ? r : r.url, `${ORIGIN}/`);
  const cache = {
    async match(request, { ignoreSearch = false } = {}) {
      const url = urlOf(request);
      if (ignoreSearch) url.search = '';
      const text = store.get(url.href);
      return text === undefined ? undefined : new Response(text);
    },
    async put(request, res) { store.set(urlOf(request).href, await res.text()); },
  };
  const handlers = {};
  const self = { addEventListener: (type, fn) => { handlers[type] = fn; }, location: { origin: ORIGIN } };
  const fetch = () => (network === 'timeout' ? new Promise(() => {}) : Promise.resolve(new Response(`network ${network}`, { status: network })));
  // The 4 s limit without the wait.
  const soon = (fn) => setTimeout(fn, network === 'timeout' ? 0 : 60000);
  new Function('self', 'caches', 'fetch', 'setTimeout', source)(self, { open: async () => cache }, fetch, soon);
  // What the page gets; undefined when the worker leaves the request to the browser.
  const get = (path, init = {}) => {
    let answer;
    handlers.fetch({ request: { method: 'GET', mode: 'cors', url: `${ORIGIN}/${path}`, ...init }, respondWith: (p) => { answer = p; } });
    return answer;
  };
  return { get, store };
}

const CACHED = { 'index.html': 'cached page', 'js/main.js': 'cached module' };

for (const status of [500, 502, 530]) {
  test(`a ${status} from the tunnel opens the app from cache`, async () => {
    const { get, store } = worker(status, CACHED);
    const before = new Map(store);
    const page = await get('?autoconnect', { mode: 'navigate' });
    assert.equal(page.status, 200);
    assert.equal(await page.text(), 'cached page');
    assert.equal(await (await get('js/main.js')).text(), 'cached module');
    assert.deepEqual(store, before);
  });

  test(`a ${status} with nothing cached is shown as it is and never stored`, async () => {
    const { get, store } = worker(status);
    const page = await get('', { mode: 'navigate' });
    assert.equal(page.status, status);
    assert.equal(await page.text(), `network ${status}`);
    assert.equal((await get('js/main.js')).status, status);
    assert.equal(store.size, 0);
  });
}

test('a file that is not cached keeps its 5xx answer, not the page', async () => {
  const res = await worker(502, CACHED).get('js/unknown.js');
  assert.equal(res.status, 502);
});

for (const files of [CACHED, {}]) {
  const having = files === CACHED ? 'with a cached copy' : 'with nothing cached';

  test(`a 200 is passed on and stored, ${having}`, async () => {
    const { get, store } = worker(200, files);
    assert.equal(await (await get('js/main.js')).text(), 'network 200');
    assert.equal(store.get(`${ORIGIN}/js/main.js`), 'network 200');
  });

  test(`a 404 is passed on and not stored, ${having}`, async () => {
    const { get, store } = worker(404, files);
    const res = await get('js/main.js');
    assert.equal(res.status, 404);
    assert.equal(await res.text(), 'network 404');
    assert.equal(store.get(`${ORIGIN}/js/main.js`), files['js/main.js']);
  });
}

test('no answer in time opens the app from cache, and fails with nothing cached', async () => {
  const { get } = worker('timeout', CACHED);
  assert.equal(await (await get('?autoconnect', { mode: 'navigate' })).text(), 'cached page');
  assert.equal(await (await get('js/main.js')).text(), 'cached module');
  await assert.rejects(worker('timeout').get('js/main.js'), /timeout/);
});

test('the API, the socket, the CA and other origins never go through the cache', () => {
  const { get } = worker(530, CACHED);
  for (const path of ['api/session', 'ws', 'ca.crt']) assert.equal(get(path), undefined, path);
  assert.equal(get('', { url: 'https://other.example.com/index.html' }), undefined);
  assert.equal(get('index.html', { method: 'POST' }), undefined);
});
