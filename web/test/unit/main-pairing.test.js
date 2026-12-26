// The page (js/main.js) with nothing paired yet: pairing its own PC, adding another one, switching
// between them and forgetting them. One page, whose tests run in order.
import test from 'node:test';
import assert from 'node:assert/strict';
import { CODE, HOME, LINK, openPage } from '../lib/fake-page.js';

const DEN = 'https://den.local:8443';
const HOME_ID = '0123456789abcdef0123456789abcdef';
const DEN_ID = 'fedcba9876543210fedcba9876543210';
const page = await openPage({ pcs: { [HOME]: { paired: false } } });

const lastRequest = () => page.requests.at(-1);
const savedPcs = () => page.saved('ws-hosts');
const pairForm = () => !page.$('pair').hidden;
const addForm = () => !page.$('add-pc').hidden;
const submit = async (form) => {
  page.$(form).fire('submit');
  await page.settle();
};

test('an unpaired browser gets the pairing form and connects to nothing', () => {
  assert.equal(pairForm(), true);
  assert.equal(page.$('device-name').value, 'Chrome on Windows');
  assert.equal(page.text('stage-title'), "This browser isn't paired with pc.local:8443");
  assert.equal(page.sockets.length, 0);
});

test('a PC that does not answer is said to be the trouble, not the code', async () => {
  const pc = page.pcs[HOME];
  delete page.pcs[HOME];
  await page.click('pair-start');
  assert.match(page.text('pair-msg'), /^Can't reach the PC/);
  assert.equal(page.$('pair-msg').classList.contains('failed'), true);
  assert.equal(page.$('pair-code').disabled, true);
  page.pcs[HOME] = pc;
});

test('a code pairs this browser, after a second try if need be, and connects', async () => {
  await page.click('pair-start');
  assert.deepEqual(lastRequest().body, { device_name: 'Chrome on Windows' });
  assert.equal(page.text('pair-msg'), 'Enter the code shown on the host (valid 60 s).');
  assert.equal(page.document.activeElement.id, 'pair-code');
  page.$('pair-code').value = '000000';
  await submit('pair');
  assert.match(page.text('pair-msg'), /^Wrong code, 2 attempts left/);
  assert.equal(pairForm(), true);
  page.$('pair-code').value = ` ${CODE} `;
  await submit('pair');
  assert.deepEqual(lastRequest().body, { pairing_id: 'p1', code: CODE });
  assert.equal(pairForm(), false);
  assert.equal(page.sockets.length, 1);
  await page.goLive();
  assert.equal(page.$('stage-connect').hidden, true);
});

test('an unpair the PC never confirmed says it still trusts this browser', async () => {
  const pc = page.pcs[HOME];
  delete page.pcs[HOME];
  await page.click('unpair');
  assert.match(page.questions.at(-1), /^Unpair this browser\?/);
  assert.equal(page.peer.connectionState, 'closed');
  assert.match(page.text('status'), /^Couldn't reach pc\.local:8443: it still trusts this browser\./);
  assert.equal(page.text('announce'), page.text('status'));
  assert.equal(pairForm(), false);
  page.pcs[HOME] = pc;
  await page.click('unpair');
  assert.equal(pc.paired, false);
  assert.equal(pairForm(), true);
});

test('another PC is added by its address and a code, and gets the device token', async () => {
  await page.click('pair-other');
  assert.equal(addForm(), true);
  assert.equal(pairForm(), false);
  await page.type('add-address', 'not an address');
  await page.click('add-start');
  assert.match(page.text('add-msg'), /^That is not an address/);

  // Out of reach may also mean a certificate this device does not trust yet.
  await page.type('add-address', 'den.local');
  await page.click('add-start');
  assert.equal(page.$('add-trust').hidden, false);
  assert.equal(page.text('add-trust-host'), 'den.local:8443');
  assert.equal(page.$('add-trust-ca').href, `${DEN}/ca.crt`);

  page.pcs[DEN] = { paired: false, hostId: DEN_ID };
  await page.click('add-start');
  assert.equal(page.$('add-trust').hidden, true);
  assert.equal(page.text('add-msg'), 'Enter the code shown on den.local:8443 (valid 60 s).');
  page.$('add-code').value = CODE;
  await submit('add-pc');
  assert.equal(lastRequest().origin, DEN);
  assert.equal(lastRequest().body.want_token, true);
  assert.equal(addForm(), false);
  assert.equal(savedPcs().length, 1);
  assert.equal(savedPcs()[0].token, 'token-1');
  assert.equal(page.saved('ws-host-last'), savedPcs()[0].id);
  assert.equal(page.socket.url, 'wss://den.local:8443/ws');
  assert.deepEqual(page.socket.protocols, ['web-stream', 'web-stream.auth.token-1']);

  await page.goLive();
  await page.host({ type: 'capabilities', hostName: 'DEN-PC' });
  assert.equal(savedPcs()[0].name, 'DEN-PC');
  assert.equal(savedPcs()[0].hostId, DEN_ID);
  assert.equal(page.saved('ws-host-local-id'), null, "it is not this page's own PC");
});

test('a pairing link of this PC pairs it without a code', async () => {
  page.pcs[HOME].hostId = HOME_ID; // updated since the first connect, which found no id
  await page.click('pc-add');
  assert.equal(page.text('add-start'), 'Request code');
  await page.type('add-address', `${HOME}/#pair=${LINK}`);
  assert.equal(page.text('add-start'), 'Pair with link');
  await page.click('add-start');
  assert.deepEqual(lastRequest().body, { link: LINK, device_name: 'Chrome on Windows' });
  assert.equal(addForm(), false);
  assert.equal(page.socket.url, 'wss://pc.local:8443/ws');
  await page.goLive();
  assert.equal(page.saved('ws-host-local-id'), HOME_ID);
  assert.equal(savedPcs()[0].hostId, DEN_ID);
});

test('with two PCs the toolbar switches between them', async () => {
  const menu = page.$('pc-quick');
  assert.equal(menu.hidden, false);
  assert.deepEqual(menu.options.map((o) => o.textContent), ['pc.local:8443', 'DEN-PC']);
  assert.equal(menu.value, 'local');
  const old = page.peer;
  // Before the next socket opens, or the host would have both connections at once and send the old
  // one, on a phone's data, what the new one asks for.
  const sockets = page.sockets.length;
  let closedAt = null;
  const close = old.close.bind(old);
  old.close = () => { closedAt ??= page.sockets.length; close(); };
  await page.choose('pc-quick', savedPcs()[0].id);
  assert.equal(old.connectionState, 'closed');
  assert.equal(closedAt, sockets);
  assert.equal(page.sockets.length, sockets + 1);
  assert.equal(page.socket.url, 'wss://den.local:8443/ws');
  assert.equal(page.text('stage-title'), 'Connecting to DEN-PC…');
});

test('a PC that forgot this browser asks for a new code instead of failing again', async () => {
  page.pcs[DEN].paired = false;
  page.socket.refuse();
  await page.settle();
  assert.equal(lastRequest().token, 'Bearer token-1');
  assert.equal(savedPcs()[0].token, null);
  assert.equal(addForm(), true);
  assert.equal(page.$('add-address').value, 'den.local:8443');
  assert.equal(page.text('add-msg'), 'DEN-PC no longer knows this device. Pair it again.');
  await page.click('add-start');
  page.$('add-code').value = CODE;
  await submit('add-pc');
  assert.equal(savedPcs().length, 1);
  assert.equal(savedPcs()[0].token, 'token-1');
  assert.equal(savedPcs()[0].hostId, DEN_ID, 'kept without a new welcome');
  await page.goLive();
});

test('a forgotten PC leaves the list even when it cannot be told', async () => {
  const forget = () => page.$('pc-list').querySelector('.pc-remove');
  delete page.pcs[DEN];
  page.answer = false;
  forget().click();
  await page.settle();
  assert.equal(savedPcs().length, 1);
  page.answer = true;
  forget().click();
  await page.settle();
  assert.match(page.questions.at(-1), /^Forget DEN-PC\?/);
  assert.equal(lastRequest().path, '/api/unpair');
  assert.equal(lastRequest().token, 'Bearer token-1');
  assert.equal(page.peer.connectionState, 'closed');
  assert.deepEqual(savedPcs(), []);
  assert.equal(forget(), null, 'this PC is not one to forget here');
  assert.match(page.text('status'), /^Removed DEN-PC from this device, but couldn't reach it/);
  assert.equal(page.$('pc-quick').hidden, true);
});
