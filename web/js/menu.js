// The menu button and its list: where they go, and which entries the list has. Kept apart from the
// page so that every screen size and state is testable without a browser. Places are CSS px inside
// the stage; `safe` is what the notch and the home indicator take from each of its sides.

// The button is round and this wide; all of it takes a touch.
export const BUTTON_PX = 44;
const RADIUS = BUTTON_PX / 2;
// Between the button, the list and the edges.
const GAP = 8;
// Upright: up from the safe area, out of the way of swipes from the bottom edge.
const UPRIGHT_GAP = 40;
// Held sideways: down from the top, where a swipe opens the phone's own panels.
const SIDEWAYS_TOP = 20;
// The black strip beside the picture holds the button in its middle from this width on.
const STRIP_PX = 60;
// The button's distance from the edge where there is no such strip.
const EDGE_PX = 16;
// PC screens are mostly this shape. A narrower one only leaves a wider strip.
const PICTURE = 16 / 9;
// Held sideways, a notch reaches less than this from the middle of the screen, button included.
const NOTCH_PX = 127;
// The button's usual height sideways: under the notch, on whichever side that is.
const BELOW_NOTCH = 133;

const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));

// The middle of the button. Its usual height, the strip and the notch belong to the whole window,
// `windowHeight` high with the stage `windowTop` down in it: so the button stays put when the toolbar
// goes, and where a keyboard takes the lower part of the stage it moves up only as far as it must.
export function buttonPlace({ width, height, safe, upright, windowHeight = height, windowTop = 0 }) {
  const lowest = height - safe.bottom - GAP - RADIUS;
  if (upright) {
    const usual = windowHeight - windowTop - safe.bottom - UPRIGHT_GAP - RADIUS;
    return { x: width - safe.right - GAP - RADIUS, y: Math.min(usual, lowest) };
  }
  const middle = windowHeight / 2 - windowTop;
  const y = Math.max(safe.top + SIDEWAYS_TOP + RADIUS, Math.min(middle + BELOW_NOTCH, lowest));
  const strip = (width - Math.min(width, windowHeight * PICTURE)) / 2;
  let fromEdge = strip >= STRIP_PX ? strip / 2 : EDGE_PX + RADIUS;
  // The strip reaches into the unsafe area, which is free above and below the notch only.
  if (safe.right && Math.abs(y - middle) < NOTCH_PX) fromEdge = Math.max(fromEdge, safe.right + RADIUS);
  return { x: width - fromEdge, y };
}

// What a panel that spans the stage leaves free for the button: below it upright, beside it sideways.
export function buttonRoom({ button, width, height, upright }) {
  return upright ? { right: 0, bottom: height - button.y + RADIUS + GAP } : { right: width - button.x + RADIUS + GAP, bottom: 0 };
}

// The list's width and columns. `button` is null where none is shown (a mouse, and the shortcut).
export function listSize({ button, width, safe, upright }) {
  const left = safe.left + GAP;
  const right = width - safe.right - GAP;
  if (button && upright) return { width: Math.min(300, right - left), columns: 2 };
  const room = button ? Math.min(right, button.x - RADIUS - GAP) - left : right - left;
  const w = Math.min(520, room);
  return { width: w, columns: w < 440 ? 3 : 4 };
}

// Where a list of that width goes, `listHeight` being what it needs to show everything; it scrolls
// in `maxHeight`. Upright it is above or below the button, whichever has more room. Sideways it is
// beside it, towards the middle.
export function listPlace({ button, width, height, safe, upright, listWidth, listHeight }) {
  const left = safe.left + GAP;
  const right = width - safe.right - GAP;
  const top = safe.top + GAP;
  const bottom = height - safe.bottom - GAP;
  if (!button) return { left: (width - listWidth) / 2, top, maxHeight: bottom - top };
  if (!upright) {
    const maxHeight = bottom - top;
    const shown = Math.min(listHeight, maxHeight);
    return { left: button.x - RADIUS - GAP - listWidth, top: clamp(button.y - shown / 2, top, bottom - shown), maxHeight };
  }
  const above = button.y - RADIUS - GAP - top;
  const below = bottom - button.y - RADIUS - GAP;
  const maxHeight = Math.max(above, below);
  return {
    left: clamp(button.x + RADIUS - listWidth, left, right - listWidth),
    top: above >= below ? button.y - RADIUS - GAP - Math.min(listHeight, maxHeight) : button.y + RADIUS + GAP,
    maxHeight,
  };
}

// The list's entries, by the id of their button in index.html and in its order. `live`: connected,
// or trying to be again. `greyed`: shown but off. `stays`: the list stays open, to see the result.
const typing = (s) => s.live && s.touch;
export const ENTRIES = [
  { id: 'zoom-reset', shows: (s) => s.live && s.zoomed },
  { id: 'zoom-pan', shows: (s) => s.live && s.zoomed, stays: true },
  { id: 'kbd-toggle', shows: typing, greyed: (s) => s.retrying },
  { id: 'keys-toggle', shows: typing, greyed: (s) => s.retrying },
  { id: 'touch-esc', shows: typing, greyed: (s) => s.retrying },
  { id: 'touch-paste', shows: (s) => typing(s) && s.clipboard },
  { id: 'touch-fullscreen', shows: () => true },
  { id: 'touch-settings', shows: () => true },
];

// How an entry looks in state `s`. While the list is open nothing moves under the finger: an entry
// that no longer applies goes grey, and a new one waits for the next opening. `hidden` is how it is
// now.
export function entryLook(entry, s, { open, hidden }) {
  const shows = entry.shows(s);
  return { hidden: open ? hidden : !shows, disabled: !!entry.greyed?.(s) || (open && !shows) };
}
