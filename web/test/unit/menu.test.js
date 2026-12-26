// Where the menu button and its list go, and which entries the list has (js/menu.js).
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { BUTTON_PX, ENTRIES, buttonPlace, buttonRoom, entryLook, listPlace, listSize } from '../../js/menu.js';

const NONE = { top: 0, right: 0, bottom: 0, left: 0 };
const NOTCH = { top: 0, right: 47, bottom: 21, left: 47 };
const SCREENS = [
  { width: 320, height: 568, safe: NONE },
  { width: 390, height: 844, safe: NONE },
  { width: 390, height: 844, safe: { top: 47, right: 0, bottom: 34, left: 0 } },
  { width: 844, height: 390, safe: NONE },
  { width: 844, height: 390, safe: NOTCH },
  { width: 667, height: 375, safe: NONE },
  { width: 1280, height: 720, safe: NONE },
  // Under a toolbar the stage is lower than the window.
  { width: 390, height: 780, safe: NONE, windowHeight: 844, windowTop: 64 },
  { width: 844, height: 336, safe: NOTCH, windowHeight: 390, windowTop: 54 },
].map((s) => ({ ...s, upright: s.height > s.width, name: `${s.width}x${s.height}, bottom ${s.safe.bottom}` }));

const R = BUTTON_PX / 2;
const boxOf = ({ x, y }) => ({ left: x - R, right: x + R, top: y - R, bottom: y + R });
const overlap = (a, b) => Math.max(0, Math.min(a.right, b.right) - Math.max(a.left, b.left)) * Math.max(0, Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top));
// A 16:9 picture in the middle of the stage.
function pictureOf({ width, height }) {
  const w = Math.min(width, height * 16 / 9);
  const h = w * 9 / 16;
  return { left: (width - w) / 2, right: (width + w) / 2, top: (height - h) / 2, bottom: (height + h) / 2 };
}

test('the button is inside the window, above the bottom safe area and clear of the notch', () => {
  for (const s of SCREENS) {
    const place = buttonPlace(s);
    const box = boxOf(place);
    assert.ok(box.right <= s.width - 8 && box.left > s.width / 2, `${s.name}: x ${place.x}`);
    assert.ok(box.bottom <= s.height - s.safe.bottom - 8 + 0.01, `${s.name}: y ${place.y}`);
    if (s.upright) assert.ok(box.right <= s.width - s.safe.right - 8, s.name);
    else {
      const fromMiddle = place.y - ((s.windowHeight ?? s.height) / 2 - (s.windowTop ?? 0));
      assert.ok(box.right <= s.width - s.safe.right || fromMiddle >= 127, `${s.name}: ${fromMiddle} below the middle`);
    }
  }
});

test('the button covers nothing of a 16:9 picture on phones that leave room beside it', () => {
  for (const s of SCREENS.filter(({ width }) => width !== 667 && width !== 1280)) {
    assert.equal(overlap(boxOf(buttonPlace(s)), pictureOf(s)), 0, s.name);
  }
  // No strip: a small piece at the right edge.
  const se = SCREENS.find(({ width }) => width === 667);
  assert.equal(boxOf(buttonPlace(se)).right, 667 - 16);
});

test('upright the button is 40 px above the safe area, counted from the bottom of the window', () => {
  const lowest = (s) => boxOf(buttonPlace({ upright: true, safe: NONE, ...s })).bottom;
  const home = { top: 47, right: 0, bottom: 34, left: 0 };
  assert.equal(lowest({ width: 390, height: 844 }), 804);
  assert.equal(lowest({ width: 390, height: 844, safe: home }), 770);
  assert.equal(lowest({ width: 320, height: 568 }), 528);
  // Under the toolbar: at the same place in the window.
  assert.equal(lowest({ width: 390, height: 780, windowHeight: 844, windowTop: 64 }) + 64, 804);
  // A 336 px keyboard ends the stage higher up: 8 px above that and the safe area, not 40.
  const typing = { width: 390, height: 844 - 336, safe: home, upright: true, windowHeight: 844 };
  assert.equal(lowest(typing), 508 - 34 - 8);
  assert.equal(overlap(boxOf(buttonPlace(typing)), pictureOf(typing)), 0);
  assert.equal(lowest({ width: 320, height: 568 - 253, windowHeight: 568 }), 315 - 8);
});

test('sideways the button is in the middle of the strip, and moves in where the notch is', () => {
  const at = (more) => buttonPlace({ width: 844, height: 390, safe: NOTCH, upright: false, ...more });
  assert.deepEqual([Math.round(at().x), at().y], [806, 328]);
  // The toolbar does not move it in the window.
  const under = at({ height: 336, windowHeight: 390, windowTop: 54 });
  assert.deepEqual([Math.round(under.x), under.y + 54], [806, 328]);
  // A stage cut short by the keyboard ends beside the notch: inside the safe area then.
  const short = at({ height: 200, windowHeight: 390 });
  assert.equal(short.x + R, 844 - 47);
  assert.ok(at({ height: 90, windowHeight: 390 }).y - R >= 20, 'never off the top');
});

test('the list is inside the safe area, beside or above the button, and scrolls when it must', () => {
  for (const s of SCREENS) {
    const button = buttonPlace(s);
    for (const listHeight of [120, 316, 900]) {
      const size = listSize({ button, ...s });
      const place = listPlace({ button, ...s, listWidth: size.width, listHeight });
      const shown = Math.min(listHeight, place.maxHeight);
      const box = { left: place.left, right: place.left + size.width, top: place.top, bottom: place.top + shown };
      const where = `${s.name}, ${listHeight} high`;
      assert.equal(overlap(box, boxOf(button)), 0, where);
      assert.ok(box.left >= s.safe.left + 8 && box.right <= s.width - s.safe.right - 8, `${where}: ${JSON.stringify(box)}`);
      assert.ok(box.top >= s.safe.top + 8 - 0.01 && box.bottom <= s.height - s.safe.bottom - 8 + 0.01, `${where}: ${JSON.stringify(box)}`);
      assert.equal(size.columns, s.upright ? 2 : 4, where);
      // Four columns of words need this much.
      assert.ok(size.width / size.columns >= 110, `${where}: ${size.width} wide`);
    }
  }
});

test('with the button near the top the list goes below it; with no button, to the top', () => {
  const screen = { width: 390, height: 844, safe: NONE, upright: true };
  const button = { x: 360, y: 60 };
  assert.deepEqual(listPlace({ button, ...screen, listWidth: 300, listHeight: 200 }), { left: 82, top: 90, maxHeight: 746 });
  const desktop = { width: 1280, height: 720, safe: NONE, upright: false, button: null };
  const size = listSize(desktop);
  assert.deepEqual(size, { width: 520, columns: 4 });
  assert.deepEqual(listPlace({ ...desktop, listWidth: size.width, listHeight: 100 }), { left: 380, top: 8, maxHeight: 704 });
});

test('a panel over the stage leaves the button free', () => {
  assert.deepEqual(buttonRoom({ button: { x: 360, y: 814 }, width: 390, height: 844, upright: true }), { right: 0, bottom: 60 });
  assert.deepEqual(buttonRoom({ button: { x: 806, y: 328 }, width: 844, height: 390, upright: false }), { right: 68, bottom: 0 });
});

const shown = (state) => ENTRIES.filter((e) => !entryLook(e, state, { open: false, hidden: false }).hidden).map((e) => e.id);
const LIVE = { live: true, retrying: false, touch: true, zoomed: false, clipboard: true };
const TYPING = ['kbd-toggle', 'keys-toggle', 'touch-esc', 'touch-paste'];
const ALWAYS = ['touch-fullscreen', 'touch-settings'];

test('the entries for each state', () => {
  assert.deepEqual(shown(LIVE), [...TYPING, ...ALWAYS]);
  assert.deepEqual(shown({ ...LIVE, zoomed: true }), ['zoom-reset', 'zoom-pan', ...TYPING, ...ALWAYS]);
  assert.deepEqual(shown({ ...LIVE, clipboard: false }), [...TYPING.slice(0, 3), ...ALWAYS]);
  assert.deepEqual(shown({ ...LIVE, touch: false }), ALWAYS, 'a mouse has a keyboard with it');
  assert.deepEqual(shown({ ...LIVE, live: false }), ALWAYS);
  const retrying = { ...LIVE, retrying: true };
  assert.deepEqual(shown(retrying), [...TYPING, ...ALWAYS]);
  assert.deepEqual(ENTRIES.filter((e) => entryLook(e, retrying, { open: false, hidden: false }).disabled).map((e) => e.id), TYPING.slice(0, 3));
});

test('an open list keeps its entries: one that no longer applies goes grey, a new one waits', () => {
  const paste = ENTRIES.find((e) => e.id === 'touch-paste');
  const gone = { ...LIVE, clipboard: false };
  assert.deepEqual(entryLook(paste, gone, { open: true, hidden: false }), { hidden: false, disabled: true });
  assert.deepEqual(entryLook(paste, gone, { open: false, hidden: false }), { hidden: true, disabled: false });
  assert.equal(entryLook(paste, LIVE, { open: true, hidden: true }).hidden, true);
  assert.deepEqual(entryLook(paste, LIVE, { open: false, hidden: true }), { hidden: false, disabled: false });
});

test('the page has these entries, in this order', () => {
  const html = readFileSync(new URL('../../index.html', import.meta.url), 'utf8');
  const list = html.slice(html.indexOf('<div id="menu"'), html.indexOf('<textarea id="kbd-input"'));
  assert.deepEqual([...list.matchAll(/<button id="([\w-]+)"/g)].map((m) => m[1]), ENTRIES.map((e) => e.id));
});
