// The page (js/main.js) as a paired desktop browser: what it asks the host for, and what it shows
// for what the host says. One page, whose tests run in order, each from a live stream.
import test from 'node:test';
import assert from 'node:assert/strict';
import { makeChunk } from '../../js/files.js';
import { hidUsage } from '../../js/keymap.js';
import { DISPLAYS, HOME, HOST_CONFIG, openPage } from '../lib/fake-page.js';
import { FakePeer, offerSdp } from '../lib/fake-rtc.js';

const page = await openPage({ url: `${HOME}/?diag` });

const config = () => page.last('setVideoConfig')?.config;
const size = () => `${config().width}x${config().height}@${config().fps}`;
const settings = () => page.saved('ws-stream-settings');
// What a screen reader is told, once it is not emptied again.
const said = [];
const live = page.$('announce');
Object.defineProperty(live, 'textContent', { get: () => live.childNodes.join(''), set: (text) => { said.push(text); live.replaceChildren(text); } });
const heard = () => said.splice(0).filter(Boolean);
// The message line over the picture; null while it is not there.
const line = () => (page.$('message-line').hidden ? null : page.text('message-line'));
const focusedSection = () => page.document.activeElement.dataset.jump;

test('a paired page connects by itself and asks for the stream its settings describe', async () => {
  assert.equal(page.socket.url, 'wss://pc.local:8443/ws');
  assert.equal(page.socket.protocols, undefined, 'its cookie is enough');
  assert.equal(page.$('pair').hidden, true);
  assert.equal(page.text('stage-title'), 'Connecting to pc.local:8443…');
  assert.equal(page.text('connect'), 'Disconnect');

  await page.accept();
  assert.deepEqual(page.socket.sent.map((m) => m.type), ['answer', 'handoff']);
  assert.equal(page.text('status'), 'Connected');
  assert.equal(page.text('stage-title'), 'Connected. Waiting for the picture…');
  assert.equal(page.wakeLocks.at(-1).held, true);
  assert.equal(page.sent('listDisplays').length, 1);
  assert.deepEqual(page.last('setAudioConfig'), { type: 'setAudioConfig', bitrateKbps: null, frameMs: null });
  assert.deepEqual(page.last('setMicEnabled'), { type: 'setMicEnabled', enabled: false });
  assert.deepEqual(page.last('setCursorPositions'), { type: 'setCursorPositions', enabled: true });
  assert.deepEqual(page.last('decoders'), {
    type: 'decoders',
    decoders: [{ codec: 'h264', smooth: true, powerEfficient: false }, { codec: 'h265', smooth: true, powerEfficient: true }],
    auto: true,
  });

  await page.picture();
  assert.equal(page.$('stage-connect').hidden, true);
  assert.equal(page.text('announce'), 'Connected to pc.local:8443');

  await page.host({ type: 'displays', displays: DISPLAYS, active: 0, second: null });
  assert.deepEqual(page.$('display').options.map((o) => o.textContent), ['1: Main 2560x1440@144 (primary)', '2: Side 1920x1080']);
  assert.equal(page.$('display-quick').hidden, false);
  assert.equal(config(), undefined, 'not before the host has said what it streams');
  await page.host({
    type: 'displayChanged', id: 0, autoCodec: true,
    config: { codec: 'h265', width: 2560, height: 1440, fps: 60, bitrateKbps: 30000 },
  });
  assert.deepEqual(config(), {
    codec: 'h265', width: 1920, height: 1080, fps: 60, bitrateKbps: 20000, quality: 'balanced',
    keyframeScale: 2, recoverDrops: true, minScalePercent: 0,
  });
  assert.equal(page.$('codec').options[0].textContent, 'Auto (H.265 (HEVC), picked for this browser)');
});

test('a changed setting is sent and saved', async () => {
  await page.choose('fps', '120');
  assert.equal(size(), '1920x1080@120');
  assert.equal(settings().fps, 120);
  assert.deepEqual(page.$('codec').options.map((o) => o.value), ['auto', 'h264', 'h265'], 'only what this browser plays');
  await page.choose('codec', 'h264');
  assert.equal(config().codec, 'h264');
  assert.equal(page.last('decoders').auto, false);
  await page.choose('recover-drops', false);
  assert.equal(config().recoverDrops, false);
  await page.choose('priority', 'source');
  assert.equal(size(), '2560x1440@60', 'Source brings its own size and rate');
  assert.equal(config().quality, 'source');
  assert.equal(config().minScalePercent, 100);
  await page.choose('fps', '90');
  await page.choose('priority', 'smooth');
  assert.equal(size(), '1920x1080@90', 'what Source replaced is back, what was chosen since stays');
  assert.equal(config().minScalePercent, 0);
  assert.equal(page.$('min-scale').value, '0');
  await page.choose('priority', 'source');
  await page.choose('audio-kbps', '128');
  await page.choose('audio-frame', '10');
  assert.deepEqual(page.last('setAudioConfig'), { type: 'setAudioConfig', bitrateKbps: 128, frameMs: 10 });
  await page.choose('autoconnect', false);
  assert.equal(settings().autoconnect, false);
});

test('reset puts every setting back, once confirmed', async () => {
  page.answer = false;
  await page.click('reset-settings');
  assert.equal(settings().priority, 'source');
  page.answer = true;
  await page.click('reset-settings');
  assert.equal(size(), '1920x1080@60');
  assert.equal(config().codec, 'h265', 'Auto keeps what the host streams');
  assert.equal(config().recoverDrops, true);
  assert.equal(settings().autoconnect, true);
  assert.deepEqual(page.last('setAudioConfig'), { type: 'setAudioConfig', bitrateKbps: null, frameMs: null });
  assert.equal(page.$('fps').value, '60');
});

test('matching the host resolution holds the video settings back until the host answers', async () => {
  await page.choose('match-host', true);
  assert.deepEqual(page.last('setHostResolution'), { type: 'setHostResolution', width: 1920, height: 1080 });
  await page.choose('fps', '90');
  assert.equal(config().fps, 60, 'waits');
  await page.host({ type: 'displays', displays: DISPLAYS, active: 0, second: null });
  assert.equal(config().fps, 90);
  await page.choose('match-host', false);
  assert.equal(page.sent('restoreHostResolution').length, 1);

  // A host that does not allow it answers with an error only.
  await page.choose('match-host', true);
  await page.choose('fps', '60');
  assert.equal(config().fps, 90);
  await page.host({ type: 'error', message: 'resolution changes are off' });
  assert.equal(page.text('status'), 'Host: resolution changes are off');
  assert.equal(config().fps, 60);
  await page.choose('match-host', false);
});

test('shortcuts switch displays, mouse mode and stats, and send Esc', async () => {
  await page.hotkey('Digit2');
  assert.deepEqual(page.last('selectDisplay'), { type: 'selectDisplay', id: 1 });
  assert.equal(page.$('display-quick').value, '1');
  await page.host({ type: 'displayChanged', id: 0 });
  assert.equal(page.$('display').value, '0');

  assert.equal(page.text('mouse-label'), 'Game');
  await page.hotkey('KeyM');
  assert.equal(page.text('mouse-label'), 'Desktop');
  assert.equal(page.last('setCursorPositions').enabled, false);
  assert.equal(settings().mouseMode, 'absolute');
  await page.hotkey('KeyM');
  assert.equal(page.last('setCursorPositions').enabled, true);

  await page.hotkey('KeyL');
  assert.equal(page.$('stats-level').value, 'detailed');
  assert.equal(page.$('stats').hidden, false);
  await page.hotkey('KeyS');
  assert.equal(page.$('stats').hidden, true);
  await page.choose('stats-level', 'essential');

  page.takeInput();
  await page.hotkey('KeyE');
  const usage = hidUsage('Escape');
  assert.deepEqual(page.takeInput(), [{ type: 'key', usage, down: true }, { type: 'key', usage, down: false }]);
});

test('an open settings panel takes the keyboard from the host until Esc', async () => {
  page.takeInput();
  await page.hotkey('KeyO');
  assert.deepEqual(page.takeInput(), [{ type: 'release-all' }], 'a key held as it opens is not seen coming up');
  assert.equal(page.has('more-open'), true);
  assert.equal(focusedSection(), 'set-display');
  page.window.fire('keydown', { code: 'KeyA', key: 'a' });
  page.window.fire('keyup', { code: 'KeyA', key: 'a' });
  assert.deepEqual(page.takeInput(), []);
  // Tab goes round inside the panel.
  page.$('reset-settings').focus();
  page.$('reset-settings').fire('keydown', { key: 'Tab' });
  assert.equal(focusedSection(), 'set-display');
  page.document.activeElement.fire('keydown', { key: 'Tab', shiftKey: true });
  assert.equal(page.document.activeElement.id, 'reset-settings');
  const esc = page.document.activeElement.fire('keydown', { key: 'Escape' });
  assert.equal(esc.defaultPrevented, true);
  assert.equal(page.has('more-open'), false);
  assert.equal(page.document.activeElement.id, 'stage');
});

test('fullscreen has the settings and shows their button near the top edge', async () => {
  await page.click('fullscreen');
  assert.equal(page.text('fullscreen'), 'Exit fullscreen');
  for (const panel of ['more', 'files']) assert.equal(page.$('stage').contains(page.$(panel)), true, `only the stage shows: ${panel}`);
  page.$('stage').fire('pointermove', { pointerType: 'mouse', clientY: 300 });
  assert.equal(page.$('fs-settings').hidden, true);
  page.$('stage').fire('pointermove', { pointerType: 'mouse', clientY: 10 });
  assert.equal(page.$('fs-settings').hidden, false);
  await page.clock.advance(2500);
  assert.equal(page.$('fs-settings').hidden, true);
  await page.click('fullscreen');
  assert.equal(page.text('fullscreen'), 'Fullscreen');
});

test('the toolbar shows a message for 8 s, then the connection again', async () => {
  heard();
  await page.host({ type: 'error', message: 'one' });
  assert.equal(page.text('status'), 'Host: one');
  assert.equal(page.$('status').dataset.state, 'connected');
  assert.equal(page.$('status').dataset.echo, undefined);
  await page.clock.advance(7999);
  assert.equal(page.text('status'), 'Host: one');
  await page.clock.advance(1);
  assert.equal(page.text('status'), 'Connected');
  assert.equal(page.$('status').dataset.echo, '');

  // A newer one takes over, with a time of its own.
  await page.host({ type: 'error', message: 'two' });
  await page.clock.advance(6000);
  await page.host({ type: 'error', message: 'three' });
  assert.equal(page.text('status'), 'Host: three');
  await page.clock.advance(7999);
  assert.equal(page.text('status'), 'Host: three');
  await page.clock.advance(1);
  assert.equal(page.text('status'), 'Connected');

  // Trouble with the connection does not wait for a message, and "Connected" does.
  await page.host({ type: 'error', message: 'four' });
  page.peer.setState('disconnected');
  assert.equal(page.text('status'), 'Connection interrupted…');
  await page.host({ type: 'error', message: 'five' });
  page.peer.setState('connected');
  await page.settle();
  assert.equal(page.text('status'), 'Host: five');
  await page.clock.advance(8000);
  assert.equal(page.text('status'), 'Connected');
  await page.host({ type: 'clipboardSet', ok: false });
  assert.equal(page.text('status'), 'The host could not set its clipboard');
  assert.equal(page.$('message-line').hidden, true, 'the toolbar has them all');
  assert.deepEqual(heard(), [], 'nothing on the toolbar is read out');
});

test('without a toolbar a message is on the line for 5 s, and read out once', async () => {
  await page.click('fullscreen');
  heard();
  await page.host({ type: 'error', message: 'one' });
  assert.equal(line(), 'Host: one');
  await page.clock.advance(4999);
  assert.equal(line(), 'Host: one');
  await page.clock.advance(1);
  assert.equal(line(), null);
  assert.deepEqual(heard(), ['Host: one']);
  // The same again is news again; twice at once is not.
  await page.host({ type: 'error', message: 'one' });
  await page.host({ type: 'error', message: 'one' });
  assert.deepEqual(heard(), ['Host: one']);
  await page.clock.advance(3000);
  await page.host({ type: 'error', message: 'two' });
  assert.equal(line(), 'Host: two');
  await page.clock.advance(4999);
  assert.equal(line(), 'Host: two');
  await page.clock.advance(1);
  assert.equal(line(), null);
  assert.deepEqual(heard(), ['Host: two']);

  // A long one has longer, also longer than the toolbar gives it.
  const long = 'x'.repeat(300);
  await page.host({ type: 'error', message: long });
  await page.clock.advance(11_999);
  assert.equal(line(), `Host: ${long}`);
  assert.equal(page.text('status'), 'Connected');
  await page.clock.advance(1);
  assert.equal(line(), null);

  // It goes over to the toolbar, and back, with the rest of its time.
  await page.host({ type: 'error', message: 'three' });
  await page.click('fullscreen');
  assert.equal(line(), null);
  assert.equal(page.text('status'), 'Host: three');
  await page.click('fullscreen');
  assert.equal(line(), 'Host: three');
  await page.clock.advance(5000);
  assert.equal(line(), null);
  await page.click('fullscreen');
  assert.equal(page.text('status'), 'Host: three');
  await page.clock.advance(3000);
  assert.equal(page.text('status'), 'Connected');
});

test('without a toolbar the stage says what is said while it is up, and the line the rest of its time', async () => {
  await page.click('fullscreen');
  page.peer.setState('disconnected');
  await page.clock.advance(2000);
  heard();
  await page.host({ type: 'error', message: 'busy' });
  assert.equal(page.$('stage-connect').hidden, false);
  assert.equal(page.text('stage-raw'), 'Host: busy');
  assert.equal(line(), null, 'not over the stage\'s own words');
  assert.deepEqual(heard(), ['Host: busy']);
  await page.clock.advance(1000);
  page.peer.setState('connected');
  await page.settle();
  assert.equal(line(), 'Host: busy');
  await page.clock.advance(4000);
  assert.equal(line(), null);

  // And from one state of the stage to the next.
  const interrupt = async () => {
    page.peer.setState('disconnected');
    await page.clock.advance(2000);
  };
  await interrupt();
  await page.host({ type: 'error', message: 'still' });
  page.peer.setState('failed');
  await page.settle();
  assert.match(page.text('stage-title'), /^Connection lost/);
  assert.equal(page.text('stage-raw'), 'Host: still');
  await page.goLive();
  assert.equal(line(), 'Host: still');
  await page.clock.advance(5000);
  await interrupt();
  assert.equal(page.$('stage-raw').hidden, true, 'its time is over');
  page.peer.setState('connected');
  await page.settle();
  await page.click('fullscreen');
});

test('without a toolbar the line says that the route is a poor one, once for each connection', async () => {
  const stats = new Map([
    ['p', { id: 'p', type: 'candidate-pair', nominated: true, state: 'succeeded', localCandidateId: 'l' }],
    ['l', { id: 'l', type: 'local-candidate', candidateType: 'relay', relayProtocol: 'tcp', protocol: 'tcp' }],
  ]);
  const relayed = async () => {
    page.peer.stats = stats;
    page.peer.setState('disconnected');
    page.peer.setState('connected');
    await page.settle();
  };
  await relayed();
  assert.equal(page.text('status'), 'Connected (TCP fallback, degraded)');
  assert.equal(line(), null);
  await page.click('fullscreen');
  heard();
  await relayed();
  assert.equal(line(), 'Connected (TCP fallback, degraded)');
  await page.clock.advance(5000);
  assert.equal(line(), null);
  await relayed();
  assert.equal(line(), null, 'not after every short drop');
  assert.deepEqual(heard(), ['Connected (TCP fallback, degraded)']);

  // With a new connection it is read out in one with "Connected to", whichever comes first.
  for (const pictureFirst of [false, true]) {
    await page.click('connect');
    page.$('video').videoWidth = 0;
    page.$('video').fire('emptied');
    await page.click('connect');
    heard();
    if (pictureFirst) await page.picture();
    const { getStats } = FakePeer.prototype;
    FakePeer.prototype.getStats = async () => stats;
    await page.accept();
    if (!pictureFirst) {
      assert.deepEqual(heard(), [], 'not without the picture');
      await page.picture();
    }
    FakePeer.prototype.getStats = getStats;
    assert.equal(line(), 'Connected (TCP fallback, degraded)');
    assert.deepEqual(heard(), ['Connected to pc.local:8443. Connected (TCP fallback, degraded)']);
    await page.host({ type: 'displays', displays: DISPLAYS, active: 0, second: null });
    await page.host({ type: 'displayChanged', id: 0, config: HOST_CONFIG, autoCodec: true });
  }
  page.peer.stats = new Map();
  await page.click('fullscreen');
  page.peer.setState('disconnected');
  page.peer.setState('connected');
  await page.settle();
  await page.clock.advance(8000);
  assert.equal(page.text('status'), 'Connected');
});

test('the browser taking the mouse back is explained once; the shortcut needs no words', async () => {
  const capture = async () => {
    page.$('video').fire('mousedown', { button: 0 });
    await page.settle();
    assert.ok(page.document.pointerLockElement === page.$('video'));
  };
  await capture();
  await page.hotkey('KeyQ');
  assert.equal(page.document.pointerLockElement, null);
  assert.doesNotMatch(page.text('status'), /Esc frees/);
  await capture();
  page.document.exitPointerLock();
  assert.match(page.text('status'), /^Esc frees the mouse/);
});

// Half-second steps of a healthy 1080p60 stream at 20 Mb/s.
let step = 0;
const healthy = async (steps) => {
  for (let i = 0; i < steps; i++) {
    step++;
    page.peer.stats = new Map([
      ['v', {
        type: 'inbound-rtp', kind: 'video', frameWidth: 1920, frameHeight: 1080, framesReceived: step * 30, framesDecoded: step * 30,
        bytesReceived: step * 1_250_000, packetsReceived: step * 1000,
      }],
      ['p', { type: 'candidate-pair', nominated: true, state: 'succeeded', currentRoundTripTime: 0.004 }],
    ]);
    await page.clock.advance(500);
  }
};

test('the stats overlay shows the stream and what is wrong with it; the host hears once a second', async () => {
  await page.click('stats-toggle');
  assert.equal(page.text('stats'), 'waiting for stream…');
  const before = page.sent('clientStats').length;
  await healthy(8);
  const [worst] = page.$('stats').children;
  assert.equal(worst.textContent, '! Reduced resolution 1920x1080 (asked 2560x1440): host scaled down for the network\n');
  assert.equal(worst.className, 'warn');
  assert.match(page.text('stats'), /1920x1080 {2}fps 60 \/ 60 {2}bitrate 20\.0 Mb\/s/);
  assert.match(page.text('stats'), /rtt 4 ms {2}direct UDP/);
  assert.equal(page.sent('clientStats').length - before, 4);
  assert.deepEqual(page.last('clientStats'), { type: 'clientStats', fps: 60, decodeMs: 0, dropped: 0, freezes: 0, hidden: false });
  await page.click('stats-toggle');
  assert.equal(page.$('stats').hidden, true);
});

test('the overlay and the host get the main monitor\'s figures, wherever the idle track is listed', async () => {
  const [main, second] = page.peer.transceivers.filter((t) => t.receiver.track.kind === 'video');
  const byTrack = (t) => ({ trackIdentifier: t.receiver.track.id });
  const byMid = (t) => ({ mid: t.mid });
  for (const [names, mainFirst] of [[byTrack, true], [byTrack, false], [byMid, true], [byMid, false]]) {
    const which = `${names.name}, main first: ${mainFirst}`;
    await page.click('stats-toggle');
    let decoded = 0;
    for (let i = 0; i < 8; i++) {
      decoded += 30;
      const both = [
        ['v', { type: 'inbound-rtp', kind: 'video', ...names(main), frameWidth: 1920, frameHeight: 1080, framesReceived: decoded, framesDecoded: decoded }],
        ['w', { type: 'inbound-rtp', kind: 'video', ...names(second), framesReceived: 0, framesDecoded: 0 }],
      ];
      page.peer.stats = new Map(mainFirst ? both : both.reverse());
      await page.clock.advance(500);
    }
    assert.match(page.text('stats'), /1920x1080 {2}fps 60 /, which);
    assert.equal(page.last('clientStats').fps, 60, which);
    await page.click('stats-toggle');
  }
  assert.equal(page.sent('requestKeyframe').length, 0);
});

test('a stream that arrives but stops decoding gets a keyframe asked for', async () => {
  await healthy(2);
  assert.equal(page.sent('requestKeyframe').length, 0);
  const video = page.peer.stats.get('v');
  const stall = async () => {
    video.framesReceived += 15;
    video.bytesReceived += 600_000;
    await page.clock.advance(250);
  };
  page.document.hidden = true;
  for (let i = 0; i < 8; i++) await stall();
  assert.equal(page.sent('requestKeyframe').length, 0, 'a hidden tab is not judged');
  page.document.hidden = false;
  for (let i = 0; i < 8; i++) await stall();
  assert.equal(page.sent('requestKeyframe').length, 1);
});

test('the diagnostics log can be saved', async () => {
  await page.host({ type: 'videoStats', fps: 60, encodeMs: 2 });
  await page.host({ type: 'bottleneck', limiter: 'none' });
  assert.equal(page.$('diag-save').hidden, false);
  await page.click('diag-save');
  assert.match(page.document.downloads.at(-1).name, /^ws-diag-browser-\d+\.log$/);
});

test('the second monitor shows beside the first when the host says so', async () => {
  assert.equal(page.$('display2').options.length, 3);
  await page.choose('display2', '1');
  assert.deepEqual(page.last('selectSecondDisplay'), { type: 'selectSecondDisplay', id: 1 });
  assert.equal(page.has('dual'), false);
  await page.host({ type: 'secondDisplay', id: 1 });
  assert.equal(page.has('dual'), true);
  assert.equal(page.$('video2').hidden, false);
  await page.choose('display2', 'off');
  assert.deepEqual(page.last('selectSecondDisplay'), { type: 'selectSecondDisplay', id: null });
  await page.host({ type: 'secondDisplay', id: null });
  assert.equal(page.has('dual'), false);
});

test('pop out moves the second monitor to its own window, and closing that brings it back', async () => {
  page.window.popupsBlocked = true;
  const asked = page.sent('selectSecondDisplay').length;
  await page.click('popout');
  assert.match(page.text('status'), /blocked the pop-up/);
  assert.equal(page.sent('selectSecondDisplay').length, asked);

  page.window.popupsBlocked = false;
  const stream = page.$('video2').srcObject;
  assert.notEqual(stream, null);
  await page.click('popout');
  const popup = page.window.popups.at(-1);
  assert.ok(popup.document.documentElement.querySelector('video').srcObject === stream);
  assert.equal(page.text('popout'), 'Pop in');
  assert.deepEqual(page.last('selectSecondDisplay'), { type: 'selectSecondDisplay', id: 1 });
  await page.host({ type: 'secondDisplay', id: 1 });
  assert.equal(page.has('dual'), false, 'not in the page as well');
  await page.hotkey('KeyM', popup);
  assert.equal(page.text('mouse-label'), 'Desktop', 'its keys are the page shortcuts too');
  await page.hotkey('KeyM', popup);
  const video = popup.document.documentElement.querySelector('video');
  video.fire('mousedown', { button: 0 });
  await page.settle();
  assert.ok(popup.document.pointerLockElement === video, 'a click captures the mouse there, not in the page');
  popup.document.exitPointerLock();

  popup.close();
  await page.settle();
  assert.equal(page.text('popout'), 'Pop out');
  assert.equal(page.has('dual'), true);
  assert.ok(page.$('video2').srcObject === stream);
  await page.host({ type: 'secondDisplay', id: null });
});

test('a second monitor the host refuses takes its window with it', async () => {
  await page.click('popout');
  const popup = page.window.popups.at(-1);
  assert.equal(popup.closed, false);
  await page.host({ type: 'error', message: 'could not stream the second monitor' });
  assert.equal(popup.closed, true);
  assert.equal(page.$('display2').value, 'off');
  assert.equal(page.text('status'), 'Host: could not stream the second monitor');
});

test('what the host can do decides what is offered', async () => {
  assert.equal(page.$('sas').hidden, true);
  assert.equal(page.$('clipboard').hidden, true);
  await page.host({ type: 'capabilities', clipboard: true, sas: true, hostName: 'DEN-PC', version: '1.2.3' });
  assert.equal(page.document.title, 'DEN-PC - web-stream');
  assert.equal(page.text('version'), 'Host version 1.2.3');
  assert.equal(page.saved('ws-host-local-name'), 'DEN-PC');
  await page.click('sas');
  assert.equal(page.sent('secureAttention').length, 1);

  await page.host({ type: 'clipboard', text: 'from the PC' });
  assert.equal(page.clipboard, 'from the PC');
  page.clipboard = 'from here';
  await page.click('clipboard');
  assert.deepEqual(page.last('setClipboard'), { type: 'setClipboard', text: 'from here' });
  await page.host({ type: 'clipboardSet', ok: true });
  assert.equal(page.text('status'), 'Sent the clipboard to the host');
});

test('the host is updated only when it allows it and the user agrees', async () => {
  assert.equal(page.$('update-host').disabled, true);
  await page.host({ type: 'remoteUpdate', enabled: true });
  page.answer = false;
  await page.click('update-host');
  assert.equal(page.sent('updateHost').length, 0);
  page.answer = true;
  await page.click('update-host');
  assert.equal(page.sent('updateHost').length, 1);
  await page.host({ type: 'updateStatus', state: 'started', message: 'building' });
  assert.equal(page.text('update-host'), 'Updating host…');
  assert.equal(page.$('update-host').disabled, true);
  assert.equal(page.text('status'), 'Host update: building');
});

test('a file the host shares is saved from the Files panel', async () => {
  heard();
  await page.host({ type: 'fileOffer', id: 5, name: 'notes.txt', size: 3 });
  assert.deepEqual(heard(), [], 'the toolbar shows it');
  assert.match(page.text('status'), /^Host shared notes\.txt \(3 B\)/);
  await page.clock.advance(16);
  assert.equal(page.text('files-toggle'), 'Files (1)');
  await page.click('files-toggle');
  assert.equal(page.has('files-open'), true);
  const button = page.$('file-list').querySelector('button');
  assert.equal(button.textContent, 'Save');
  button.click();
  await page.settle();
  assert.deepEqual(page.last('requestFile'), { type: 'requestFile', id: 5 });
  page.peer.channels.file.receive(makeChunk(5, 0, new Uint8Array([1, 2, 3])));
  await page.clock.advance(16);
  assert.equal(page.document.downloads.at(-1).name, 'notes.txt');
  assert.deepEqual(page.last('fileAck'), { type: 'fileAck', id: 5, received: 3 });
  assert.equal(button.textContent, 'Save again');
  await page.click('files-toggle');
  assert.equal(page.has('files-open'), false);
  assert.equal(page.document.activeElement.id, 'files-toggle');
});

test('files dropped on the page are sent when the host takes them', async () => {
  const dataTransfer = { types: ['Files'], files: [{ name: 'up.txt', size: 10 }, { name: 'big.bin', size: 5000 }] };
  page.$('stage').fire('drop', { dataTransfer });
  assert.equal(page.sent('uploadFile').length, 0);
  await page.host({ type: 'uploads', enabled: true, maxSize: 1000 });
  page.$('stage').fire('dragover', { dataTransfer });
  assert.equal(page.has('drop-target'), true);
  assert.equal(dataTransfer.dropEffect, 'copy');
  page.$('stage').fire('drop', { dataTransfer });
  assert.equal(page.has('drop-target'), false);
  assert.equal(page.has('files-open'), true);
  assert.deepEqual(page.sent('uploadFile'), [{ type: 'uploadFile', id: 1, name: 'up.txt', size: 10 }]);
  await page.clock.advance(16);
  const rows = page.$('upload-list').children;
  assert.match(rows[0].textContent, /10 B · waiting/);
  assert.match(rows[1].textContent, /too big for the host/);
  rows[0].querySelector('button').click();
  assert.deepEqual(page.last('cancelUpload'), { type: 'cancelUpload', id: 1 });
  page.$('stage').fire('pointerdown', { pointerId: 1, pointerType: 'mouse' });
  assert.equal(page.has('files-open'), false, 'a click elsewhere closes the panel');
  // In fullscreen too, where the host gets nothing while it is open.
  await page.click('fullscreen');
  page.takeInput();
  page.$('stage').fire('drop', { dataTransfer: { types: ['Files'], files: [] } });
  assert.equal(page.has('files-open'), true);
  page.window.fire('keydown', { code: 'KeyA', key: 'a' });
  page.window.fire('keyup', { code: 'KeyA', key: 'a' });
  assert.deepEqual(page.takeInput(), [{ type: 'release-all' }]);
  await page.click('files-close');
  assert.equal(page.has('files-open'), false);
  assert.equal(page.document.activeElement.id, 'stage', 'nothing on the page opened it');
  await page.click('fullscreen');
});

test("a panel's Close button gives the focus back, and a key held on it presses nothing else", async () => {
  for (const [panel, name] of [['more', 'Settings'], ['files', 'Files']]) {
    const [toggle, close] = [`${panel}-toggle`, `${panel}-close`].map((id) => page.$(id));
    assert.equal(close.getAttribute('aria-label'), `Close ${name}`);
    toggle.focus();
    await page.click(toggle.id);
    assert.equal(toggle.getAttribute('aria-expanded'), 'true');
    close.focus();
    assert.equal(close.fire('keydown', { key: 'Enter' }).defaultPrevented, false);
    await page.click(close.id);
    assert.equal(page.has(`${panel}-open`), false);
    assert.equal(toggle.getAttribute('aria-expanded'), 'false');
    assert.equal(page.document.activeElement, toggle);
    for (const el of [close, toggle]) assert.equal(el.fire('keydown', { key: 'Enter', repeat: true }).defaultPrevented, true, el.id);
  }
});

test('the mic is sent while it is on; a refused one turns itself off', async () => {
  const sending = () => page.peer.transceivers[1].sender.track;
  await page.click('mic-toggle');
  assert.ok(sending() === page.mic);
  assert.equal(page.last('setMicEnabled').enabled, true);
  assert.equal(page.$('mic').checked, true);
  await page.click('mic-toggle');
  assert.equal(page.mic.stopped, true);
  assert.equal(sending(), null);
  assert.equal(page.last('setMicEnabled').enabled, false);
  page.micRefused = true;
  await page.choose('mic', true);
  assert.equal(page.text('status'), 'Mic unavailable: Permission denied');
  assert.equal(page.$('mic').checked, false);
  assert.equal(settings().mic, false);
  assert.equal(page.last('setMicEnabled').enabled, false);
});

test('auto-tune keeps the best that streams cleanly, for good only when asked', async () => {
  await page.click('autotune');
  assert.equal(page.$('fps').disabled, true);
  // This network loses packets above 20 Mb/s.
  for (let s = 0; s < 60 && page.text('autotune') === 'Stop auto-tune'; s++) {
    await page.host({ type: 'videoStats', fps: 60, encodeMs: 2, loss: config().bitrateKbps > 20000 ? 0.1 : 0 });
    await page.clock.advance(1000);
  }
  assert.match(page.text('status'), /^Auto-tune: now 20 Mb\/s, sharp, was 20 Mb\/s, balanced \(30 Mb\/s failed: 10\.0% packet loss\) \(this connection only/);
  assert.equal(config().bitrateKbps, 20000);
  assert.equal(config().quality, 'clarity');
  assert.equal(page.$('fps').disabled, false);
  assert.equal(settings().bitrate, 'auto');
  await page.click('autotune-keep');
  assert.equal(settings().bitrate, '20000');
  assert.equal(settings().priority, 'sharp');
  assert.equal(page.$('autotune-keep').hidden, true);
  assert.match(page.text('autotune-note'), /^Finds the best/);
  await page.click('reset-settings');
});

test('without a toolbar auto-tune shows on the line until it is done, and only its result is read out', async () => {
  const second = async (loss = 0) => {
    await page.host({ type: 'videoStats', fps: 60, encodeMs: 2, loss });
    await page.clock.advance(1000);
  };
  await page.clock.advance(8000);
  await page.click('fullscreen');
  await page.host({ type: 'error', message: 'old' });
  heard();
  await page.click('autotune');
  assert.match(line(), /^Auto-tune: trying .* Keep a window moving\.$/, 'its first step replaces a message');
  assert.equal(page.$('message-line').classList.contains('progress'), true);
  await second();
  // A message has its time, whatever auto-tune gets to meanwhile; then its progress is back.
  await page.host({ type: 'error', message: 'new' });
  heard();
  assert.equal(line(), 'Host: new');
  assert.equal(page.$('message-line').classList.contains('progress'), false);
  const steps = new Set();
  for (let s = 0; s < 60 && page.text('autotune') === 'Stop auto-tune'; s++) {
    await second(config().bitrateKbps > 20000 ? 0.1 : 0);
    if (s < 4) assert.equal(line(), 'Host: new');
    else steps.add(line());
  }
  assert.ok(steps.size > 2, [...steps].join());
  assert.match(line(), /^Auto-tune: now 20 Mb\/s, sharp/);
  assert.deepEqual(heard(), [line()], 'the result alone');
  assert.ok([...steps].slice(0, -1).every((words) => /^Auto-tune: trying /.test(words)), [...steps].join());
  await page.clock.advance(12_000);
  assert.equal(line(), null);

  // Neither its progress nor its end goes over to the next connection.
  await page.click('autotune');
  assert.match(line(), /^Auto-tune: trying /);
  await page.click('connect');
  await page.click('connect');
  await page.goLive();
  await page.host({ type: 'capabilities', clipboard: true, sas: true, hostName: 'DEN-PC', version: '1.2.3' });
  assert.equal(line(), null);
  await page.clock.advance(3000);
  assert.equal(page.text('autotune'), 'Auto-tune (test)', 'it has ended');
  assert.equal(line(), null);
  assert.equal(page.text('status'), 'Connected');
  await page.click('fullscreen');
  await page.click('reset-settings');
});

test('in the toolbar auto-tune stays until it is done too', async () => {
  await page.clock.advance(8000);
  await page.click('autotune');
  assert.match(page.text('status'), /^Auto-tune: trying /);
  assert.equal(page.$('status').dataset.state, 'connecting');
  await page.host({ type: 'error', message: 'x' });
  for (let s = 0; s < 8; s++) {
    assert.equal(page.text('status'), 'Host: x');
    await page.host({ type: 'videoStats', fps: 60, encodeMs: 2, loss: 0 });
    await page.clock.advance(1000);
  }
  assert.match(page.text('status'), /^Auto-tune: trying /);
  await page.click('autotune');
  await page.clock.advance(3000);
  assert.equal(page.text('status'), 'Auto-tune stopped, nothing kept');
  assert.equal(page.$('status').dataset.state, 'connected');
  await page.clock.advance(8000);
  assert.equal(page.text('status'), 'Connected');
});

test('auto-tune changes nothing when the picture hardly moves, and says so', async () => {
  await page.click('autotune');
  for (let s = 0; s < 60 && page.text('autotune') === 'Stop auto-tune'; s++) {
    await page.host({ type: 'videoStats', fps: 8, encodeMs: 2, loss: 0, encoderKbps: config().bitrateKbps, sentKbps: 200 });
    await page.clock.advance(1000);
  }
  assert.equal(page.text('status'), 'Auto-tune: nothing kept, still 20 Mb/s, balanced. Not enough movement to test 10 Mb/s (only 8 of 60 frames a second came). Move a window around and try again.');
  assert.equal(page.text('autotune-note'), page.text('status'), 'in full under the button');
  assert.equal(config().bitrateKbps, 20000);
  assert.equal(config().quality, 'balanced');
  assert.equal(page.$('autotune-keep').hidden, true);
});

test('auto-tune reads the encoder and what it sent from the host', async () => {
  await page.click('autotune');
  // This link has room for 25 Mb/s of video.
  for (let s = 0; s < 90 && page.text('autotune') === 'Stop auto-tune'; s++) {
    const kbps = Math.min(config().bitrateKbps, 25000);
    await page.host({ type: 'videoStats', fps: 60, encodeMs: 2, loss: 0, encoderKbps: kbps, sentKbps: kbps });
    await page.clock.advance(1000);
  }
  assert.match(page.text('status'), /30 Mb\/s failed: the network had room for only 25 Mb\/s/);
  await page.click('reset-settings');
});

test('auto-tune blames the network, not the picture, for frames the host held back or dropped', async () => {
  for (const [more, why] of [[{ encoderKbps: 6000, sentKbps: 6000 }, '10 Mb/s failed: the network had room for only 6.0 Mb/s.'], [{ lateFrames: 1 }, '10 Mb/s failed: the host had to drop frames.']]) {
    await page.click('autotune');
    for (let s = 0; s < 60 && page.text('autotune') === 'Stop auto-tune'; s++) {
      const kbps = config().bitrateKbps;
      await page.host({ type: 'videoStats', fps: 40, encodeMs: 2, loss: 0, encoderKbps: kbps, sentKbps: kbps, ...more });
      await page.clock.advance(1000);
    }
    assert.equal(page.text('status'), `Auto-tune: nothing kept, still 20 Mb/s, balanced. ${why}`);
  }
});

test('auto-tune also fails a step on what the browser alone saw: a freeze, or lost packets', async () => {
  const track = page.peer.transceivers[0].receiver.track.id;
  for (const [counter, perSecond, why] of [['freezeCount', 1, 'the picture froze'], ['packetsLost', 100, '10\\.0% packet loss']]) {
    // Earlier trouble, which must not count, and 1000 packets a second.
    const video = { type: 'inbound-rtp', kind: 'video', id: 'v', trackIdentifier: track, freezeCount: 7, packetsLost: 5000, packetsReceived: 0 };
    const report = () => { page.peer.stats = new Map([['v', { ...video }]]); };
    report();
    await page.click('autotune');
    for (let s = 0; s < 60 && page.text('autotune') === 'Stop auto-tune'; s++) {
      // Above 20 Mb/s, and nothing in what the host says.
      const bad = config().bitrateKbps > 20000 ? perSecond : 0;
      video[counter] += bad;
      video.packetsReceived += counter === 'packetsLost' ? 1000 - bad : 1000;
      report();
      await page.host({ type: 'videoStats', fps: 60, encodeMs: 2, loss: 0 });
      await page.clock.advance(1000);
    }
    assert.match(page.text('status'), new RegExp(`^Auto-tune: now 20 Mb/s, sharp, was 20 Mb/s, balanced \\(30 Mb/s failed: ${why}\\)`));
    await page.click('reset-settings');
  }
  page.peer.stats = new Map();
});

test('auto-tune can be stopped', async () => {
  await page.click('autotune');
  await page.click('autotune');
  await page.clock.advance(3000);
  assert.equal(page.text('status'), 'Auto-tune stopped, nothing kept');
  assert.equal(page.text('autotune'), 'Auto-tune (test)');
  assert.equal(config().bitrateKbps, 20000, 'back to the settings');
});

test('a short interruption goes unmentioned on the stage; a longer one does not', async () => {
  page.takeInput();
  page.peer.setState('disconnected');
  await page.clock.advance(1000);
  page.peer.setState('connected');
  await page.clock.advance(3000);
  assert.equal(page.$('stage-connect').hidden, true, 'nothing comes up late over a live picture');
  assert.deepEqual(page.takeInput(), []);

  page.peer.setState('disconnected');
  await page.clock.advance(1999);
  assert.equal(page.$('stage-connect').hidden, true);
  await page.clock.advance(1);
  assert.match(page.text('stage-title'), /^Connection interrupted/);
  assert.equal(page.takeInput().at(-1).type, 'release-all', 'nothing stays held on the host');
  page.peer.setState('connected');
  await page.settle();
  assert.equal(page.$('stage-connect').hidden, true);
});

test('a lost connection comes back by itself with the same settings', async () => {
  const before = page.sockets.length;
  page.peer.setState('failed');
  await page.settle();
  assert.equal(page.sockets.length, before + 1);
  assert.equal(page.text('stage-title'), 'Connection lost. Trying again…');
  assert.equal(page.$('kbd-toggle').disabled, true);
  await page.goLive();
  assert.equal(page.$('stage-connect').hidden, true);
  assert.equal(page.last('decoders').auto, true);
  assert.equal(page.sent('listDisplays').length, 1);
});

test('Disconnect stays disconnected, also when the page is shown again', async () => {
  const before = page.sockets.length;
  page.micRefused = false;
  await page.choose('mic', true);
  assert.equal(page.mic.stopped, false);
  assert.equal(page.$('clipboard').hidden, false);
  await page.click('connect');
  assert.equal(page.mic.stopped, true);
  assert.equal(page.$('clipboard').hidden, true);
  assert.equal(page.peer.connectionState, 'closed');
  assert.equal(page.wakeLocks.at(-1).held, false);
  assert.equal(page.text('status'), 'Not connected');
  assert.equal(page.text('stage-title'), 'Not connected');
  assert.equal(page.text('connect'), 'Connect');
  assert.equal(page.$('sas').hidden, true);
  page.document.fire('visibilitychange');
  await page.settle();
  assert.equal(page.sockets.length, before);
  await page.choose('mic', false);
});

test('a failed connection asks the PC why and offers the way on', async () => {
  await page.click('connect-big');
  page.socket.refuse();
  await page.settle();
  assert.equal(page.text('stage-title'), "Couldn't open the connection to DEN-PC", 'it answers and knows this browser');
  assert.equal(page.text('connect-big'), 'Connect again');

  delete page.pcs[HOME];
  await page.click('connect-big');
  page.socket.refuse();
  await page.settle();
  assert.equal(page.text('stage-title'), "Can't reach DEN-PC");
  assert.equal(page.text('connect-big'), 'Try again');

  page.pcs[HOME] = { paired: true };
  await page.click('connect-big');
  await page.goLive();
  assert.equal(page.$('stage-connect').hidden, true);
});

test('a session the host ended says why, and a page shown again connects again', async () => {
  await page.click('autotune');
  await page.host({ type: 'bye', reason: 'replaced' });
  assert.equal(page.text('stage-title'), 'Another browser took over');
  assert.equal(page.text('connect-big'), 'Connect again');
  assert.equal(page.text('stage-raw'), 'Disconnected: another browser took over the session');
  const before = page.sockets.length;
  page.document.fire('visibilitychange');
  await page.settle();
  assert.equal(page.sockets.length, before + 1);
  await page.goLive();
  await page.clock.advance(3000);
  assert.equal(page.text('autotune'), 'Auto-tune (test)', 'a tuning run ends with its session');
});

test('the mic stops recording as soon as the session is over, and comes back with the next', async () => {
  const sending = () => page.peer.transceivers[1].sender.track;
  await page.choose('mic', true);
  const { mic } = page;
  // An interruption, and a new connection of the same session, keep it.
  page.peer.setState('disconnected');
  await page.clock.advance(2100);
  page.peer.setState('failed');
  await page.settle();
  assert.equal(mic.stopped, false);
  await page.goLive();
  assert.ok(sending() === mic && page.mic === mic);
  // Lost for good: the tries to get it back fail as well.
  page.peer.setState('failed');
  await page.settle();
  assert.equal(mic.stopped, false);
  for (let i = 0; i < 4 && page.text('stage-title').includes('Trying again'); i++) {
    page.socket.refuse();
    await page.clock.advance(1000);
  }
  assert.equal(page.text('connect-big'), 'Connect again');
  assert.equal(mic.stopped, true);
  assert.deepEqual([page.$('mic').checked, settings().mic], [true, true], 'still on in the settings');
  await page.click('connect-big');
  await page.goLive();
  assert.ok(page.mic !== mic && !page.mic.stopped && sending() === page.mic);

  await page.host({ type: 'bye', reason: 'host_shutdown' });
  assert.equal(page.mic.stopped, true, 'ended by the PC');
  // Switched on now, it waits for a connection.
  page.mic = null;
  await page.choose('mic', false);
  await page.choose('mic', true);
  assert.equal(page.mic, null);
  await page.click('connect-big');
  await page.goLive();
  assert.ok(sending() === page.mic);
  await page.choose('mic', false);

  // The session ends while the browser still asks.
  const { getUserMedia } = navigator.mediaDevices;
  let allow;
  navigator.mediaDevices.getUserMedia = async () => {
    await new Promise((r) => { allow = r; });
    return getUserMedia();
  };
  await page.choose('mic', true);
  await page.host({ type: 'bye', reason: 'host_shutdown' });
  allow();
  await page.settle();
  assert.equal(page.mic.stopped, true, 'allowed too late');
  navigator.mediaDevices.getUserMedia = getUserMedia;
  await page.choose('mic', false);
  await page.click('connect-big');
  await page.goLive();
});

test('a mic that the browser or the system takes away is switched off, and the page says so', async () => {
  const sending = () => page.peer.transceivers[1].sender.track;
  const on = () => [page.$('mic').checked, settings().mic, !page.$('mic-dot').hidden, page.last('setMicEnabled').enabled];
  await page.choose('mic', true);
  const { mic } = page;
  assert.deepEqual(on(), [true, true, true, true]);
  // iOS silences it for a call and lets it go on after.
  mic.mute(true);
  await page.settle();
  assert.deepEqual(on(), [true, true, false, true], 'not recording');
  assert.ok(sending() === mic && !mic.stopped);
  mic.mute(false);
  assert.deepEqual(on(), [true, true, true, true]);

  mic.end();
  await page.settle();
  assert.deepEqual(on(), [false, false, false, false]);
  assert.equal(sending(), null);
  assert.equal(page.text('status'), 'Mic unavailable: the browser or the system stopped it');
  await page.choose('mic', true);
  assert.ok(page.mic !== mic && sending() === page.mic);
  // The end of an older track says nothing about this one.
  mic.end();
  await page.settle();
  assert.deepEqual(on(), [true, true, true, true]);
  // Nor does one that comes after the session.
  const last = page.mic;
  await page.click('connect');
  const said = page.text('status');
  last.end();
  await page.settle();
  assert.deepEqual([page.text('status'), settings().mic], [said, true]);
  await page.click('connect');
  await page.goLive();
  await page.choose('mic', false);
});

test('an error from the PC stops the mic, until the session is connected after all', async () => {
  const sending = () => page.peer.transceivers[1].sender.track;
  const error = { type: 'error', code: 'session', message: 'no encoder' };
  let asked = 0;
  const { getUserMedia } = navigator.mediaDevices;
  navigator.mediaDevices.getUserMedia = async () => {
    asked++;
    return getUserMedia();
  };
  await page.choose('mic', true);
  await page.click('connect');
  await page.click('connect');
  assert.equal(asked, 2);
  const { mic, socket } = page;
  assert.equal(mic.stopped, false, 'while connecting');
  socket.accept();
  await page.settle();
  socket.receive({ type: 'welcome', ice_servers: [] });
  socket.receive(error);
  await page.settle();
  assert.equal(page.text('stage-raw'), 'Host error: no encoder');
  assert.deepEqual([mic.stopped, page.$('mic-dot').hidden, settings().mic], [true, true, true]);
  // Switched on now, it waits for the connection.
  await page.choose('mic', false);
  await page.choose('mic', true);
  assert.equal(asked, 2);

  // It goes on: one bad message is no end.
  socket.receive({ type: 'offer', sdp: offerSdp('video', 'audio', 'video') });
  await page.settle();
  page.peer.setState('connected');
  await page.settle();
  assert.equal(asked, 3);
  assert.ok(page.mic !== mic && !page.mic.stopped && sending() === page.mic);
  assert.equal(page.$('mic-dot').hidden, false);
  // Over a working connection an error stops nothing.
  socket.receive(error);
  await page.settle();
  assert.ok(!page.mic.stopped && sending() === page.mic);
  assert.equal(asked, 3);

  // After an error, a new connection starts it by itself, once.
  await page.click('connect');
  await page.click('connect');
  page.socket.accept();
  await page.settle();
  page.socket.receive(error);
  await page.settle();
  assert.equal(page.mic.stopped, true);
  await page.click('connect-big');
  assert.deepEqual([page.mic.stopped, asked], [false, 5]);
  await page.goLive();
  assert.ok(asked === 5 && sending() === page.mic);
  navigator.mediaDevices.getUserMedia = getUserMedia;
  await page.choose('mic', false);
});

test('without a toolbar the stage has both a failure\'s own words and what is said after it', async () => {
  await page.click('fullscreen');
  await page.host({ type: 'bye', reason: 'replaced' });
  await page.click('reset-settings');
  assert.equal(page.text('stage-raw'), 'Disconnected: another browser took over the session\nSettings reset to defaults');
  await page.click('fullscreen');
  assert.equal(page.text('stage-raw'), 'Disconnected: another browser took over the session');
  await page.click('fullscreen');
  await page.click('connect-big');
  assert.equal(page.text('status'), 'Connecting to host…');
  await page.goLive();
  assert.equal(line(), null, 'the message was about the last connection');
  await page.click('fullscreen');
});

test('leaving the page ends the session at once', async () => {
  page.window.fire('pagehide', { persisted: false });
  assert.equal(page.peer.connectionState, 'closed');
});
