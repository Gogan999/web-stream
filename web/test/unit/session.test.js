import test from 'node:test';
import assert from 'node:assert/strict';
import { AUDIO_BUFFER_MS, CHANNELS, INPUT_RT_MAX_BUFFERED, Session, endOnPageClose, setPlayoutBuffer, withStereoOpus } from '../../js/session.js';
import { settled, useFakeClock } from '../lib/fake-clock.js';
import { FakeWindow } from '../lib/fake-dom.js';
import { FakePeer, FakeSocket, FakeTrack, installRtc, offerSdp } from '../lib/fake-rtc.js';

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

const STEREO = /a=fmtp:111 minptime=10;stereo=1;sprop-stereo=1/;

// A session that has asked for the host's socket, with everything it reported.
function startSession(t, options = {}) {
  const clock = useFakeClock(t);
  t.after(installRtc());
  const { document } = new FakeWindow();
  const video = document.createElement('video');
  const video2 = document.createElement('video');
  const session = new Session({ signalUrl: 'wss://host/ws', token: 'tok', video, video2, ...options });
  const statuses = [];
  const events = [];
  session.addEventListener('status', (e) => statuses.push(e.detail));
  for (const type of ['muted', 'control-open', 'closed']) session.addEventListener(type, () => events.push(type));
  session.addEventListener('control', (e) => events.push(e.detail));
  session.addEventListener('file-chunk', (e) => events.push(e.detail));
  const started = session.start();
  return {
    clock, video, video2, session, statuses, events, started,
    get socket() { return FakeSocket.all.at(-1); },
    get peer() { return FakePeer.all.at(-1); },
    // The newest status as [state, code].
    get now() { const { state, code } = statuses.at(-1); return [state, code]; },
    // The host accepts the newest socket and makes its offer.
    async offer(...media) {
      this.socket.accept();
      this.socket.receive({ type: 'welcome', ice_servers: [{ urls: 'stun:stun.example' }], features: this.features });
      this.socket.receive({ type: 'offer', sdp: offerSdp(...media) });
      await settled();
    },
    // The peer connection comes up with its control channel, after which the socket is not needed.
    async connect() {
      this.peer.setState('connected');
      const control = this.peer.channel('control');
      control.open();
      await settled();
      return control;
    },
  };
}

test('answers the offer: ICE servers used, stereo asked for, video unbuffered, audio a little buffered and both ways', async (t) => {
  const s = startSession(t);
  assert.deepEqual(s.socket.protocols, ['web-stream', 'web-stream.auth.tok']);
  assert.deepEqual(s.now, ['connecting', null]);
  await s.offer('video', 'audio');
  await s.started;
  const { peer } = s;
  assert.deepEqual(peer.config.iceServers, [{ urls: 'stun:stun.example' }]);
  assert.equal(peer.remoteDescription.type, 'offer');
  const [video, audio] = peer.transceivers;
  assert.equal(video.receiver.jitterBufferTarget, 0);
  assert.equal(video.direction, 'recvonly');
  assert.equal(audio.receiver.jitterBufferTarget, AUDIO_BUFFER_MS);
  assert.equal(audio.direction, 'sendrecv');
  assert.equal(s.socket.sent.length, 1);
  assert.equal(s.socket.sent[0].type, 'answer');
  assert.match(s.socket.sent[0].sdp, STEREO);
});

test('a welcome says who the host is and what it can do; one without that is as good', async (t) => {
  const s = startSession(t);
  const heard = [];
  s.session.addEventListener('welcome', (e) => heard.push(e.detail));
  s.socket.accept();
  const hostId = '0123456789abcdef0123456789abcdef';
  s.socket.receive({ type: 'welcome', ice_servers: [], host_id: hostId, features: ['some-feature'] });
  s.socket.receive({ type: 'welcome', ice_servers: [], features: 'some-feature' });
  assert.deepEqual(heard, [{ hostId, features: ['some-feature'] }, { hostId: null, features: [] }]);
  await s.offer('video');
  assert.deepEqual(heard.at(-1), { hostId: null, features: [] });
  assert.equal(s.socket.sent.at(-1).type, 'answer');
});

test('only a session without media asks for that, whether the address has a query or not', () => {
  const url = (signalUrl, more) => new Session({ signalUrl, video: {}, ...more }).signalUrl;
  assert.equal(url('wss://pc:8443/ws'), 'wss://pc:8443/ws');
  assert.equal(url('wss://pc:8443/ws', { media: true }), 'wss://pc:8443/ws');
  assert.equal(url('ws://pc/ws?host=a'), 'ws://pc/ws?host=a');
  assert.equal(url('wss://pc:8443/ws', { media: false }), 'wss://pc:8443/ws?media=none');
  assert.equal(url('ws://pc/ws?host=a', { media: false }), 'ws://pc/ws?host=a&media=none');
});

const PAD = { signalUrl: 'ws://host/ws', media: false };

test('without media nothing is played or sent back, and no message is about it, also after a drop', async (t) => {
  const s = startSession(t, PAD);
  assert.equal(s.socket.url, 'ws://host/ws?media=none');
  s.features = ['other', 'no-media'];
  await s.offer('video', 'audio');
  for (const i of [0, 1]) s.peer.deliver(i);
  assert.equal(s.video.srcObject ?? null, null);
  assert.equal(s.peer.transceivers[1].direction, 'recvonly', 'no microphone');
  assert.equal(s.socket.sent.at(-1).type, 'answer');
  const control = await s.connect();
  for (const type of ['requestKeyframe', 'setVideoConfig', 'setAudioConfig', 'setHostResolution', 'restoreHostResolution', 'decoders',
    'listDisplays', 'selectDisplay', 'selectSecondDisplay', 'setCursorPositions', 'setMicEnabled', 'setClipboard', 'secureAttention']) s.session.sendControl({ type });
  assert.deepEqual(control.messages.map((m) => m.type), ['setClipboard', 'secureAttention']);
  s.socket.drop(1000);
  s.peer.setState('failed');
  assert.equal(FakeSocket.all.length, 2);
  assert.equal(s.socket.url, 'ws://host/ws?media=none');
});

test('a host that cannot leave the media out gets no answer to its offer', async (t) => {
  for (const features of [undefined, [], ['other'], 'no-media']) {
    const s = startSession(t, PAD);
    s.features = features;
    const before = FakePeer.all.length;
    await s.offer('video', 'audio');
    await s.started.catch(() => {});
    assert.deepEqual(s.now, ['failed', 'pad-unsupported']);
    assert.equal(FakePeer.all.length, before);
    assert.deepEqual(s.socket.sent, []);
  }
});

test('ICE candidates are passed to the host, the end of them is not', async (t) => {
  const s = startSession(t);
  await s.offer('video');
  s.socket.sent.length = 0;
  s.peer.onicecandidate({ candidate: { candidate: 'candidate:1', sdpMid: '0', sdpMLineIndex: 0, foundation: 'x' } });
  s.peer.onicecandidate({ candidate: null });
  assert.deepEqual(s.socket.sent, [{ type: 'candidate', candidate: 'candidate:1', sdpMid: '0', sdpMLineIndex: 0 }]);
});

test('each video track gets its own element; audio plays with the first', async (t) => {
  const s = startSession(t);
  await s.offer('video', 'audio', 'video', 'video');
  for (const i of [0, 1, 2, 3]) s.peer.deliver(i);
  const [first, sound, second] = s.peer.transceivers.map((x) => x.receiver.track);
  // Compared by identity: two video tracks look alike.
  const plays = (video, ...tracks) => assert.ok(video.srcObject.tracks.length === tracks.length && tracks.every((x, i) => video.srcObject.tracks[i] === x));
  plays(s.video, first, sound);
  plays(s.video2, second); // a third video has nowhere to go
  assert.equal(s.video.paused, false);
  s.session.close();
  assert.equal(s.video.srcObject, null);
  assert.ok(first.stopped && sound.stopped && second.stopped);
});

test('a browser that refuses sound without a tap plays muted and says so', async (t) => {
  const s = startSession(t);
  s.video.autoplayBlocked = true;
  await s.offer('video');
  s.peer.deliver(0);
  await settled();
  assert.equal(s.video.muted, true);
  assert.equal(s.video.paused, false);
  assert.deepEqual(s.events, ['muted']);
});

test('once connected the socket is handed off, and its close is not a failure', async (t) => {
  const s = startSession(t);
  await s.offer('video');
  s.peer.setState('connected');
  await settled();
  assert.equal(s.socket.sent.at(-1).type, 'answer', 'not before the control channel is open');
  s.peer.channel('control').open();
  assert.deepEqual(s.socket.sent.at(-1), { type: 'handoff' });
  assert.deepEqual(s.events, ['control-open']);
  s.socket.drop(1000);
  assert.deepEqual(s.now, ['connected', null]);
  assert.equal(s.session.closed, false);
});

test('a relayed or TCP connection is called degraded', async (t) => {
  for (const [local, remote, text] of [
    [{ protocol: 'udp', candidateType: 'host' }, { protocol: 'udp', candidateType: 'srflx' }, 'Connected'],
    [{ protocol: 'tcp', candidateType: 'host' }, { protocol: 'tcp', candidateType: 'host' }, 'Connected (TCP fallback, degraded)'],
    [{ protocol: 'udp', candidateType: 'relay' }, { protocol: 'udp', candidateType: 'host' }, 'Connected (TCP fallback, degraded)'],
  ]) {
    await t.test(`${local.candidateType} ${local.protocol}`, async (t) => {
      const s = startSession(t);
      await s.offer('video');
      s.peer.stats = new Map([
        ['old', { type: 'candidate-pair', nominated: false, state: 'succeeded', localCandidateId: 'x', remoteCandidateId: 'x' }],
        ['x', { type: 'local-candidate', candidateType: 'relay' }],
        ['pair', { type: 'candidate-pair', nominated: true, state: 'succeeded', localCandidateId: 'l', remoteCandidateId: 'r' }],
        ['l', local],
        ['r', remote],
      ]);
      await s.connect();
      assert.equal(s.statuses.at(-1).text, text);
    });
  }
});

test('a route check that answers after a drop does not say connected', async (t) => {
  const s = startSession(t);
  await s.offer('video');
  let answerStats;
  s.peer.getStats = () => new Promise((resolve) => { answerStats = resolve; });
  s.peer.setState('connected');
  s.peer.setState('disconnected');
  answerStats(new Map());
  await settled();
  assert.deepEqual(s.now, ['connecting', 'interrupted']);
});

test('a connection that fails before the handoff asks for a restart on the same socket', async (t) => {
  const s = startSession(t);
  await s.offer('video');
  const first = s.peer;
  first.setState('failed');
  assert.deepEqual(s.now, ['connecting', 'reconnecting']);
  assert.deepEqual(s.socket.sent.at(-1), { type: 'restart' });
  // The host answers with a new offer, taken on a new peer connection.
  s.socket.receive({ type: 'offer', sdp: offerSdp('video') });
  await settled();
  assert.notEqual(s.peer, first);
  assert.equal(first.connectionState, 'closed');
  first.setState('failed');
  assert.equal(s.socket.sent.at(-1).type, 'answer', 'the old connection has no more say');
  assert.equal(FakeSocket.all.length, 1);
});

test('a connection that fails after the handoff opens a new socket', async (t) => {
  const s = startSession(t);
  await s.offer('video');
  await s.connect();
  s.socket.drop(1000);
  s.peer.setState('failed');
  assert.equal(FakeSocket.all.length, 2);
  assert.deepEqual(s.now, ['connecting', 'reconnecting']);
  await s.offer('video');
  await s.connect();
  assert.deepEqual(s.socket.sent.at(-1), { type: 'handoff' }, 'the new socket is handed off too');
  assert.deepEqual(s.now, ['connected', null]);
  assert.equal(s.session.restarts, 0, 'the next drop has all its tries again');
});

test('a socket that was replaced has no more say', async (t) => {
  const s = startSession(t);
  await s.offer('video');
  await s.connect();
  const old = s.socket;
  s.peer.setState('failed');
  assert.notEqual(s.socket, old);
  s.socket.accept();
  await settled();
  // The new one is open and has no offer yet, so nothing else hides what the old one does.
  old.receive({ type: 'offer', sdp: offerSdp('video') });
  await settled();
  assert.equal(FakePeer.all.length, 1);
  old.drop();
  assert.equal(s.session.closed, false);
  assert.deepEqual(s.now, ['connecting', 'reconnecting']);
});

test('a socket lost before the handoff does not end a stream that is up', async (t) => {
  const s = startSession(t);
  await s.offer('video');
  s.peer.setState('connected');
  await settled();
  s.socket.drop();
  assert.equal(s.session.closed, false);
  assert.deepEqual(s.now, ['connected', null]);
});

test('an offer that comes after the session ended is not answered', async (t) => {
  const s = startSession(t);
  await s.offer('video');
  s.session.close();
  s.socket.receive({ type: 'offer', sdp: offerSdp('video') });
  await settled();
  assert.equal(FakePeer.all.length, 1);
});

test('a host that stays away is tried three times, a second apart, then given up', async (t) => {
  const s = startSession(t);
  await s.offer('video');
  await s.connect();
  s.peer.setState('failed');
  for (let tries = 1; tries <= 3; tries++) {
    assert.equal(FakeSocket.all.length, 1 + tries);
    s.socket.refuse();
    await s.clock.advance(999);
    assert.equal(FakeSocket.all.length, 1 + tries);
    await s.clock.advance(1);
  }
  assert.equal(FakeSocket.all.length, 4);
  assert.deepEqual(s.now, ['failed', 'lost']);
  assert.equal(s.session.closed, true);
});

test('a refused socket and one lost before the stream are told apart', async (t) => {
  await t.test('refused', async (t) => {
    const s = startSession(t);
    s.socket.refuse();
    await assert.rejects(s.started, /Could not reach host/);
    assert.deepEqual(s.now, ['failed', 'unreachable']);
  });
  await t.test('lost', async (t) => {
    const s = startSession(t);
    await s.offer('video');
    s.socket.drop();
    assert.deepEqual(s.now, ['failed', 'signaling']);
    assert.equal(s.peer.connectionState, 'closed');
    // The user has been told: a late failure adds nothing.
    const { length } = s.statuses;
    s.session.fail('again');
    s.session.restart();
    assert.equal(s.statuses.length, length);
  });
});

test('an offer the browser cannot take ends the session with its reason', async (t) => {
  const s = startSession(t);
  t.mock.method(FakePeer.prototype, 'setRemoteDescription', async () => { throw new Error('bad SDP'); });
  await s.offer('video');
  assert.equal(s.statuses.at(-1).text, 'bad SDP');
  assert.deepEqual(s.now, ['failed', 'error']);
});

test('the host can end the session or report an error on either way in', async (t) => {
  await t.test('on the socket', async (t) => {
    const s = startSession(t);
    s.socket.accept();
    s.socket.receive({ type: 'error', code: 'busy' });
    assert.deepEqual(s.now, ['failed', 'host-error']);
    assert.equal(s.statuses.at(-1).text, 'Host error: busy');
    s.socket.receive({ type: 'bye', reason: 'host_shutdown' });
    assert.deepEqual(s.now, ['failed', 'bye:host_shutdown']);
    assert.match(s.statuses.at(-1).text, /host shut down/);
  });
  await t.test('on the control channel', async (t) => {
    const s = startSession(t);
    await s.offer('video');
    const control = await s.connect();
    control.receive({ type: 'bye', reason: 'something new' });
    assert.deepEqual(s.now, ['failed', 'bye:something new']);
    assert.equal(s.statuses.at(-1).text, 'Disconnected: something new');
    assert.ok(s.events.includes('closed'));
  });
});

test('only control messages with a type and file data as bytes reach the page', async (t) => {
  const s = startSession(t);
  await s.offer('video');
  const control = await s.connect();
  const file = s.peer.channel('file');
  file.open();
  assert.equal(file.binaryType, 'arraybuffer', 'a browser may hand over Blobs otherwise');
  s.events.length = 0;
  for (const bad of ['not json', 'null', '{"type":1}', new ArrayBuffer(2)]) control.receive(bad);
  file.receive('text');
  assert.deepEqual(s.events, []);
  const bytes = new ArrayBuffer(3);
  control.receive({ type: 'displays', displays: [] });
  file.receive(bytes);
  assert.deepEqual(s.events, [{ type: 'displays', displays: [] }, bytes]);
});

test('sends only on an open channel, and holds motion back while it queues', async (t) => {
  const s = startSession(t);
  const { session } = s;
  await s.offer('video');
  const motion = s.peer.channel(CHANNELS.INPUT_RT);
  const input = s.peer.channel(CHANNELS.INPUT);
  const buf = new ArrayBuffer(1);
  assert.equal(session.sendInput(CHANNELS.INPUT_RT, buf), false, 'still opening');
  session.sendControl({ type: 'early' });
  assert.equal(session.fileBuffered(), null);
  assert.equal(session.sendFile(buf), false);
  motion.open();
  input.open();
  motion.bufferedAmount = INPUT_RT_MAX_BUFFERED;
  assert.equal(session.sendInput(CHANNELS.INPUT_RT, buf), true);
  motion.bufferedAmount = input.bufferedAmount = INPUT_RT_MAX_BUFFERED + 1;
  assert.equal(session.sendInput(CHANNELS.INPUT_RT, buf), false);
  assert.equal(session.sendInput(CHANNELS.INPUT, buf), true, 'clicks and keys are never held back');
  assert.equal(motion.sent.length, 1);

  const control = await s.connect();
  session.sendControl({ type: 'listDisplays' });
  assert.deepEqual(control.messages, [{ type: 'listDisplays' }]);
  const file = s.peer.channel(CHANNELS.FILE);
  file.open();
  file.bufferedAmount = 9;
  assert.equal(session.fileBuffered(), 9);
  assert.equal(session.sendFile(buf), true);
  assert.equal(file.sent.length, 1);
});

test('the mic goes out on the audio track, on later connections too', async (t) => {
  const s = startSession(t);
  const mic = new FakeTrack('audio');
  await s.offer('video', 'audio');
  await s.session.setMicTrack(mic);
  assert.ok(s.peer.transceivers[1].sender.track === mic);
  assert.equal(s.peer.transceivers[0].sender.track, null);
  s.socket.receive({ type: 'offer', sdp: offerSdp('audio', 'video') });
  await settled();
  assert.equal(FakePeer.all.length, 2);
  assert.ok(s.peer.transceivers[0].sender.track === mic);
});
