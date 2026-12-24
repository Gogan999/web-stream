import test from 'node:test';
import assert from 'node:assert/strict';
import { AUDIO_BUFFER_MS, Session, endOnPageClose, setPlayoutBuffer, withStereoOpus } from '../../js/session.js';

const answer = [
  'v=0', 'm=audio 9 UDP/TLS/RTP/SAVPF 111 63', 'a=rtpmap:111 opus/48000/2',
  'a=fmtp:111 minptime=10;useinbandfec=1', 'a=rtpmap:63 red/48000/2', 'a=fmtp:63 111/111', '',
].join('\r\n');

test('answer asks for stereo opus', () => {
  const out = withStereoOpus(answer);
  assert.match(out, /a=fmtp:111 minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1\r\n/);
  assert.match(out, /a=fmtp:63 111\/111\r\n/);
  assert.equal(withStereoOpus(out), out);
});

test('video plays at once and audio keeps a little in hand', () => {
  const video = { track: { kind: 'video' } };
  const audio = { track: { kind: 'audio' } };
  setPlayoutBuffer(video);
  setPlayoutBuffer(audio);
  assert.equal(video.jitterBufferTarget, 0);
  assert.equal(audio.jitterBufferTarget, AUDIO_BUFFER_MS);
});

// A page with one live session: what happened to it, in order.
function openPage() {
  const page = new EventTarget();
  const session = new Session({ signalUrl: 'ws://host/ws', video: {} });
  const log = [];
  session.pc = { close: () => log.push('pc') };
  session.signal = { close: () => log.push('signal') };
  session.addEventListener('closed', () => log.push('closed'));
  session.addEventListener('status', (e) => log.push(e.detail.state));
  endOnPageClose(page, () => session);
  const hide = (persisted) => page.dispatchEvent(Object.assign(new Event('pagehide'), { persisted }));
  return { page, session, log, hide };
}

test('closing the page closes signaling and the peer connection at once, and only once', () => {
  const { session, log, hide } = openPage();
  hide(false);
  assert.equal(session.closed, true);
  assert.deepEqual(log, ['signal', 'pc', 'closed']);
  hide(false);
  assert.equal(log.length, 3);
});

test('a page that is only put away keeps its session', () => {
  const { page, session, log, hide } = openPage();
  // Switching apps or tabs, locking the phone, a frozen tab, the back/forward cache.
  page.dispatchEvent(new Event('visibilitychange'));
  page.dispatchEvent(new Event('freeze'));
  page.dispatchEvent(new Event('blur'));
  hide(true);
  assert.equal(session.closed, false);
  assert.deepEqual(log, []);
});

test('closing a page without a session does nothing', () => {
  const page = new EventTarget();
  endOnPageClose(page, () => null);
  page.dispatchEvent(Object.assign(new Event('pagehide'), { persisted: false }));
});
