// Where the menu button and its list go, and which entries the list has (js/menu.js).
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { BUTTON_PX, ENTRIES, LEAST_PX, barLook, buttonPlace, buttonRoom, disconnectSide, dragPlace, entryLook, helpPlace, linePlace, lineTime, listPlace, listSize, parkedPlace, placeAt } from '../../js/menu.js';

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

// Every place a drag can leave the button in, on both sides.
const PLACES = ['left', 'right'].flatMap((side) => Array.from({ length: 101 }, (_, i) => ({ side, y: i / 100 })));

test('wherever it was left, the button is inside the window, clear of the notch and the edges', () => {
  for (const s of SCREENS) {
    for (const place of PLACES) {
      const at = buttonPlace({ ...s, place });
      const box = boxOf(at);
      const where = `${s.name}, ${JSON.stringify(place)}: ${JSON.stringify(box)}`;
      const edge = place.side === 'left' ? box.left : s.width - box.right;
      assert.ok(edge >= 8 && edge <= 80, where);
      assert.ok(box.top >= s.safe.top + (s.upright ? 8 : 20) - 0.01, where);
      assert.ok(box.bottom <= s.height - s.safe.bottom - 8 + 0.01, where);
      if (s.upright) assert.equal(edge, s.safe[place.side] + 8, where);
      const fromMiddle = Math.abs(at.y - ((s.windowHeight ?? s.height) / 2 - (s.windowTop ?? 0)));
      assert.ok(edge >= s.safe[place.side] || fromMiddle >= 127, `${where}: beside the notch`);
    }
  }
  // Beside the notch it is at the safe area's edge, and above and below in the middle of the strip.
  const at = (y) => buttonPlace({ width: 844, height: 390, safe: NOTCH, upright: false, place: { side: 'left', y } });
  assert.equal(at(0.5).x - R, 47);
  assert.deepEqual([at(0), at(1)].map(({ x }) => Math.round(x)), [38, 38]);
  assert.equal(at(0).y - R, 20);
});

test('a place on the screen and the stored one turn into each other', () => {
  for (const s of SCREENS) {
    for (const place of PLACES) {
      const at = buttonPlace({ ...s, place });
      const again = buttonPlace({ ...s, place: placeAt({ ...s, ...at }) });
      assert.ok(Math.abs(again.x - at.x) < 0.01 && Math.abs(again.y - at.y) < 0.01, `${s.name}, ${JSON.stringify(place)}: ${JSON.stringify([at, again])}`);
    }
  }
  const screen = { width: 390, height: 844, safe: NONE, upright: true };
  assert.deepEqual(placeAt({ ...screen, x: 194, y: 422 }), { side: 'left', y: 0.5 });
  assert.deepEqual(placeAt({ ...screen, x: 196, y: 422 }), { side: 'right', y: 0.5 });
  assert.deepEqual([-50, 2000].map((y) => placeAt({ ...screen, x: 0, y }).y), [0, 1]);
  // The stage of a window too small for anything still gives a share.
  assert.deepEqual(placeAt({ ...screen, height: 40, x: 0, y: 20 }), { side: 'left', y: 0 });
});

test('a keyboard moves a stored place up only as far as it must, and the toolbar does not move it', () => {
  const whole = { width: 390, height: 844, safe: NONE, upright: true };
  const typing = { ...whole, height: 508, windowHeight: 844 };
  for (const y of [0.2, 0.5]) {
    const place = { side: 'left', y };
    assert.deepEqual(buttonPlace({ ...typing, place }), buttonPlace({ ...whole, place }), `${y}: there is room`);
  }
  assert.equal(buttonPlace({ ...typing, place: { side: 'left', y: 0.9 } }).y + R, 500);
  const place = { side: 'right', y: 0.4 };
  const under = buttonPlace({ ...whole, height: 780, windowHeight: 844, windowTop: 64, place });
  assert.ok(Math.abs(under.y + 64 - buttonPlace({ ...whole, place }).y) < 0.01);
  // The least a stage can have and still hold it.
  const least = { width: 844, height: LEAST_PX, safe: NONE, upright: false, windowHeight: 390 };
  for (const p of PLACES) assert.deepEqual([buttonPlace({ ...least, place: p }).y - R, LEAST_PX], [20, 72]);
});

test('without a connection it waits at the top right, inside the safe area', () => {
  for (const { name, ...screen } of SCREENS) {
    const { right, top, bottom } = boxOf(parkedPlace(screen));
    assert.deepEqual([right, top], [screen.width - screen.safe.right - 8, screen.safe.top + 20], name);
    assert.ok(bottom <= screen.height - screen.safe.bottom - 8, name);
  }
  // A keyboard leaves it no more than that.
  assert.equal(parkedPlace({ width: 390, height: LEAST_PX - 5, safe: NONE }).y, LEAST_PX - 5 - 30);
});

test('under a finger the button stays on the stage', () => {
  const s = { width: 844, height: 390, safe: NOTCH, upright: false };
  assert.deepEqual(dragPlace({ ...s, x: 400, y: 200 }), { x: 400, y: 200 });
  assert.deepEqual(dragPlace({ ...s, x: -9, y: -9 }), { x: 30, y: 42 });
  assert.deepEqual(dragPlace({ ...s, x: 999, y: 999 }), { x: 814, y: 390 - 21 - 30 });
});

test('the first-time help is beside the button, inside the safe area', () => {
  const help = { helpWidth: 184, helpHeight: 60 };
  for (const s of SCREENS) {
    for (const place of PLACES) {
      const button = buttonPlace({ ...s, place });
      const { left, top } = helpPlace({ button, ...s, ...help });
      const box = { left, right: left + 184, top, bottom: top + 60 };
      const where = `${s.name}, ${JSON.stringify(place)}: ${JSON.stringify(box)}`;
      assert.equal(overlap(box, boxOf(button)), 0, where);
      assert.ok(box.left >= s.safe.left && box.right <= s.width - s.safe.right, where);
      assert.ok(box.top >= s.safe.top + 8 - 0.01 && box.bottom <= s.height - s.safe.bottom - 8 + 0.01, where);
    }
  }
});

// Words as long as auto-tune's, 7 px a letter and 19 px a row.
const heightAt = (px) => 16 + 19 * Math.ceil(700 / Math.max(1, px - 26));
const lineBox = ({ x, top, maxWidth }) => ({ left: x - maxWidth / 2, right: x + maxWidth / 2, top, bottom: top + heightAt(maxWidth) });

test('the message line is at the top in the middle, inside the safe area', () => {
  for (const s of SCREENS) {
    const line = linePlace({ ...s, blocks: [], heightAt });
    assert.deepEqual([line.x, line.top], [s.width / 2, s.safe.top + 8], s.name);
    assert.equal(line.maxWidth, Math.min(420, s.width - 16 - 2 * s.safe.left), s.name);
  }
});

test('the message line keeps clear of the button, its help, the gesture card and the keys', () => {
  for (const s of SCREENS) {
    const { width, height, safe, upright } = s;
    for (const place of PLACES) {
      const button = buttonPlace({ ...s, place });
      const onLeft = button.x < width / 2;
      const { left, top } = helpPlace({ button, ...s, helpWidth: 184, helpHeight: 60 });
      const help = { left, right: left + 184, top, bottom: top + 60 };
      // As in style.css: low on an upright screen, or as high as it needs on the far side from the button.
      const from = upright ? safe.left + 60 : onLeft ? width - safe.right - 278 : safe.left + 8;
      const card = { left: from, right: from + 270, top: upright ? height * 2 / 3 : 16, bottom: height - safe.bottom - 8 };
      const keys = { left: 6, right: width - 6, top: safe.top + 6, bottom: safe.top + 130 };
      for (const [what, blocks] of Object.entries({ button: [], help: [help], card: [card], keys: [keys] })) {
        const all = [...blocks, boxOf(button)];
        const line = linePlace({ ...s, blocks: all, heightAt });
        const box = lineBox(line);
        const where = `${s.name}, ${JSON.stringify(place)}, ${what}: ${JSON.stringify([box, all])}`;
        for (const b of all) assert.equal(overlap(box, b), 0, where);
        assert.ok(line.maxWidth >= 200, where);
        assert.ok(box.left >= safe.left && box.right <= width - safe.right, where);
        assert.ok(box.top >= safe.top + 8 && box.bottom <= height - safe.bottom - 8, where);
      }
    }
  }
});

test('a message shows 5 s, a longer one for longer, and none over 12 s', () => {
  const time = (length) => lineTime('x'.repeat(length));
  assert.deepEqual([0, 20, 80].map(time), [5000, 5000, 5000]);
  assert.deepEqual([100, 150].map(time), [6000, 9000]);
  assert.deepEqual([200, 2000].map(time), [12_000, 12_000]);
});

test('the message line stays on a stage with no room for it', () => {
  const s = { width: 844, height: 99, safe: NOTCH };
  const keys = { left: 6, right: 838, top: 6, bottom: 93 };
  assert.deepEqual(linePlace({ ...s, blocks: [keys], heightAt }), { x: 422, top: 8, maxWidth: 420 });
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

test('wherever the button was left, the list is beside it and inside the safe area', () => {
  for (const s of SCREENS) {
    for (const place of PLACES) {
      const button = buttonPlace({ ...s, place });
      const size = listSize({ button, ...s });
      for (const listHeight of [120, 316]) {
        const list = listPlace({ button, ...s, listWidth: size.width, listHeight });
        const box = { left: list.left, right: list.left + size.width, top: list.top, bottom: list.top + Math.min(listHeight, list.maxHeight) };
        const where = `${s.name}, ${JSON.stringify(place)}, ${listHeight} high: ${JSON.stringify(box)}`;
        assert.equal(overlap(box, boxOf(button)), 0, where);
        assert.ok(box.left >= s.safe.left + 8 - 0.01 && box.right <= s.width - s.safe.right - 8 + 0.01, where);
        assert.ok(box.top >= s.safe.top + 8 - 0.01 && box.bottom <= s.height - s.safe.bottom - 8 + 0.01, where);
        assert.ok(size.width >= 250 && list.maxHeight >= 200, `${where}: too small to use`);
      }
    }
  }
});

test('sideways a list too high for the window gets a fifth column, where one fits', () => {
  for (const s of SCREENS) {
    const button = buttonPlace(s);
    const usual = listSize({ button, ...s });
    const crowded = listSize({ button, ...s, crowded: true });
    if (s.upright || s.width === 667) assert.deepEqual(crowded, usual, s.name);
    else {
      assert.deepEqual(crowded, { width: 600, columns: 5 }, s.name);
      const { left } = listPlace({ button, ...s, listWidth: 600, listHeight: 300 });
      assert.ok(left >= s.safe.left + 8 && left + 600 <= button.x - R, s.name);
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

test('upright the list of PCs leaves the button free, above or below it, where that costs less', () => {
  const upright = { height: 844, upright: true };
  assert.deepEqual(buttonRoom({ button: { x: 360, y: 814 }, ...upright }), { top: 0, bottom: 60 });
  assert.deepEqual(buttonRoom({ button: { x: 30, y: 100 }, ...upright }), { top: 130, bottom: 0 });
  assert.deepEqual(buttonRoom({ button: { x: 806, y: 328 }, height: 390, upright: false }), { top: 0, bottom: 0 });
});

const shown = (state) => ENTRIES.filter((e) => !entryLook(e, state, { open: false, hidden: false }).hidden).map((e) => e.id);
const LIVE = { session: true, live: true, retrying: false, touch: true, zoomed: false, clipboard: true, fullscreen: true };
const TYPING = ['kbd-toggle', 'keys-toggle', 'touch-esc', 'touch-paste', 'clipboard'];
const PC = ['mouse-toggle', 'mic-toggle', 'pad-toggle'];
const ALWAYS = ['touch-fullscreen', 'touch-settings'];

test('the entries for each state', () => {
  assert.deepEqual(shown(LIVE), ['connect', ...TYPING, ...PC, ...ALWAYS]);
  const everything = { ...LIVE, zoomed: true, displays: true, files: true, sas: true, pcs: true };
  assert.deepEqual(shown(everything), ENTRIES.map((e) => e.id));
  assert.deepEqual(shown({ ...LIVE, clipboard: false }), ['connect', ...TYPING.slice(0, 3), ...PC, ...ALWAYS]);
  assert.deepEqual(shown({ ...LIVE, touch: false }), ['connect', 'clipboard', 'mouse-toggle', 'mic-toggle', ...ALWAYS], 'a mouse has a keyboard with it');
  assert.deepEqual(shown({ ...everything, live: false }), ['connect', ...ALWAYS], 'connecting');
  assert.deepEqual(shown({ ...everything, live: false, session: false }), ALWAYS, 'not connected');
  assert.deepEqual(shown({ ...LIVE, live: false, session: false, fullscreen: false }), ['touch-settings'], 'an iPhone');
  const retrying = { ...everything, retrying: true };
  assert.deepEqual(shown(retrying), ENTRIES.map((e) => e.id));
  const greyed = (s) => ENTRIES.filter((e) => entryLook(e, s, { open: false, hidden: false }).disabled).map((e) => e.id);
  assert.deepEqual(greyed(retrying), TYPING.slice(0, 3));
  assert.deepEqual(greyed({ ...everything, displayFixed: true }), ['display-quick']);
});

test('a trackpad has no entries about the picture and the microphone, and the way back', () => {
  const pad = { ...LIVE, pad: true, displays: true, files: true, sas: true, pcs: true };
  assert.deepEqual(shown(pad), ENTRIES.map((e) => e.id).filter((id) => !['zoom-reset', 'zoom-pan', 'display-quick', 'mouse-toggle', 'mic-toggle'].includes(id)));
  assert.deepEqual(shown({ ...LIVE, pad: true }), ['connect', ...TYPING, 'pad-toggle', ...ALWAYS]);
});

test('above the trackpad\'s buttons the menu button and its list cover none of them', () => {
  for (const s of SCREENS.filter((s) => s.width < 900)) {
    const bars = (s.upright ? 136 : 64) + Math.max(8, s.safe.bottom);
    const top = s.height - bars;
    for (const place of PLACES) {
      const where = `${s.name}, ${JSON.stringify(place)}`;
      const button = buttonPlace({ ...s, bars, place });
      assert.ok(boxOf(button).bottom <= top - 8 + 0.01, where);
      const usual = buttonPlace({ ...s, place });
      assert.deepEqual(button, { x: button.x, y: Math.min(usual.y, top - 8 - R) }, `${where}: moved no further than it must`);
      const size = listSize({ button, ...s });
      const list = listPlace({ button, ...s, bars, listWidth: size.width, listHeight: 900 });
      assert.ok(list.top + list.maxHeight <= top - 8 + 0.01, where);
    }
    assert.ok(boxOf(dragPlace({ x: 60, y: s.height, ...s, bars })).bottom <= top - 8 + 0.01, s.name);
  }
});

test('the toolbar shows its own controls whether connected or not, once they are of use', () => {
  const bar = ENTRIES.filter((e) => e.bar);
  const there = (s) => bar.filter((e) => !barLook(e, s).hidden).map((e) => e.id);
  assert.deepEqual(there({}), ['connect', 'mouse-toggle', 'mic-toggle']);
  assert.deepEqual(there({ clipboard: true, displays: true, files: true, sas: true, pcs: true }), bar.map((e) => e.id));
  assert.equal(barLook(ENTRIES.find((e) => e.id === 'display-quick'), { displays: true, displayFixed: true }).disabled, true);
});

test('Disconnect is never beside the menu button', () => {
  const at = (x, y, top) => disconnectSide({ button: { x, y }, width: 390, top });
  assert.equal(at(360, 782, 260), 'right', 'the list above it');
  assert.equal(at(360, 80, 110), 'left', 'the list below it');
  assert.equal(at(30, 80, 110), 'right', 'the button on the left');
  assert.equal(disconnectSide({ button: null, width: 1280, top: 8 }), 'right');
  // Sideways the list is beside the button, as high as its middle allows.
  for (const screen of SCREENS) {
    for (const x of [30, screen.width - 30]) {
      for (let y = 30; y <= screen.height - 30; y += 10) {
        const button = { x, y };
        const upright = screen.height > screen.width;
        const { width: listWidth } = listSize({ ...screen, button, upright });
        for (const listHeight of [110, 280, 480]) {
          const list = listPlace({ ...screen, button, upright, listWidth, listHeight });
          const side = disconnectSide({ button, width: screen.width, top: list.top });
          // Its middle, being 100 by 44 in a head line 56 high.
          const middle = { x: side === 'left' ? list.left + 58 : list.left + listWidth - 58, y: list.top + 28 };
          const clear = Math.max(Math.abs(middle.x - x) - 50 - BUTTON_PX / 2, Math.abs(middle.y - y) - 22 - BUTTON_PX / 2);
          assert.ok(clear >= BUTTON_PX / 2, `${JSON.stringify({ screen, button, listHeight })}: ${clear} px`);
        }
      }
    }
  }
});

test('an open list keeps its entries: one that no longer applies goes grey, a new one waits', () => {
  const paste = ENTRIES.find((e) => e.id === 'touch-paste');
  const gone = { ...LIVE, clipboard: false };
  assert.deepEqual(entryLook(paste, gone, { open: true, hidden: false }), { hidden: false, disabled: true });
  assert.deepEqual(entryLook(paste, gone, { open: false, hidden: false }), { hidden: true, disabled: false });
  assert.equal(entryLook(paste, LIVE, { open: true, hidden: true }).hidden, true);
  assert.deepEqual(entryLook(paste, LIVE, { open: false, hidden: true }), { hidden: false, disabled: false });
});

test('the page has these entries, in this order, the toolbar\'s own in the toolbar', () => {
  const html = readFileSync(new URL('../../index.html', import.meta.url), 'utf8');
  const ids = (from, to) => [...html.slice(html.indexOf(from), html.indexOf(to)).matchAll(/<(?:button|select) id="([\w-]+)"/g)].map((m) => m[1]);
  const inList = ids('<div id="menu"', '<div id="files"');
  assert.deepEqual(inList, ENTRIES.filter((e) => !e.bar).map((e) => e.id));
  // The list has buttons of its own for the last two, and the PCs are at the other end.
  const inBar = ids('<header id="bar"', '</header>').filter((id) => !['fullscreen', 'more-toggle', 'pc-quick'].includes(id));
  assert.deepEqual(inBar, ENTRIES.filter((e) => e.bar && e.id !== 'pc-quick').map((e) => e.id));
});
