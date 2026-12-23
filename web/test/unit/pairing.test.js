import test from 'node:test';
import assert from 'node:assert/strict';
import { takePairingLink } from '../../js/pairing.js';

function fakeLocation(hash) {
  const calls = [];
  const loc = { hash, pathname: '/', search: '?autoconnect' };
  // Like a browser's: the fragment is gone once the address is replaced.
  const hist = { replaceState: (_s, _t, url) => { calls.push(url); loc.hash = ''; } };
  return { loc, hist, calls };
}

test('a pairing link is taken off the address', () => {
  const secret = 'Ab3_-'.repeat(8) + 'xyz';
  const { loc, hist, calls } = fakeLocation(`#pair=${secret}`);
  assert.equal(takePairingLink(loc, hist), secret);
  assert.deepEqual(calls, ['/?autoconnect']);
});

test('a malformed pairing link is dropped, other fragments are left alone', () => {
  let f = fakeLocation('#pair=<script>');
  assert.equal(takePairingLink(f.loc, f.hist), '');
  assert.equal(f.calls.length, 1);
  f = fakeLocation('#pair=short');
  assert.equal(takePairingLink(f.loc, f.hist), '');
  f = fakeLocation('#settings');
  assert.equal(takePairingLink(f.loc, f.hist), null);
  assert.deepEqual(f.calls, []);
  f = fakeLocation('');
  assert.equal(takePairingLink(f.loc, f.hist), null);
});

test('pairing another PC asks for a token, sends no cookie and uses the bearer token', async () => {
  const calls = [];
  const realFetch = globalThis.fetch;
  globalThis.fetch = async (url, opts) => {
    calls.push({ url, opts });
    const paired = !url.endsWith('/api/unpair');
    return { status: 200, json: async () => ({ paired, token: 'tok', pairing_id: 'p', expires_in: 120 }) };
  };
  try {
    const { startPairing, confirmPairing, getSession, unpair } = await import('../../js/pairing.js');
    const target = { origin: 'https://pc2:8443' };
    await startPairing('iPhone', target);
    assert.equal(await confirmPairing('p', '123456', target), 'tok');
    await getSession({ ...target, token: 'tok' });
    await unpair({ ...target, token: 'tok' });
    assert.equal(calls[0].url, 'https://pc2:8443/api/pair/start');
    assert.equal(calls[0].opts.credentials, 'omit');
    assert.equal(calls[0].opts.mode, 'cors');
    assert.deepEqual(JSON.parse(calls[0].opts.body), { device_name: 'iPhone', want_token: true });
    assert.equal(calls[2].opts.headers.Authorization, 'Bearer tok');
    assert.equal(calls[3].opts.headers.Authorization, 'Bearer tok');
    await getSession();
    assert.equal(calls[4].url, '/api/session');
    assert.equal(calls[4].opts.credentials, 'same-origin');
  } finally {
    globalThis.fetch = realFetch;
  }
});

// Runs `body` with fetch answering `status` and the text `body`.
async function answered(status, text, run) {
  const realFetch = globalThis.fetch;
  globalThis.fetch = async () => ({ status, json: async () => JSON.parse(text) });
  try {
    return await run();
  } finally {
    globalThis.fetch = realFetch;
  }
}

test('only the host\'s own answer says whether this device is paired', async () => {
  const { getSession } = await import('../../js/pairing.js');
  for (const target of [undefined, { origin: 'https://pc2:8443', token: 'tok' }]) {
    assert.deepEqual(await answered(200, '{"paired":true,"device":"d"}', () => getSession(target)), { paired: true, device: 'd' });
    assert.deepEqual(await answered(401, '{"paired":false}', () => getSession(target)), { paired: false });
    for (const [status, text] of [[502, '<h1>Bad gateway</h1>'], [401, '<h1>Sign in</h1>'], [403, '{"error":"denied"}'],
      [401, '{}'], [200, '<h1>Sign in</h1>'], [200, 'null'], [503, '{"paired":false}']]) {
      await assert.rejects(answered(status, text, () => getSession(target)), /did not answer/, `${status} ${text}`);
    }
  }
});

test('asking about the session gives up, with or without AbortSignal.timeout', async (t) => {
  const { getSession } = await import('../../js/pairing.js');
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const realFetch = globalThis.fetch;
  const realTimeout = AbortSignal.timeout;
  t.after(() => {
    globalThis.fetch = realFetch;
    AbortSignal.timeout = realTimeout;
  });
  let signal;
  globalThis.fetch = (_url, opts) => new Promise((_resolve, reject) => {
    signal = opts.signal;
    signal.addEventListener('abort', () => reject(new Error('aborted')));
  });
  AbortSignal.timeout = undefined;
  const asked = assert.rejects(getSession(), /aborted/);
  t.mock.timers.tick(7999);
  assert.equal(signal.aborted, false);
  t.mock.timers.tick(1);
  await asked;

  let ms;
  AbortSignal.timeout = (n) => {
    ms = n;
    return AbortSignal.abort();
  };
  globalThis.fetch = async (_url, opts) => { throw opts.signal.reason; };
  await assert.rejects(getSession());
  assert.equal(ms, 8000);
});

test('a server error while pairing says the PC cannot be reached', async () => {
  const { pairingError } = await import('../../js/pairing.js');
  for (const status of [500, 502, 530]) assert.match(pairingError(status), /^Can't reach the PC/);
  assert.match(pairingError(404), /^Pairing failed \(404\)/);
});

test('unpairing is done only on the host\'s own word', async () => {
  const { unpair } = await import('../../js/pairing.js');
  for (const status of [200, 401]) await answered(status, '{"paired":false}', () => unpair());
  for (const [status, text] of [[502, '<h1>Bad gateway</h1>'], [401, '<h1>Sign in</h1>'], [200, '<h1>Sign in</h1>'], [500, '{"error":"internal"}'], [403, '{"error":"bad_origin"}']]) {
    await assert.rejects(answered(status, text, () => unpair()), /did not answer/);
  }
});
