import test from 'node:test';
import assert from 'node:assert/strict';
import { Signaling, defaultSignalUrl, protocolsFor } from '../../js/signaling.js';
import { FakeSocket, installRtc } from '../lib/fake-rtc.js';

// A client whose socket is still opening, and what it reports.
function connecting(t, token) {
  t.after(installRtc());
  const signal = new Signaling('wss://host/ws', token);
  const heard = [];
  signal.addEventListener('message', (e) => heard.push(e.detail));
  signal.addEventListener('close', (e) => heard.push(`closed ${e.detail.code}`));
  const opened = signal.open();
  return { signal, heard, opened, socket: FakeSocket.all[0] };
}

test('a device token travels as a subprotocol, and only when there is one', (t) => {
  assert.equal(protocolsFor(null), undefined);
  const { socket } = connecting(t, 'abc');
  assert.equal(socket.url, 'wss://host/ws');
  assert.deepEqual(socket.protocols, ['web-stream', 'web-stream.auth.abc']);
});

test('messages go out as JSON, and only while the socket is open', async (t) => {
  const { signal, socket, opened } = connecting(t);
  signal.send({ type: 'early' });
  assert.equal(signal.isOpen, false);
  socket.accept();
  await opened;
  assert.equal(signal.isOpen, true);
  signal.send({ type: 'answer', sdp: 'v=0' });
  signal.close();
  assert.equal(socket.readyState, FakeSocket.CLOSED);
  signal.send({ type: 'late' });
  signal.close();
  assert.deepEqual(socket.sent, [{ type: 'answer', sdp: 'v=0' }]);
});

test('only JSON with a type is passed on', async (t) => {
  const { socket, heard, opened } = connecting(t);
  socket.accept();
  await opened;
  for (const bad of ['not json', 'null', '7', '{"type":5}', '{}']) socket.receive(bad);
  socket.receive({ type: 'welcome', ice_servers: [] });
  assert.deepEqual(heard, [{ type: 'welcome', ice_servers: [] }]);
});

test('a host that is not there fails the open, and a close is reported with its code', async (t) => {
  const { socket, heard, opened } = connecting(t);
  socket.refuse();
  await assert.rejects(opened, /Could not reach host/);
  assert.deepEqual(heard, ['closed 1006']);
});

test('the socket is encrypted when the page is', () => {
  assert.equal(defaultSignalUrl({ protocol: 'https:', host: 'pc:8443' }), 'wss://pc:8443/ws');
  assert.equal(defaultSignalUrl({ protocol: 'http:', host: 'localhost:8080' }), 'ws://localhost:8080/ws');
});
