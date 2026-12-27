// App shell cache: the page opens from cache when its own PC is off.
//
// The PC can be updated between any two requests, and an old module next to a new page is a page
// whose buttons do nothing. So a page load takes all its files from one place, picked when it opens,
// and the cache holds one complete version, replaced as a whole. A load the network lets down halfway
// is for js/guard.js, which is therefore the one file that may come from the cache all the same.

// Every stored version is a cache of its own, named CACHE-<number>; the highest is the newest.
const CACHE = 'web-stream-shell-v2';
const NETWORK_TIMEOUT_MS = 4000;
const SHELL = [
  'index.html', 'style.css', 'manifest.webmanifest', 'icons/icon-192.png', 'icons/apple-touch-icon.png',
  'js/autotune.js', 'js/capabilities.js', 'js/clipboard.js', 'js/connection.js', 'js/cursor.js', 'js/decoders.js', 'js/diag.js', 'js/files.js',
  'js/gamepad.js', 'js/guard.js', 'js/health.js', 'js/hosts.js', 'js/input.js', 'js/keymap.js', 'js/main.js', 'js/menu.js', 'js/pad.js', 'js/pairing.js',
  'js/picture.js', 'js/popout.js', 'js/protocol.js', 'js/session.js', 'js/settings.js', 'js/signaling.js',
  'js/softkeys.js', 'js/stats.js', 'js/telemetry.js', 'js/touch.js', 'js/uistate.js', 'js/watchdog.js', 'js/zoom.js',
];
// Needs no other file and fits any version.
const GUARD = 'js/guard.js';
// What every page load asks for. The rest (icons, manifest) the browser fetches when it likes.
const PAGE = SHELL.filter((name) => /\.(html|css|js)$/.test(name));
const BYPASS = /^\/(api\/|ws$|ca\.crt$)/;

// Takes over also when the download fails and nothing is stored. Safari ends the download when the page
// that started it reloads, so on a slow line a worker from before, which mixes versions, would stay.
self.addEventListener('install', (e) => {
  e.waitUntil(refresh().catch(() => {}).then(() => self.skipWaiting()));
});

self.addEventListener('activate', (e) => {
  e.waitUntil(caches.keys()
    .then((keys) => Promise.all(keys.filter((k) => !k.startsWith(`${CACHE}-`)).map((k) => caches.delete(k))))
    .then(() => self.clients.claim()));
});

function withTimeout(promise, ms) {
  return new Promise((resolve, reject) => {
    const t = setTimeout(() => reject(new Error('timeout')), ms);
    promise.then((v) => { clearTimeout(t); resolve(v); }, (e) => { clearTimeout(t); reject(e); });
  });
}

// A file's name in SHELL.
const nameOf = (url) => new URL(url).pathname.slice(1) || 'index.html';

const numberOf = (key) => Number(key.slice(CACHE.length + 1));
const versions = async () => (await caches.keys()).filter((k) => k.startsWith(`${CACHE}-`)).sort((a, b) => numberOf(a) - numberOf(b));

// The newest complete version, name -> response, or null. index.html is written last, so a version
// that has it is complete.
async function stored() {
  for (const key of (await versions()).reverse()) {
    const cache = await caches.open(key);
    if (!await cache.match('index.html', { ignoreVary: true })) continue;
    const requests = await cache.keys();
    return new Map(await Promise.all(requests.map(async (r) => [nameOf(r.url), await cache.match(r, { ignoreVary: true })])));
  }
  return null;
}

// Stores a version; `get(name)` hands over each file. Each is written as it comes, as responses left
// unread hold up the downloads after them.
async function write(get) {
  const older = await versions();
  // Past the newest one, also when the clock was set back.
  const key = `${CACHE}-${Math.max(Date.now(), older.length ? numberOf(older.at(-1)) + 1 : 0)}`;
  const cache = await caches.open(key);
  try {
    await Promise.all(SHELL.filter((name) => name !== 'index.html').map(async (name) => cache.put(name, await get(name))));
    await cache.put('index.html', await get('index.html'));
  } catch (err) {
    await caches.delete(key);
    throw err;
  }
  await Promise.all(older.map((k) => caches.delete(k)));
}

async function download(name) {
  const res = await fetch(name);
  if (!res.ok) throw new Error(`${name}: ${res.status}`);
  return res;
}

// Stores the version the PC serves now.
const refresh = () => write(download);

// Stores what a page load fetched, so that it isn't downloaded a second time. Icons and manifest it
// did not ask for come from the version before.
async function keep(files) {
  const before = await stored();
  await write((name) => files.get(name) ?? before?.get(name) ?? download(name));
}

// One write at a time.
let storing = Promise.resolve();
const store = (work) => { storing = storing.then(work).catch(() => {}); };

// For an answer that came too late to wait for. Slow, not off: the next opening gets what the PC has
// now, however slow it is then. Once for all the files of a load that are late together.
let refreshing = false;
async function refreshAfter(answer) {
  const late = await answer.catch(() => null);
  if (late?.ok && !refreshing) {
    refreshing = true;
    store(() => refresh().finally(() => { refreshing = false; }));
  }
  await storing;
}

// Where each open page gets its files, by client id: `set`, the stored version, or the network, with
// `files` collecting what came. Only the last few, as nothing says when a page is gone. A worker
// that was stopped forgets them, but it is not stopped while a load waits for the network, and a
// load from the cache takes no time.
const loads = new Map();
function remember(id, load) {
  if (!id) return;
  loads.set(id, load);
  if (loads.size > 8) loads.delete(loads.keys().next().value);
}

function collect(load, name, res) {
  if (!load.files || !res.ok || !SHELL.includes(name)) return;
  const { files } = load;
  files.set(name, res.clone());
  if (!PAGE.every((n) => files.has(n))) return;
  load.files = null;
  store(() => keep(files));
}

// Network first; the cache when the host doesn't answer. Behind a tunnel or proxy a PC that is off
// still gets an answer, the tunnel's own 5xx error page, so that counts as no answer too.
async function page(e) {
  const name = nameOf(e.request.url);
  const answer = fetch(e.request);
  let res = await withTimeout(answer, NETWORK_TIMEOUT_MS).catch(() => null);
  if (!res || res.status >= 500) {
    const set = await stored();
    if (set) {
      remember(e.resultingClientId, { set });
      if (!res) e.waitUntil(refreshAfter(answer));
      return (set.get(name) ?? set.get('index.html')).clone();
    }
    res ??= await answer;
  }
  const load = { files: name === 'index.html' ? new Map() : null };
  remember(e.resultingClientId, load);
  collect(load, name, res);
  return res;
}

async function file(e) {
  const name = nameOf(e.request.url);
  const load = loads.get(e.clientId);
  if (load) {
    const hit = load.set?.get(name);
    if (hit) return hit.clone();
    // However long it takes: the page's other files came from the network too.
    const answer = fetch(e.request);
    if (name === GUARD) {
      const res = await answer.catch(() => null);
      const spare = !res || res.status >= 500 ? (await stored())?.get(name) : null;
      if (spare) return spare;
    }
    const res = await answer;
    collect(load, name, res);
    return res;
  }
  // A page this worker did not open: one from before it took over, or a browser that doesn't say
  // which page a navigation leads to.
  const answer = fetch(e.request);
  let res;
  try {
    res = await withTimeout(answer, NETWORK_TIMEOUT_MS);
  } catch (err) {
    const hit = (await stored())?.get(name);
    if (!hit) throw err;
    e.waitUntil(refreshAfter(answer));
    return hit;
  }
  return res.status >= 500 ? (await stored())?.get(name) ?? res : res;
}

self.addEventListener('fetch', (e) => {
  const url = new URL(e.request.url);
  if (e.request.method !== 'GET' || url.origin !== self.location.origin || BYPASS.test(url.pathname)) return;
  const answer = e.request.mode === 'navigate' ? page(e) : file(e);
  e.respondWith(answer);
  e.waitUntil(answer.then(() => storing, () => {}));
});
