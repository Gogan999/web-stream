// What the page's controls remember on this device (js/uistate.js).
import test from 'node:test';
import assert from 'node:assert/strict';
import { checkUi, loadUi, saveUi } from '../../js/uistate.js';

const DEFAULTS = { v: 1, button: { upright: null, sideways: null }, seen: { button: false, handle: false } };
const storage = (stored) => {
  const map = new Map(stored === undefined ? [] : [['ws-ui', stored]]);
  return { map, getItem: (k) => map.get(k) ?? null, setItem: (k, v) => { map.set(k, v); } };
};

test('what is saved comes back, under a key of its own', () => {
  const s = storage();
  const state = { v: 1, button: { upright: { side: 'left', y: 0.25 }, sideways: { side: 'right', y: 1 } }, seen: { button: true, handle: true } };
  saveUi(state, s);
  assert.deepEqual([...s.map.keys()], ['ws-ui']);
  assert.deepEqual(loadUi(s), state);
});

test('missing or damaged, it gives the defaults', () => {
  for (const stored of [undefined, '', '{', 'null', '7', '"text"', '[]', '{}', '{"button":null,"seen":null}', '{"button":"left","seen":3}']) {
    assert.deepEqual(loadUi(storage(stored)), DEFAULTS, String(stored));
  }
});

test('a bad field falls back by itself', () => {
  const good = { side: 'left', y: 0.5 };
  for (const bad of [null, 3, 'left', {}, { side: 'left' }, { side: 'top', y: 0.5 }, { side: 'left', y: '0.5' }, { side: 'left', y: -0.1 }, { side: 'left', y: 1.1 }, { side: 'left', y: null }, { side: 'left', y: NaN }]) {
    const got = checkUi({ v: 1, button: { upright: bad, sideways: good }, seen: { button: 'yes', handle: true } });
    assert.deepEqual(got, { v: 1, button: { upright: null, sideways: good }, seen: { button: false, handle: true } }, JSON.stringify(bad));
  }
  assert.deepEqual(checkUi({ button: { upright: { ...good, x: 4 } }, more: 1 }), { ...DEFAULTS, button: { upright: good, sideways: null } });
});

test('storage that throws gives the defaults, and saving to it does nothing', () => {
  const throws = () => { throw new Error('blocked'); };
  assert.deepEqual(loadUi({ getItem: throws }), DEFAULTS);
  assert.doesNotThrow(() => saveUi(DEFAULTS, { setItem: throws }));
});
