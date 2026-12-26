// "Trackpad only": the phone is a trackpad with two mouse buttons and media keys, without the PC's
// picture and sound. What is held down and by which finger, what counts as a tap, and where the
// buttons go. Kept apart from the page so that it is testable without a browser.
import { SLOP_PX } from './touch.js';

// The mouse buttons as the PC sees them. The two on the screen and the gestures on the pad can hold
// the same one: it goes down with the first and comes up with the last, so that a tap on the pad does
// not end a drag that a finger on Left keeps going. `by` is whoever holds it.
export class MouseButtons {
  // onChange(button, down) hears every change, also one the PC need not be told of.
  constructor(send, onChange = () => {}) {
    this.send = send;
    this.onChange = onChange;
    this.held = new Map(); // button -> who holds it
  }

  press(button, by) {
    const holders = this.held.get(button);
    if (holders) {
      holders.add(by);
      return;
    }
    this.held.set(button, new Set([by]));
    this.send(button, true);
    this.onChange(button, true);
  }

  release(button, by) {
    const holders = this.held.get(button);
    if (!holders?.delete(by) || holders.size) return;
    this.held.delete(button);
    this.send(button, false);
    this.onChange(button, false);
  }

  // Whether anyone but `by` holds a button.
  heldWithout(by) {
    return [...this.held.values()].some((holders) => holders.size > (holders.has(by) ? 1 : 0));
  }

  // A finger lifted, whatever it held.
  lift(by) {
    for (const button of [...this.held.keys()]) this.release(button, by);
  }

  letGo() {
    for (const [button, holders] of [...this.held]) for (const by of [...holders]) this.release(button, by);
  }

  // The PC has let go of everything already (RELEASE_ALL). Fingers still down hold nothing any more.
  forget() {
    const buttons = [...this.held.keys()];
    this.held.clear();
    for (const button of buttons) this.onChange(button, false);
  }
}

// The click after a tap comes at once, or not at all.
const CLICK_WAIT_MS = 500;

// Tells taps from fingers that slid away, and a finger's click from one by a keyboard or a screen
// reader. A tap counts as the finger lifts: Chromium sends no click while another finger is down.
export class Taps {
  constructor() {
    this.down = new Map(); // finger -> the key it is on, where it came down, and whether it is spent
    this.last = null;
  }

  start(finger, key, x, y) {
    this.down.set(finger, { key, x, y });
  }

  // The key that was tapped, if it was.
  end(finger, x, y, t) {
    const from = this.down.get(finger);
    if (!from) return null;
    this.down.delete(finger);
    this.last = { key: from.key, t };
    return !from.spent && Math.hypot(x - from.x, y - from.y) < SLOP_PX ? from.key : null;
  }

  cancel(finger) {
    this.down.delete(finger);
  }

  // The finger is still down, but its lift does nothing any more, and neither does the click after it.
  spend(finger) {
    const from = this.down.get(finger);
    if (from) from.spent = true;
  }

  // The PC has let go of everything: so for every finger.
  forget() {
    for (const finger of this.down.keys()) this.spend(finger);
  }

  // Whether a click on `key` stands by itself, with no finger behind it that has had its say.
  stands(key, t) {
    return this.last?.key !== key || t - this.last.t >= CLICK_WAIT_MS;
  }
}

const GAP = 8;
// The mouse buttons, lower where height is short.
const BUTTON_PX = 72;
const LOW_BUTTON_PX = 56;
const MEDIA_PX = 48;
// Six media keys in one row with the mouse buttons, the spaces beside them included; and the least a
// mouse button is wide there.
const MEDIA_ROW_PX = 6 * 48 + 5 * 6 + 2 * 12;
const LEAST_BUTTON_PX = 96;
// With the phone's keyboard open the mouse buttons stay only if this much of the pad is left.
export const LEAST_PAD_PX = 120;
// The keyboard is open when it covers more than this of the window.
const KEYBOARD_PX = 80;

// The bars under the pad on a `screen` (menu.js). `keys`: how far down the extra keys reach, 0
// without. `look`: 'one' row, 'two', only the mouse 'buttons', or null for none. `button`: how high
// those are. `bottom`: what stays free below them. `height`: all of it, from the stage's bottom.
// `pad`: how high the pad above is.
export function padBars({ width, height, safe, upright, windowHeight = height, windowTop = 0, keys = 0 }) {
  const typing = windowHeight - windowTop - height > KEYBOARD_PX;
  const side = (px) => Math.max(GAP, px);
  const room = width - side(safe.left) - side(safe.right) - MEDIA_ROW_PX;
  const look = typing ? 'buttons' : !upright && room >= 2 * LEAST_BUTTON_PX ? 'one' : 'two';
  const button = upright && !typing ? BUTTON_PX : LOW_BUTTON_PX;
  // The keyboard covers the home indicator.
  const bottom = typing ? GAP : side(safe.bottom);
  const all = GAP + (look === 'two' ? MEDIA_PX + GAP : 0) + button + bottom;
  const free = height - Math.max(safe.top, keys);
  if (typing && free - all < LEAST_PAD_PX) return { look: null, button, bottom, height: 0, pad: free };
  return { look, button, bottom, height: all, pad: free - all };
}
