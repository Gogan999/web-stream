// The menu button, its list and the message line: where they go, and which entries the list has. Kept
// apart from the page so that every screen size and state is testable without a browser. Places are
// CSS px inside the stage; `safe` is what the notch and the home indicator take from each of its
// sides.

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

// What the button and its list leave free at the bottom: `bars` is what the trackpad's buttons take of
// the stage there (pad.js), the unsafe area included.
const taken = ({ safe, bars = 0 }) => Math.max(safe.bottom, bars);

// The highest and the lowest the middle of the button may be on the stage.
const highest = ({ safe, upright }) => safe.top + (upright ? GAP : SIDEWAYS_TOP) + RADIUS;
const lowest = (screen) => screen.height - taken(screen) - GAP - RADIUS;
// With less than this left of the stage there is no room for the button.
export const LEAST_PX = SIDEWAYS_TOP + BUTTON_PX + GAP;

// A `screen` is the stage, `width` by `height`, in a window `windowHeight` high, `windowTop` down in
// it. A stored place { side, y } has its height as a share of what the window allows, whatever takes
// a part of it for a while: so the button stays put when the toolbar goes, and where a keyboard
// takes the lower part of the stage it moves up only as far as it must.
const shareRange = ({ height, safe, windowHeight = height }) => [GAP + RADIUS, windowHeight - safe.bottom - GAP - RADIUS];

// The middle of the button at the stored `place`; without one, at its usual place on the right.
export function buttonPlace({ place = null, ...screen }) {
  const { width, height, safe, upright, windowHeight = height, windowTop = 0 } = screen;
  const side = place?.side ?? 'right';
  const middle = windowHeight / 2 - windowTop;
  let y = upright ? windowHeight - windowTop - safe.bottom - UPRIGHT_GAP - RADIUS : middle + BELOW_NOTCH;
  if (place) {
    const [from, to] = shareRange(screen);
    y = from + place.y * (to - from) - windowTop;
  }
  y = Math.max(highest(screen), Math.min(y, lowest(screen)));
  let fromEdge = safe[side] + GAP + RADIUS;
  if (!upright) {
    const strip = (width - Math.min(width, windowHeight * PICTURE)) / 2;
    fromEdge = strip >= STRIP_PX ? strip / 2 : EDGE_PX + RADIUS;
    // The strip reaches into the unsafe area, which is free above and below the notch only.
    if (safe[side] && Math.abs(y - middle) < NOTCH_PX) fromEdge = Math.max(fromEdge, safe[side] + RADIUS);
  }
  return { x: side === 'left' ? fromEdge : width - fromEdge, y };
}

// Where it waits without a connection: at the top right, clear of the list of PCs.
export const parkedPlace = ({ width, height, safe }) => ({
  x: width - safe.right - GAP - RADIUS,
  y: Math.min(safe.top + SIDEWAYS_TOP + RADIUS, lowest({ height, safe })),
});

// Under a finger the button goes anywhere on the stage that it could be left at, and between.
export function dragPlace({ x, y, ...screen }) {
  return {
    x: clamp(x, GAP + RADIUS, screen.width - GAP - RADIUS),
    y: Math.max(highest(screen), Math.min(y, lowest(screen))),
  };
}

// The place to store for a button let go at x, y: the nearer side, at that height.
export function placeAt({ x, y, ...screen }) {
  const [from, to] = shareRange(screen);
  return { side: x < screen.width / 2 ? 'left' : 'right', y: clamp((y + (screen.windowTop ?? 0) - from) / Math.max(1, to - from), 0, 1) };
}

// What the list of PCs, which spans the stage, leaves free for the button upright: above or below it,
// where the button has less.
export function buttonRoom({ button, height, upright }) {
  const { y } = button;
  const above = y < height / 2;
  return {
    top: upright && above ? y + RADIUS + GAP : 0,
    bottom: upright && !above ? height - y + RADIUS + GAP : 0,
  };
}

// Where the first-time help goes, `helpWidth` by `helpHeight`: beside the button, towards the middle.
export function helpPlace({ button, width, height, safe, helpWidth, helpHeight }) {
  return {
    left: button.x < width / 2 ? button.x + RADIUS + GAP : button.x - RADIUS - GAP - helpWidth,
    top: Math.max(safe.top + GAP, Math.min(button.y - helpHeight / 2, height - safe.bottom - GAP - helpHeight)),
  };
}

// The list's width and columns. `button` is null where none is shown (a mouse, and the shortcut).
// `crowded`: its entries don't fit in height, so sideways it gets a fifth column where one fits.
export function listSize({ button, width, safe, upright, crowded = false }) {
  const left = safe.left + GAP;
  const right = width - safe.right - GAP;
  if (button && upright) return { width: Math.min(300, right - left), columns: 2 };
  let room = right - left;
  if (button) room = button.x < width / 2 ? right - Math.max(left, button.x + RADIUS + GAP) : Math.min(right, button.x - RADIUS - GAP) - left;
  if (crowded && room >= 600) return { width: 600, columns: 5 };
  const w = Math.min(520, room);
  return { width: w, columns: w < 440 ? 3 : 4 };
}

// Where a list of that width goes, `listHeight` being what it needs to show everything; it scrolls
// in `maxHeight`. Upright it is above or below the button, whichever has more room. Sideways it is
// beside it, towards the middle.
export function listPlace({ button, width, height, safe, upright, bars, listWidth, listHeight }) {
  const left = safe.left + GAP;
  const right = width - safe.right - GAP;
  const top = safe.top + GAP;
  const bottom = height - taken({ safe, bars }) - GAP;
  if (!button) return { left: (width - listWidth) / 2, top, maxHeight: bottom - top };
  const onLeft = button.x < width / 2;
  if (!upright) {
    const maxHeight = bottom - top;
    const shown = Math.min(listHeight, maxHeight);
    const beside = onLeft ? Math.max(left, button.x + RADIUS + GAP) : button.x - RADIUS - GAP - listWidth;
    return { left: beside, top: clamp(button.y - shown / 2, top, bottom - shown), maxHeight };
  }
  const above = button.y - RADIUS - GAP - top;
  const below = bottom - button.y - RADIUS - GAP;
  const maxHeight = Math.max(above, below);
  return {
    left: clamp(onLeft ? button.x - RADIUS : button.x + RADIUS - listWidth, left, right - listWidth),
    top: above >= below ? button.y - RADIUS - GAP - Math.min(listHeight, maxHeight) : button.y + RADIUS + GAP,
    maxHeight,
  };
}

// How long the message line shows `text`: as long as it takes to read, within limits.
export const lineTime = (text) => clamp(text.length * 60, 5000, 12_000);

// Which end of the list's head line Disconnect is at: the right, unless the button is beside that. The
// tap that closes the list must not end the session when it misses. `top` is the list's.
export function disconnectSide({ button, width, top }) {
  const beside = button && button.x >= width / 2 && Math.abs(button.y - top - BUTTON_PX / 2) < 2 * BUTTON_PX;
  return beside ? 'left' : 'right';
}

// The message line's widest, and the least it should have.
const LINE_PX = 420;
const LEAST_LINE_PX = 200;

// Where the message line goes: at the top in the middle, clear of the `blocks` (the boxes of what
// else is on the stage); beside one if that leaves room for words, or else below it. `heightAt` says
// how high the line is at a width. `x` is its middle.
export function linePlace({ width, height, safe, blocks, heightAt }) {
  const highest = safe.top + GAP;
  const middle = width / 2;
  const lineAt = (top) => {
    const near = [];
    for (;;) {
      let left = safe.left + GAP;
      let right = width - safe.right - GAP;
      for (const b of near) {
        if (b.left + b.right < width) left = Math.max(left, b.right + GAP);
        else right = Math.min(right, b.left - GAP);
      }
      const centred = 2 * Math.min(middle - left, right - middle);
      const [x, room] = centred >= LEAST_LINE_PX ? [middle, centred] : [(left + right) / 2, Math.max(0, right - left)];
      const maxWidth = Math.min(LINE_PX, room);
      const bottom = top + heightAt(maxWidth);
      // Narrower is higher, which can reach the next one.
      const more = blocks.filter((b) => !near.includes(b) && b.top < bottom + GAP && b.bottom + GAP > top);
      if (!more.length) return { x, top, maxWidth, fits: bottom <= height - safe.bottom - GAP };
      near.push(...more);
    }
  };
  const places = [highest, ...blocks.map((b) => b.bottom + GAP).filter((top) => top > highest).sort((a, b) => a - b)]
    .map(lineAt).filter((p) => p.fits && p.maxWidth > 0);
  const { x, top, maxWidth } = places.find((p) => p.maxWidth >= LEAST_LINE_PX)
    ?? places.sort((a, b) => b.maxWidth - a.maxWidth)[0]
    // No room anywhere, as over a keyboard.
    ?? { x: middle, top: highest, maxWidth: Math.min(LINE_PX, width - safe.left - safe.right - 2 * GAP) };
  return { x, top, maxWidth };
}

// The list's entries in its order, by the id of their control in index.html. `group`: which part of
// the list it goes in, 0 being the head line. `live`: connected, or trying to be again. `greyed`:
// shown but off. `stays`: the list stays open, to see the result. Those with `bar` are the toolbar's,
// in the list only where there is no toolbar; it says when the toolbar shows them.
const typing = (s) => s.live && s.touch;
const always = () => true;
const fromBar = (id, group, bar, more) => ({ id, group, bar, shows: (s) => s.live && bar(s), ...more });
export const ENTRIES = [
  // Connecting counts too.
  { id: 'connect', group: 0, bar: always, shows: (s) => s.session },
  { id: 'zoom-reset', group: 1, shows: (s) => s.live && s.zoomed },
  { id: 'zoom-pan', group: 1, shows: (s) => s.live && s.zoomed, stays: true },
  { id: 'kbd-toggle', group: 2, shows: typing, greyed: (s) => s.retrying },
  { id: 'keys-toggle', group: 2, shows: typing, greyed: (s) => s.retrying },
  { id: 'touch-esc', group: 2, shows: typing, greyed: (s) => s.retrying },
  { id: 'touch-paste', group: 2, shows: (s) => typing(s) && s.clipboard },
  fromBar('clipboard', 2, (s) => s.clipboard),
  // Without a picture there is nothing to choose for it.
  fromBar('display-quick', 3, (s) => s.displays && !s.pad, { greyed: (s) => s.displayFixed, stays: true }),
  fromBar('mouse-toggle', 3, (s) => !s.pad, { stays: true }),
  fromBar('mic-toggle', 3, (s) => !s.pad, { stays: true }),
  fromBar('files-toggle', 3, (s) => s.files),
  // To the trackpad and back: "Trackpad only" or "Show screen".
  { id: 'pad-toggle', group: 3, shows: typing },
  fromBar('sas', 4, (s) => s.sas),
  { id: 'touch-fullscreen', group: 4, shows: (s) => s.fullscreen },
  { id: 'touch-settings', group: 4, shows: always },
  fromBar('pc-quick', 4, (s) => s.pcs, { stays: true }),
];

// How an entry looks in state `s`. While the list is open nothing moves under the finger: an entry
// that no longer applies goes grey, and a new one waits for the next opening. `hidden` is how it is
// now.
export function entryLook(entry, s, { open, hidden }) {
  const shows = entry.shows(s);
  return { hidden: open ? hidden : !shows, disabled: !!entry.greyed?.(s) || (open && !shows) };
}

// And one of the toolbar's own while it is there.
export const barLook = (entry, s) => ({ hidden: !entry.bar(s), disabled: !!entry.greyed?.(s) });
