// What the page's own controls remember on this device, apart from the stream settings: where the
// menu button was left, and which first-time help has been shown.
import { pageStorage } from './settings.js';

const KEY = 'ws-ui';
const SIDES = ['left', 'right'];

// A place of the button (menu.js): the side, and `y` as a share of the height it may have there.
// Null: never moved.
function checkPlace(p) {
  const ok = p && SIDES.includes(p.side) && typeof p.y === 'number' && p.y >= 0 && p.y <= 1;
  return ok ? { side: p.side, y: p.y } : null;
}

// Each stored field is checked and falls back to its default.
export function checkUi(saved) {
  const { button, seen } = saved && typeof saved === 'object' ? saved : {};
  return {
    v: 1,
    button: { upright: checkPlace(button?.upright), sideways: checkPlace(button?.sideways) },
    // `handle`: the fullscreen one for a mouse.
    seen: { button: seen?.button === true, handle: seen?.handle === true },
  };
}

// Storage that is there can still throw when used.
export function loadUi(storage = pageStorage()) {
  try {
    return checkUi(JSON.parse(storage?.getItem(KEY) ?? 'null'));
  } catch {
    return checkUi(null);
  }
}

export function saveUi(state, storage = pageStorage()) {
  try { storage?.setItem(KEY, JSON.stringify(state)); } catch { /* storage unavailable */ }
}
