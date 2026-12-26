// The page (js/main.js) on a phone, switching from the menu button's list to a PC that is off.
import test from 'node:test';
import assert from 'node:assert/strict';
import { FakeResizeObserver } from '../lib/fake-dom.js';
import { HOME, openPage } from '../lib/fake-page.js';

const DEN = { id: 'den', origin: 'https://den.local:8443', token: 'token-1', name: 'DEN-PC' };
const PARKED = 'translate(1228px, 20px)';

// Connected to the page's own PC, with the list opened by a tap, and the switch under way.
async function switching() {
  const page = await openPage({ pcs: { [HOME]: { paired: true } }, touch: true, stored: { 'ws-hosts': [DEN], 'ws-host-last': 'local' } });
  await page.goLive();
  FakeResizeObserver.resized(page.$('stage'));
  // Where the button is on this stage.
  const press = (id, types, pointerType = 'touch') => {
    for (const type of types) page.$(id).fire(type, { pointerId: 7, pointerType, clientX: 1242, clientY: 493 });
  };
  press('menu-button', ['pointerdown', 'pointerup']);
  await page.click('menu-button');
  const { transform } = page.$('menu-button').style;
  await page.choose('pc-quick', 'den');
  assert.deepEqual([page.text('stage-title'), page.has('menu-open')], ['Connecting to DEN-PC…', true]);
  FakeResizeObserver.resized(page.$('stage'));
  assert.equal(page.$('menu-button').style.transform, transform, 'neither the list nor its button moves');
  const fail = async () => {
    page.socket.refuse();
    await page.settle();
    assert.equal(page.text('stage-title'), "Can't reach DEN-PC");
  };
  return { page, press, fail };
}

test('the list closes when the switch fails, and the focus goes to the button', async () => {
  const { page, fail } = await switching();
  // Where a browser leaves it once the menu of PCs is grey.
  page.document.activeElement = page.document.body;
  await fail();
  assert.equal(page.has('menu-open'), false);
  assert.equal(page.document.activeElement.id, 'menu-button');
  assert.equal(page.$('menu-button').style.transform, PARKED);
});

test('a press where the button was does not open the list again when it closes meanwhile', async () => {
  for (const pointer of ['touch', 'mouse']) {
    const { page, press, fail } = await switching();
    press('connect', ['pointerdown'], pointer);
    await fail();
    assert.equal(page.has('menu-open'), false, pointer);
    press('connect', ['pointerup'], pointer);
    await page.click('connect');
    assert.equal(page.has('menu-open'), false, pointer);
  }
});
