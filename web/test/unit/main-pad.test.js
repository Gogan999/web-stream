// The page (js/main.js) as a trackpad only: which view a PC opens in, what is sent and what never is,
// and that no button stays down. Opens several pages, one after the other.
import test from 'node:test';
import assert from 'node:assert/strict';
import { hidUsage } from '../../js/keymap.js';
import { decode } from '../../js/protocol.js';
import { HOME, openPage } from '../lib/fake-page.js';

const DEN = 'https://den.local:8443';
const saved = [{ id: 'den', origin: DEN, token: 'token-1', name: 'DEN-PC' }];
const NEW = { paired: true, features: ['no-media'] };
const FINGER = { pointerType: 'touch', pointerId: 11, button: 0, clientX: 50, clientY: 700 };
const LEFT = 0;
const RIGHT = 2;
// About the picture, the sound and the microphone.
const MEDIA = /keyframe|video|audio|resolution|display|decoder|mic|cursor|stats/i;

const open = (options = {}) => openPage({ touch: true, pcs: { [HOME]: { ...NEW }, [DEN]: { ...NEW } }, ...options })
  .then((page) => Object.assign(page, {
    url: () => page.socket.url,
    views: () => page.saved('ws-host-views'),
    entries: () => page.$('menu').querySelectorAll('button, select').filter((b) => !b.hidden).map((b) => b.id),
    // Mouse buttons and keys, as '+Left' and '-Left'.
    took: () => page.takeInput().filter((m) => m.type !== 'release-all').map((m) => {
      const name = m.type === 'key' ? m.usage : { [LEFT]: 'Left', [RIGHT]: 'Right' }[m.button];
      return name === undefined ? m.type : `${m.down ? '+' : '-'}${name}`;
    }),
    key: (id, name) => page.$(id).querySelector(`[data-media="${name}"]`),
    row: (name) => page.$('pc-list').querySelectorAll('li').find((li) => li.textContent.includes(name)),
  }));
// A page whose own PC is already used as a trackpad.
async function openPad(options = {}) {
  const page = await open({ stored: { 'ws-host-last': 'local', 'ws-host-views': { local: 'pad' } }, ...options });
  await page.accept();
  return page;
}

test('a PC opens with its screen, and nothing of the trackpad is there', async () => {
  const page = await open();
  assert.equal(page.url(), 'wss://pc.local:8443/ws');
  await page.goLive();
  assert.equal(page.has('pad'), false);
  assert.deepEqual([page.$('pad').hidden, page.$('pad-hint').hidden], [true, true]);
  assert.equal(page.text('pad-toggle'), 'Trackpad only');
  assert.equal(page.views(), null);
  assert.ok(page.sent('listDisplays').length);
  assert.ok(page.entries().includes('mic-toggle'));
});

test('Trackpad only and Show screen connect again in the other view, which is remembered for that PC', async () => {
  const page = await open();
  await page.goLive();
  const before = page.peer;
  await page.click('menu-button');
  await page.click('pad-toggle');
  assert.equal(page.has('menu-open'), false);
  assert.equal(before.connectionState, 'closed', 'the old connection goes first');
  assert.equal(page.url(), 'wss://pc.local:8443/ws?media=none');
  assert.deepEqual(page.views(), { local: 'pad' });
  assert.equal(page.has('pad'), false, 'not before it is connected');
  assert.equal(page.text('stage-title').startsWith('Connecting'), true);
  await page.accept();
  assert.equal(page.has('pad'), true);
  assert.deepEqual([page.$('pad').hidden, page.$('pad-hint').hidden, page.$('stage-connect').hidden], [false, false, true]);
  assert.equal(page.text('pad-toggle'), 'Show screen');
  assert.deepEqual(page.entries(), ['connect', 'kbd-toggle', 'keys-toggle', 'touch-esc', 'pad-toggle', 'touch-fullscreen', 'touch-settings']);
  assert.equal(page.$('gesture-card').hidden, true, 'the pad says it itself');
  await page.click('menu-button');
  await page.click('pad-toggle');
  assert.equal(page.url(), 'wss://pc.local:8443/ws');
  assert.deepEqual(page.views(), {});
  await page.goLive();
  assert.equal(page.has('pad'), false);
  assert.equal(page.$('pad').hidden, true);
  assert.ok(page.entries().includes('mouse-toggle'));
});

test('nothing about picture, sound or microphone is sent, whatever the settings say and the PC offers', async () => {
  const page = await openPad({ stored: {
    'ws-host-last': 'local', 'ws-host-views': { local: 'pad' },
    'ws-stream-settings': { mic: true, matchHost: true, codec: 'h265', audioKbps: '128', mouseMode: 'absolute' },
  } });
  // What the watchdog, the overlay and the reports to the PC look at.
  let looked = 0;
  const { getStats } = page.peer;
  page.peer.getStats = (...args) => { looked++; return getStats.apply(page.peer, args); };
  for (const receiver of page.peer.transceivers.map((x) => x.receiver)) receiver.getStats = async () => { looked++; return new Map(); };
  await page.host({ type: 'displays', displays: [{ id: 0, name: 'Main', width: 2560, height: 1440, primary: true, x: 0, y: 0 }, { id: 1, name: 'Side', width: 1920, height: 1080, x: 2560, y: 0 }], active: 0, second: null });
  await page.host({ type: 'displayChanged', id: 0, config: { codec: 'h265', width: 2560, height: 1440, fps: 60, bitrateKbps: 30000 }, autoCodec: true });
  await page.choose('fps', '30');
  await page.choose('audio-kbps', '64');
  await page.click('mic-toggle');
  await page.click('mic-toggle');
  await page.hotkey('KeyM');
  await page.hotkey('KeyS');
  await page.clock.advance(20_000);
  const types = [...new Set(page.peer.channels.control.messages.map((m) => m.type))];
  assert.deepEqual(types.filter((type) => MEDIA.test(type)), []);
  assert.equal(page.mic, undefined, 'the microphone is not asked for');
  assert.equal(looked, 0, 'there are no figures to collect');
  assert.equal(page.$('stage-connect').hidden, true, 'no picture is waited for');
  assert.equal(page.sockets.length, 1, 'and nothing is thought to have stalled');
  assert.ok(!page.entries().includes('display-quick'));
  assert.equal(page.$('display').disabled, true, 'nor is a display offered in Settings');
  assert.deepEqual([page.$('autotune').disabled, page.$('stats-toggle').disabled], [true, true]);
});

test('touches are a trackpad whatever the mouse mode, which stays as it was, at the speed chosen', async () => {
  const stored = { 'ws-host-last': 'local', 'ws-host-views': { local: 'pad' }, 'ws-stream-settings': { mouseMode: 'absolute' } };
  const page = await openPad({ stored });
  const video = page.$('video');
  const drag = () => {
    const at = { pointerType: 'touch', pointerId: 5, button: 0 };
    page.takeInput();
    video.fire('pointerdown', { ...at, clientX: 100, clientY: 100 });
    video.fire('pointermove', { ...at, clientX: 150, clientY: 100 });
    video.fire('pointermove', { ...at, clientX: 200, clientY: 100 });
    video.fire('pointerup', { ...at, clientX: 200, clientY: 100 });
    // Relative, and how far in all.
    const moved = [...page.takeInput(), ...page.peer.channels['input-motion'].sent.splice(0).map(decode)].filter((m) => m.type.startsWith('mouse-'));
    assert.ok(moved.length && moved.every((m) => m.type === 'mouse-rel'), JSON.stringify(moved));
    return moved.reduce((sum, m) => sum + m.dx, 0);
  };
  assert.equal(page.$('pad-hint').hidden, false);
  const usual = drag();
  assert.ok(usual > 0 && usual <= 200, `${usual}`);
  assert.equal(page.$('pad-hint').hidden, true, 'told until the first touch');
  assert.equal(page.saved('ws-stream-settings').mouseMode, 'absolute');
  assert.equal(page.$('mouse-mode').value, 'absolute');
  // Chosen here, a mode is for the next picture.
  for (const mode of ['relative', 'absolute']) {
    await page.clock.advance(1000);
    await page.hotkey('KeyM');
    assert.equal(page.saved('ws-stream-settings').mouseMode, mode);
    assert.equal(drag(), usual);
  }
  assert.equal(page.$('pad-speed').value, '2');
  await page.choose('pad-speed', '4');
  assert.equal(page.saved('ws-stream-settings').padSpeed, 4);
  await page.clock.advance(1000);
  assert.equal(drag(), 2 * usual, 'at once, without connecting again');
});

test('the mouse buttons hold while pressed, and a finger that slides off still holds', async () => {
  const page = await openPad();
  page.took();
  const left = page.$('pad-left');
  left.fire('pointerdown', FINGER);
  assert.deepEqual(page.took(), ['+Left']);
  assert.equal(left.classList.contains('down'), true);
  page.document.body.fire('pointermove', { ...FINGER, clientX: 300, clientY: 100 });
  page.$('pad-right').fire('pointerdown', { ...FINGER, pointerId: 12 });
  assert.deepEqual(page.took(), ['+Right']);
  page.document.body.fire('pointerup', { ...FINGER, clientX: 300, clientY: 100 });
  assert.deepEqual(page.took(), ['-Left']);
  assert.equal(left.classList.contains('down'), false);
  page.document.body.fire('pointercancel', { ...FINGER, pointerId: 12 });
  assert.deepEqual(page.took(), ['-Right']);
  // The click that follows a finger is no second one; a screen reader's comes alone.
  left.fire('pointerdown', FINGER);
  left.fire('pointerup', FINGER);
  left.click();
  assert.deepEqual(page.took(), ['+Left', '-Left']);
  await page.clock.advance(1000);
  left.click();
  assert.deepEqual(page.took(), ['+Left', '-Left']);
  // Another button of a mouse.
  left.fire('pointerdown', { ...FINGER, pointerType: 'mouse', button: 2 });
  assert.deepEqual(page.took(), []);
});

test('a tap on the pad does not end a drag that Left holds', async () => {
  const page = await openPad();
  page.took();
  page.$('pad-left').fire('pointerdown', FINGER);
  const at = { pointerType: 'touch', pointerId: 5, button: 0, clientX: 100, clientY: 100 };
  page.$('video').fire('pointerdown', at);
  page.$('video').fire('pointerup', at);
  await page.clock.advance(1000);
  assert.deepEqual(page.took(), ['+Left']);
  page.document.body.fire('pointerup', FINGER);
  assert.deepEqual(page.took(), ['-Left']);
});

test('Left lets go with its own finger, also when another rested on the pad first', async () => {
  const page = await openPad();
  page.took();
  page.$('video').fire('pointerdown', { pointerType: 'touch', pointerId: 5, button: 0, clientX: 100, clientY: 100 });
  await page.clock.advance(600);
  assert.deepEqual(page.took(), ['+Left'], 'touch and hold');
  page.$('pad-left').fire('pointerdown', FINGER);
  assert.deepEqual(page.took(), [], 'still the one press');
  page.document.body.fire('pointerup', FINGER);
  assert.deepEqual(page.took(), ['-Left']);
});

const EXITS = {
  'opening the list': (page) => page.click('menu-button'),
  'opening Settings': (page) => page.click('more-toggle'),
  'the page going to the back': (page) => {
    page.document.hidden = true;
    page.document.fire('visibilitychange');
  },
  'a lost connection': async (page) => {
    page.peer.setState('disconnected');
    await page.clock.advance(5000);
    assert.equal(page.$('pad-left').disabled, true);
    assert.equal(page.has('pad'), true, 'the trackpad stays');
  },
  'disconnecting': (page) => page.click('connect'),
  'the other view': (page) => page.click('pad-toggle'),
};
for (const [exit, go] of Object.entries(EXITS)) {
  test(`${exit} lets go of every button`, async () => {
    const page = await openPad();
    page.$('pad-left').fire('pointerdown', FINGER);
    const { input } = page.peer.channels;
    page.takeInput();
    await go(page);
    assert.ok(input.sent.map(decode).some((m) => m.type === 'release-all'), 'the PC is told');
    assert.equal(page.$('pad-left').classList.contains('down'), false);
    input.sent.length = 0;
    page.document.body.fire('pointerup', FINGER);
    assert.equal(input.sent.length, 0, 'and hears no second release');
  });
}

test('after everything was let go, lifting a finger that still rests on a button presses nothing', async () => {
  const page = await openPad();
  const buttons = { left: page.$('pad-left'), right: page.$('pad-right'), play: page.key('pad', 'MediaPlayPause') };
  const ends = {
    blur: () => page.window.fire('blur'),
    // The buttons went from under it.
    gone: (button) => button.fire('lostpointercapture', FINGER),
  };
  for (const [name, button] of Object.entries(buttons)) {
    for (const [end, letGo] of Object.entries(ends)) {
      await page.clock.advance(1000);
      button.fire('pointerdown', FINGER);
      letGo(button);
      page.took();
      button.fire('pointerup', FINGER);
      button.click();
      assert.deepEqual(page.took(), [], `${name}, ${end}`);
    }
    // Pressed while it was grey, and lifted after.
    await page.clock.advance(1000);
    page.peer.setState('disconnected');
    await page.clock.advance(5000);
    assert.equal(button.disabled, true);
    button.fire('pointerdown', FINGER);
    page.peer.setState('connected');
    await page.settle();
    assert.equal(button.disabled, false);
    page.took();
    button.fire('pointerup', FINGER);
    button.click();
    assert.deepEqual(page.took(), [], `${name}, grey`);
    // The next tap is one again.
    await page.clock.advance(1000);
    button.fire('pointerdown', FINGER);
    button.fire('pointerup', FINGER);
    button.click();
    assert.equal(page.took().length, 2, name);
  }
});

test('the button glides to where it waits and back, as with a picture', async () => {
  const page = await openPad();
  const button = page.$('menu-button');
  const PARKED = 'translate(1228px, 20px)';
  assert.notEqual(button.style.transform, PARKED);
  assert.equal(button.classList.contains('glide'), true, 'connected');
  await page.click('menu-button');
  await page.click('menu-button');
  assert.equal(button.classList.contains('glide'), false);
  await page.click('connect');
  assert.equal(button.style.transform, PARKED);
  assert.equal(button.classList.contains('glide'), true, 'disconnected');
});

test('Settings tells this view\'s gestures, and greys what only a picture has', async () => {
  const page = await open({ stored: { 'ws-stream-settings': { mouseMode: 'absolute' } } });
  await page.goLive();
  const list = () => page.$('gesture-list').querySelectorAll('dt').map((el) => el.textContent);
  const grey = () => ['display2', 'mic', 'autotune', 'stats-toggle'].map((id) => page.$(id).disabled);
  const usual = [page.text('gesture-head'), ...list()];
  assert.ok(usual.includes('Pinch') && usual[0].includes('Direct'), usual.join());
  assert.deepEqual(grey(), [false, false, false, false]);
  await page.host({ type: 'secondDisplay', id: 1 });
  await page.click('pad-toggle');
  await page.accept();
  assert.equal(page.has('pad'), true);
  assert.equal(page.text('gesture-head'), 'Touch gestures (Trackpad)');
  assert.ok(list().includes('Touch and hold, then drag') && !list().includes('Pinch'), list().join());
  assert.deepEqual(grey(), [true, true, true, true]);
  assert.equal(page.$('display2').value, 'off');
  await page.choose('mouse-mode', 'absolute');
  assert.equal(page.text('gesture-head'), 'Touch gestures (Trackpad)');
  await page.click('pad-toggle');
  await page.goLive();
  assert.deepEqual([page.text('gesture-head'), ...list()], usual);
  assert.deepEqual(grey(), [false, false, false, false]);
});

test('a media key goes down and up once for each tap', async () => {
  const page = await openPad();
  page.took();
  const usage = (name) => hidUsage(name);
  for (const name of ['AudioVolumeDown', 'AudioVolumeMute', 'AudioVolumeUp', 'MediaTrackPrevious', 'MediaPlayPause', 'MediaTrackNext']) {
    const key = page.key('pad', name);
    key.fire('pointerdown', FINGER);
    await page.clock.advance(2000);
    assert.deepEqual(page.took(), [], 'held, it does not repeat');
    key.fire('pointerup', FINGER);
    key.click();
    assert.deepEqual(page.took(), [`+${usage(name)}`, `-${usage(name)}`], name);
    assert.ok(key.getAttribute('aria-label'));
  }
  const mute = page.key('pad', 'AudioVolumeMute');
  mute.fire('pointerdown', FINGER);
  page.document.body.fire('pointercancel', FINGER);
  mute.fire('pointerdown', FINGER);
  page.document.body.fire('pointerup', { ...FINGER, clientX: 200 });
  assert.deepEqual(page.took(), [], 'cancelled, and slid away');
  // The list opened under the finger.
  mute.fire('pointerdown', FINGER);
  await page.click('menu-button');
  page.document.body.fire('pointerup', FINGER);
  assert.deepEqual(page.took(), []);
  await page.click('menu-button');
  await page.clock.advance(1000);
  mute.click();
  assert.deepEqual(page.took(), [`+${usage('AudioVolumeMute')}`, `-${usage('AudioVolumeMute')}`], 'a screen reader');
});

test('a PC that is too old is said to be, before any answer, and Show screen instead opens it', async () => {
  const page = await open({ pcs: { [HOME]: { paired: true } }, stored: { 'ws-host-last': 'local', 'ws-host-views': { local: 'pad' } } });
  const { socket } = page;
  const peers = page.peer;
  socket.accept();
  await page.settle();
  socket.receive({ type: 'welcome', ice_servers: [] });
  socket.receive({ type: 'offer', sdp: 'v=0' });
  await page.settle();
  assert.equal(page.text('stage-title'), "This PC can't be used as a trackpad yet");
  assert.equal(page.text('stage-detail'), 'Update web-stream on that PC.');
  assert.equal(page.text('connect-big'), 'Show screen instead');
  assert.equal(page.$('pad-connect').hidden, true);
  assert.equal(page.peer, peers, 'no connection was made');
  assert.ok(!socket.sent.some((m) => m.type === 'answer'));
  await page.clock.advance(60_000);
  assert.equal(page.socket, socket, 'and it is not asked again');
  await page.click('connect-big');
  assert.equal(page.url(), 'wss://pc.local:8443/ws');
  assert.deepEqual(page.views(), {});
  await page.goLive();
  assert.equal(page.$('stage-connect').hidden, true);
});

test('connecting by itself, by hand and again after a drop keeps the view last used', async () => {
  const page = await openPad();
  assert.equal(page.url(), 'wss://pc.local:8443/ws?media=none');
  page.peer.setState('failed');
  await page.clock.advance(30_000);
  assert.ok(page.sockets.length > 1);
  assert.equal(page.url(), 'wss://pc.local:8443/ws?media=none');
  assert.equal(page.has('pad'), true);
  await page.accept();
  assert.equal(page.has('pad'), true);
  assert.equal(page.$('pad-left').disabled, false);
  await page.click('connect');
  assert.equal(page.has('pad'), false);
  assert.match(page.text('connect-big'), /^Connect/);
  assert.equal(page.text('pad-connect'), 'Show screen');
  await page.click('connect-big');
  assert.equal(page.url(), 'wss://pc.local:8443/ws?media=none');
  await page.accept();
  await page.click('connect');
  await page.click('pad-connect');
  assert.equal(page.url(), 'wss://pc.local:8443/ws');
  await page.goLive();
  await page.click('connect');
  assert.equal(page.text('pad-connect'), 'Use as trackpad');
  await page.click('pad-connect');
  assert.equal(page.url(), 'wss://pc.local:8443/ws?media=none');
});

test('each saved PC has its own view and a Trackpad button; forgetting it forgets the view', async () => {
  const page = await open({ stored: { 'ws-hosts': saved, 'ws-host-last': 'local', 'ws-stream-settings': { autoconnect: false } } });
  const pad = page.row('DEN-PC').querySelector('.pc-pad');
  assert.equal(pad.textContent, 'Trackpad');
  assert.equal(pad.getAttribute('aria-label'), 'Use DEN-PC as trackpad');
  pad.click();
  await page.settle();
  assert.equal(page.url(), 'wss://den.local:8443/ws?media=none');
  assert.deepEqual(page.views(), { den: 'pad' });
  await page.accept();
  await page.click('connect');
  // Tapping the PC itself.
  page.row('DEN-PC').querySelector('.pc-connect').click();
  await page.settle();
  assert.equal(page.url(), 'wss://den.local:8443/ws?media=none');
  await page.accept();
  await page.click('connect');
  page.row('pc.local').querySelector('.pc-connect').click();
  await page.settle();
  assert.equal(page.url(), 'wss://pc.local:8443/ws');
  await page.goLive();
  await page.click('connect');
  page.row('DEN-PC').querySelector('.pc-remove').click();
  await page.settle();
  assert.deepEqual(page.views(), {});
});

test('unpairing the page\'s own PC forgets its view', async () => {
  const page = await openPad();
  await page.click('unpair');
  assert.deepEqual(page.views(), {});
});

test('with a mouse a PC opens with its screen, however it was used last', async () => {
  const page = await open({ touch: false, stored: { 'ws-host-last': 'local', 'ws-host-views': { local: 'pad' } } });
  assert.equal(page.url(), 'wss://pc.local:8443/ws');
  assert.deepEqual(page.views(), { local: 'pad' });
  await page.goLive();
  await page.click('connect');
  assert.equal(page.$('pad-connect').hidden, true);
});
