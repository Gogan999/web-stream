// Pairing API client.

async function call(method, path, body, { origin = '', token = null } = {}, signal = undefined) {
  const remote = !!origin;
  const headers = {};
  if (body) headers['Content-Type'] = 'application/json';
  if (token) headers.Authorization = `Bearer ${token}`;
  const res = await fetch(origin + path, {
    method,
    mode: remote ? 'cors' : 'same-origin',
    credentials: remote ? 'omit' : 'same-origin',
    cache: 'no-store',
    headers,
    body: body ? JSON.stringify(remote ? { ...body, want_token: true } : body) : undefined,
    signal,
  });
  let data = {};
  try { data = await res.json(); } catch { /* empty body */ }
  return { status: res.status, data };
}

const SESSION_TIMEOUT_MS = 8000;

// Older Safari has no AbortSignal.timeout.
function timeout(ms) {
  if (AbortSignal.timeout) return AbortSignal.timeout(ms);
  const abort = new AbortController();
  setTimeout(() => abort.abort(), ms);
  return abort.signal;
}

// Only the host's own answer says whether this device is paired: a tunnel or proxy in front of a
// PC that is off answers with errors of its own, and a token forgotten on one of those is lost.
// Throws on anything else.
export async function getSession(target) {
  const { status, data } = await call('GET', '/api/session', null, target, timeout(SESSION_TIMEOUT_MS));
  if (status === 200 && data?.paired === true) return { paired: true, device: data.device };
  if (status === 401 && data?.paired === false) return { paired: false };
  throw new Error(`the host did not answer (${status})`);
}

export async function startPairing(deviceName, target) {
  const { status, data } = await call('POST', '/api/pair/start', { device_name: deviceName }, target);
  if (status === 200) return { pairingId: data.pairing_id, expiresIn: data.expires_in };
  throw new Error(pairingError(status, data));
}

// Resolves to the device token when pairing another PC, true for this one.
export async function confirmPairing(pairingId, code, target) {
  const { status, data } = await call('POST', '/api/pair/confirm', { pairing_id: pairingId, code }, target);
  if (status === 200) return data.token ?? true;
  if (status === 403 && data.error === 'bad_code') throw new Error(`Wrong code, ${data.attempts_left ?? 0} attempts left. Check the code on the PC and type it again.`);
  throw new Error(pairingError(status, data));
}

export async function pairWithLink(link, deviceName, target) {
  const { status, data } = await call('POST', '/api/pair/link', { link, device_name: deviceName }, target);
  if (status === 200) return data.token ?? true;
  if (status === 403 && data.error === 'pairing_closed') {
    throw new Error('This pairing QR code has expired or was used. Press "Pair a device" on the host for a new one.');
  }
  throw new Error(pairingError(status, data));
}

// Takes `#pair=<secret>` off the address: null when there is none, '' when it is damaged.
export function takePairingLink(loc = location, hist = history) {
  if (!loc.hash.startsWith('#pair=')) return null;
  const m = /^#pair=([A-Za-z0-9_-]{16,64})$/.exec(loc.hash);
  hist.replaceState(null, '', loc.pathname + loc.search);
  return m ? m[1] : '';
}

export function pairingError(status, data = {}) {
  if (status === 403 && data.error === 'pairing_closed') return 'Pairing is closed. Press "Pair a device" on the host, then request a code here.';
  if (status === 409) return 'Another device is pairing right now; try again in a minute.';
  if (status === 423) return 'Too many wrong codes. Press "Pair a device" on the host again, then request a new code.';
  if (status === 410) return 'That code expired. Press Request code for a new one.';
  if (status === 429) return 'Too many attempts, wait a minute and try again';
  if (status >= 500) return `Can't reach the PC (${status}). Check that it is on and that this device is on the same network or tunnel, then try again.`;
  return `Pairing failed (${status}). Press "Pair a device" on the host, then request a new code.`;
}

// Returns once the host itself says this device is not paired. Throws on anything else: the token
// then still works.
export async function unpair(target) {
  const { status, data } = await call('POST', '/api/unpair', {}, target, timeout(SESSION_TIMEOUT_MS));
  if ((status === 200 || status === 401) && data?.paired === false) return;
  throw new Error(`the host did not answer (${status})`);
}

export function defaultDeviceName(ua = navigator.userAgent) {
  const browser = /Edg\//.test(ua) ? 'Edge' : /OPR\//.test(ua) ? 'Opera' : /Chrome\/|CriOS\//.test(ua) ? 'Chrome'
    : /Safari\//.test(ua) ? 'Safari' : 'Browser';
  const os = /Windows/.test(ua) ? 'Windows' : /iPhone/.test(ua) ? 'iPhone' : /iPad/.test(ua) ? 'iPad'
    : /Mac OS X/.test(ua) ? 'macOS' : /Android/.test(ua) ? 'Android'
    : /CrOS/.test(ua) ? 'ChromeOS' : /Linux/.test(ua) ? 'Linux' : 'unknown OS';
  return `${browser} on ${os}`;
}
