// How the page (js/main.js) opens when its own PC does not answer at once: it asks again by itself, for a
// while, unless the user does something else. Each test opens a page of its own.
import test from 'node:test';
import assert from 'node:assert/strict';
import { HOME, LINK, openPage } from '../lib/fake-page.js';

const DEN = 'https://den.local:8443';
const saved = [{ id: 'den', origin: DEN, token: 'token-1', name: 'DEN-PC' }];
const lastWasHome = { 'ws-host-last': 'local' };

// A page whose first question has just failed; `up(paired)` brings the PC back.
async function open(options = {}) {
  const page = await openPage({ pcs: {}, ...options });
  const said = [];
  const live = page.$('announce');
  Object.defineProperty(live, 'textContent', { get: () => live.childNodes.join(''), set: (text) => { said.push(text); live.replaceChildren(text); } });
  return Object.assign(page, {
    up: (paired) => { page.pcs[HOME] = { paired }; },
    asked: () => page.requests.filter((r) => r.path === '/api/session').length,
    heard: () => said.splice(0).filter(Boolean),
    form: () => !page.$('pair').hidden,
    show: async (visible) => {
      page.document.hidden = !visible;
      page.document.fire('visibilitychange');
      await page.settle();
    },
    // Holds the answers from now on; returns what lets them go.
    hold: () => {
      const { fetch } = page;
      let release;
      const gate = new Promise((r) => { release = r; });
      page.fetch = async (...args) => {
        const answer = fetch.apply(page, args);
        answer.catch(() => {});
        await gate;
        return answer;
      };
      return () => {
        page.fetch = fetch;
        release();
        return page.settle();
      };
    },
  });
}

test('a new device gets the pairing form although the first request failed', async () => {
  const page = await open();
  assert.equal(page.text('stage-title'), 'Checking the PC…');
  assert.equal(page.text('connect-big'), 'Cancel');
  assert.equal(page.form(), false);
  page.up(false);
  await page.clock.advance(999);
  assert.equal(page.asked(), 1);
  assert.equal(page.form(), false);
  await page.clock.advance(1);
  assert.equal(page.form(), true);
  assert.deepEqual(page.heard(), ["This browser isn't paired with pc.local:8443. Pair it with a code from the PC."]);
  await page.clock.advance(60_000);
  assert.equal(page.asked(), 2);
});

test('a PC that is off is asked four times in 7 s, then said to be unreachable, once', async () => {
  const page = await open();
  const times = [0];
  for (let ms = 1; ms <= 7000; ms++) {
    assert.equal(page.text('stage-title'), 'Checking the PC…', `${ms} ms`);
    await page.clock.advance(1);
    if (page.asked() > times.length) times.push(ms);
  }
  assert.deepEqual(times, [0, 1000, 3000, 7000]);
  assert.equal(page.text('stage-title'), "Can't reach pc.local:8443");
  assert.equal(page.text('connect-big'), 'Try again');
  assert.equal(page.text('status'), 'Host unreachable');
  assert.equal(page.heard().length, 1);
  await page.clock.advance(600_000);
  await page.show(false);
  await page.show(true);
  await page.clock.advance(600_000);
  assert.equal(page.asked(), 4, 'not for ever');
  // Asked by hand it answers.
  page.up(false);
  await page.click('connect-big');
  assert.equal(page.form(), true);
});

test('no request starts 8 s after the first, however long each takes to fail', async () => {
  // The first request is lost at once; the others take their time.
  for (const [takes, times, end] of [[3000, [0, 1000, 6000], 9000], [4999, [0, 1000, 7999], 12_998], [5000, [0, 1000], 6000]]) {
    const page = await open();
    const asked = [0];
    page.fetch = async () => {
      asked.push(page.clock.now);
      await new Promise((r) => { setTimeout(r, takes); });
      throw new TypeError('Failed to fetch');
    };
    await page.clock.advance(end - 1);
    assert.equal(page.text('stage-title'), 'Checking the PC…');
    await page.clock.advance(1);
    assert.equal(page.text('stage-title'), "Can't reach pc.local:8443");
    await page.clock.advance(60_000);
    assert.deepEqual(asked, times);
  }
});

test('a PC that stays silent for a whole request is not asked again', async () => {
  // The first request is lost at once; the second gets no answer until its time is up.
  const page = await open();
  page.fetch = async () => {
    page.requests.push({ path: '/api/session' });
    throw new DOMException('timed out', 'TimeoutError');
  };
  await page.clock.advance(1000);
  assert.equal(page.text('stage-title'), "Can't reach pc.local:8443");
  await page.clock.advance(60_000);
  assert.equal(page.asked(), 2);
});

test('a paired device connects by itself after a late answer, and not to another PC meanwhile', async () => {
  const page = await open({ stored: { 'ws-hosts': saved, ...lastWasHome } });
  assert.equal(page.text('stage-title'), 'Checking the PC…');
  assert.match(page.text('pc-list'), /DEN-PC/, 'the others can be picked');
  assert.match(page.text('pc-list'), /Checking…/);
  await page.clock.advance(1000);
  assert.equal(page.sockets.length, 0);
  page.up(true);
  await page.clock.advance(2000);
  assert.equal(page.sockets.length, 1);
  assert.equal(page.socket.url, 'wss://pc.local:8443/ws');
  assert.deepEqual(page.heard(), ['Connecting to pc.local:8443…']);
  await page.goLive();
  await page.clock.advance(60_000);
  assert.equal(page.asked(), 3);
  assert.equal(page.sockets.length, 1);
});

test('when its own PC stays silent the page connects to another one, as before', async () => {
  const page = await open({ stored: { 'ws-hosts': saved, ...lastWasHome } });
  await page.clock.advance(6999);
  assert.equal(page.sockets.length, 0);
  await page.clock.advance(1);
  assert.equal(page.socket.url, 'wss://den.local:8443/ws');
});

test('a page that goes on to another PC does not wait for its own', async () => {
  const page = await open({ stored: { 'ws-hosts': saved, 'ws-host-last': 'den' } });
  assert.equal(page.sockets.length, 1);
  assert.equal(page.socket.url, 'wss://den.local:8443/ws');
  await page.clock.advance(60_000);
  assert.equal(page.requests.filter((r) => r.origin === HOME).length, 1);
});

test('without connecting automatically a late answer leaves the page ready to connect', async () => {
  const page = await open({ stored: { 'ws-stream-settings': { autoconnect: false } } });
  page.up(true);
  await page.clock.advance(1000);
  assert.equal(page.text('stage-title'), 'Not connected');
  assert.equal(page.text('connect-big'), 'Connect');
  assert.equal(page.sockets.length, 0);
  await page.click('connect-big');
  assert.equal(page.sockets.length, 1);
});

test('a pairing link still pairs after a late answer', async () => {
  const page = await open({ url: `${HOME}/#pair=${LINK}` });
  assert.deepEqual(page.requests.map((r) => r.path), ['/api/session'], 'not yet');
  page.up(false);
  await page.clock.advance(1000);
  assert.deepEqual(page.requests.at(-1).body, { link: LINK, device_name: 'Chrome on Windows' });
  assert.equal(page.form(), false);
  assert.equal(page.sockets.length, 1);
  assert.equal(page.socket.url, 'wss://pc.local:8443/ws');
});

test('a pairing link is not passed over for another PC while the answer is late', async () => {
  const page = await open({ url: `${HOME}/#pair=${LINK}`, stored: { 'ws-hosts': saved, 'ws-host-last': 'den' } });
  assert.equal(page.sockets.length, 0);
  page.up(false);
  await page.clock.advance(1000);
  assert.equal(page.sockets.length, 1);
  assert.equal(page.socket.url, 'wss://pc.local:8443/ws');
});

// What a user can do meanwhile, and that it stands: between two tries, and with one on its way.
const ACTIONS = [
  { what: 'Cancel', act: (page) => page.click('connect-big'), stands: (page) => page.text('stage-title') === 'Not connected' && page.sockets.length === 0 },
  { what: 'Add a PC', act: (page) => page.click('pc-add'), stands: (page) => !page.$('add-pc').hidden && page.sockets.length === 0 },
  {
    what: 'another PC', act: (page) => page.$('pc-list').querySelector('.pc-connect').click(),
    stands: (page) => page.sockets.length === 1 && page.socket.url === 'wss://den.local:8443/ws' && /^Connecting to DEN-PC/.test(page.text('stage-title')),
  },
];
for (const { what, act, stands } of ACTIONS) {
  for (const paired of [true, false, null]) {
    for (const onItsWay of [false, true]) {
      const answer = paired === null ? 'none' : paired ? 'paired' : 'not paired';
      test(`${what} ends the asking (${onItsWay ? 'request on its way' : 'between two'}, answer: ${answer})`, async () => {
        const page = await open({ url: `${HOME}/#pair=${LINK}`, stored: { 'ws-hosts': saved, ...lastWasHome } });
        if (paired !== null) page.up(paired);
        const release = page.hold();
        if (onItsWay) await page.clock.advance(1000);
        const asked = page.asked();
        assert.equal(asked, onItsWay ? 2 : 1);
        await act(page);
        await page.settle();
        assert.equal(stands(page), true, 'at once');
        await release();
        await page.clock.advance(60_000);
        assert.equal(stands(page), true, 'later');
        assert.equal(page.requests.length, asked, 'no more requests');
        assert.equal(page.form(), false);
        // The list has what is known of this PC, or offers to try again.
        const list = page.text('pc-list');
        if (paired === null || !onItsWay) assert.match(list, /Not reachable\. Try again/);
        else assert.match(list, paired ? /pc\.local:8443pc\.local:8443/ : /Pair pc\.local/);
      });
    }
  }
}

test('Add a PC opened while a new device is still asking stays; its Cancel asks once more', async () => {
  const page = await open();
  page.up(false);
  const release = page.hold();
  await page.clock.advance(1000);
  await page.click('connect');
  assert.equal(page.$('add-pc').hidden, false);
  await release();
  await page.clock.advance(60_000);
  assert.equal(page.$('add-pc').hidden, false);
  assert.equal(page.asked(), 2);
  await page.click('add-cancel');
  assert.equal(page.asked(), 3);
  assert.equal(page.form(), true);
});

test('Cancel on a new device holds when the answer still comes', async () => {
  const page = await open();
  page.up(false);
  const release = page.hold();
  await page.clock.advance(1000);
  await page.click('connect-big');
  await release();
  assert.equal(page.text('stage-title'), 'Not connected');
  assert.equal(page.form(), false);
});

test('a hidden page stops asking, and asks once more when it is back', async () => {
  for (const comesBack of [true, false]) {
    const page = await open();
    await page.clock.advance(500);
    await page.show(false);
    await page.clock.advance(600_000);
    assert.equal(page.asked(), 1);
    if (comesBack) page.up(false);
    await page.show(true);
    assert.equal(page.asked(), 2, 'at once');
    assert.equal(page.form(), comesBack);
    if (!comesBack) assert.equal(page.text('stage-title'), "Can't reach pc.local:8443");
    await page.clock.advance(600_000);
    assert.equal(page.asked(), 2, 'once');
  }
});

test('a request that fails late and out of sight still leaves one more for when the page is back', async () => {
  const page = await open();
  const release = page.hold();
  await page.clock.advance(1000);
  await page.show(false);
  await page.clock.advance(10_000);
  await release();
  page.up(false);
  await page.show(true);
  assert.equal(page.asked(), 3);
  assert.equal(page.form(), true);
});

test('a page that goes out of sight with a request on its way waits after it', async () => {
  const page = await open();
  const release = page.hold();
  await page.clock.advance(1000);
  await page.show(false);
  await release();
  await page.clock.advance(600_000);
  assert.equal(page.asked(), 2);
  page.up(true);
  await page.show(true);
  assert.equal(page.asked(), 3);
  assert.equal(page.sockets.length, 1);
});
