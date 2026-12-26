// Saved PCs: address, name and device token for each host this app can connect to, and once
// connected the id the host gives itself (`hostId`), by which it is known at any address.
import { pageStorage } from './settings.js';

export const LOCAL = 'local';
const KEY = 'ws-hosts';
const LAST_KEY = 'ws-host-last';
const LOCAL_NAME_KEY = 'ws-host-local-name';
const LOCAL_ID_KEY = 'ws-host-local-id';
const VIEWS_KEY = 'ws-host-views';
export const DEFAULT_PORT = 8443;

function read(storage, key, fallback) {
  try {
    const v = storage?.getItem(key);
    return v == null ? fallback : JSON.parse(v);
  } catch {
    return fallback;
  }
}

function write(storage, key, value) {
  try { storage?.setItem(key, JSON.stringify(value)); } catch { /* storage unavailable */ }
}

const valid = (h) => h && typeof h.id === 'string' && typeof h.origin === 'string' && h.id !== LOCAL;

export function loadHosts(storage = pageStorage()) {
  const list = read(storage, KEY, []);
  return Array.isArray(list) ? list.filter(valid) : [];
}

export function saveHosts(list, storage = pageStorage()) {
  write(storage, KEY, list.filter(valid));
}

export function lastHost(storage = pageStorage()) {
  const id = read(storage, LAST_KEY, null);
  return typeof id === 'string' ? id : null;
}

export function setLastHost(id, storage = pageStorage()) {
  write(storage, LAST_KEY, id);
}

export function localName(storage = pageStorage()) {
  const n = read(storage, LOCAL_NAME_KEY, null);
  return typeof n === 'string' ? n : null;
}

export function setLocalName(name, storage = pageStorage()) {
  write(storage, LOCAL_NAME_KEY, name);
}

// The PCs last used as a trackpad only, { <entry id or LOCAL>: 'pad' }, apart from the list itself,
// which older pages rewrite. Any other PC shows its screen.
function padViews(storage) {
  const v = read(storage, VIEWS_KEY, null);
  return v && typeof v === 'object' ? Object.entries(v).filter(([, view]) => view === 'pad') : [];
}

export function usedAsPad(id, storage = pageStorage()) {
  return padViews(storage).some(([key]) => key === id);
}

export function setUsedAsPad(id, on, storage = pageStorage()) {
  if (on === usedAsPad(id, storage)) return;
  const others = padViews(storage).filter(([key]) => key !== id);
  write(storage, VIEWS_KEY, Object.fromEntries(on ? [...others, [id, 'pad']] : others));
}

// The host_id of a welcome (docs/dev/signaling.md).
const isHostId = (v) => typeof v === 'string' && /^[0-9a-f]{32}$/.test(v);

// The page's own PC's id.
export function localHostId(storage = pageStorage()) {
  const id = read(storage, LOCAL_ID_KEY, null);
  return isHostId(id) ? id : null;
}

export function setLocalHostId(hostId, storage = pageStorage()) {
  if (isHostId(hostId) && hostId !== localHostId(storage)) write(storage, LOCAL_ID_KEY, hostId);
}

// Address or pairing link -> { origin, link }; null when it is not one.
export function parseTarget(text) {
  const raw = String(text ?? '').trim();
  if (!raw) return null;
  const hasScheme = /^[a-z][a-z0-9+.-]*:\/\//i.test(raw);
  let url;
  try {
    url = new URL(hasScheme ? raw : `https://${raw}`);
  } catch {
    return null;
  }
  if (!/^https?:$/.test(url.protocol) || !url.hostname) return null;
  if (!hasScheme && !url.port) url.port = String(DEFAULT_PORT);
  const m = /^#pair=([A-Za-z0-9_-]{16,64})$/.exec(url.hash);
  return { origin: url.origin, link: m ? m[1] : null };
}

export function signalUrlFor(origin) {
  const u = new URL(origin);
  return `${u.protocol === 'https:' ? 'wss:' : 'ws:'}//${u.host}/ws`;
}

export function hostLabel(origin) {
  try { return new URL(origin).host; } catch { return origin; }
}

function newId() {
  const b = new Uint8Array(8);
  globalThis.crypto.getRandomValues(b);
  return [...b].map((x) => x.toString(16).padStart(2, '0')).join('');
}

// Adds or replaces the entry for `origin`, keeping what else is known of it; returns [list, entry].
export function upsertHost(list, { origin, token, name }, now = Date.now()) {
  const existing = list.find((h) => h.origin === origin);
  const entry = {
    ...existing,
    id: existing?.id ?? newId(),
    origin,
    token: token ?? existing?.token ?? null,
    name: name || existing?.name || hostLabel(origin),
    added: existing?.added ?? now,
  };
  return [[...list.filter((h) => h.origin !== origin), entry], entry];
}

export function removeHost(list, id) {
  return list.filter((h) => h.id !== id);
}

export function renameHost(list, id, name) {
  if (!name) return list;
  return list.map((h) => (h.id === id ? { ...h, name } : h));
}

// The same list when there is nothing to change.
export function setHostId(list, id, hostId) {
  if (!isHostId(hostId) || !list.some((h) => h.id === id && h.hostId !== hostId)) return list;
  return list.map((h) => (h.id === id ? { ...h, hostId } : h));
}

export function forgetToken(list, id) {
  return list.map((h) => (h.id === id ? { ...h, token: null } : h));
}
