// A session without picture and sound (/ws?media=none), as a phone used as a trackpad asks for: the
// test host may send neither and may not even open its capture, whatever the browser asks for
// meanwhile. An ordinary session before or after it has both.
//
//   cargo build -p ws-host --example test-host --features synthetic
//   WS_HOST_BIN=../target/debug/examples/test-host npm run test:media
//
// The browser side is a few lines of its own, not the client: that one never asks for what it does
// without (js/session.js), and this way the test decides what is asked for and when.
import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { bin, launchBrowser, startHost } from '../lib/host.js';

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// Runs in the page.
function client() {
  const post = async (path, body) => (await fetch(path, {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body),
  })).json();
  window.startPairing = async () => (await post('/api/pair/start', { device_name: 'media test' })).pairing_id;
  window.confirmPairing = (id, code) => post('/api/pair/confirm', { pairing_id: id, code });

  // Opens a session; `window.session` is the last one. Each offer gets a fresh peer connection.
  window.openSession = (query) => {
    const s = { offers: 0, features: null, pc: null, control: null, pongs: 0 };
    window.session = s;
    s.ws = new WebSocket(`wss://${location.host}/ws${query}`);
    const send = (msg) => { if (s.ws.readyState === WebSocket.OPEN) s.ws.send(JSON.stringify(msg)); };
    s.restart = () => send({ type: 'restart' });
    s.close = () => { s.ws.close(); s.pc?.close(); };
    s.ask = (msg) => s.control.send(JSON.stringify(msg));
    s.up = (offers) => s.offers === offers && s.pc?.connectionState === 'connected' && s.control?.readyState === 'open';
    // Bytes of picture and of sound, without headers and padding, on the current peer connection.
    s.received = async () => {
      const bytes = { video: 0, audio: 0 };
      for (const r of (await s.pc.getStats()).values()) {
        if (r.type === 'inbound-rtp') bytes[r.kind] += r.bytesReceived;
      }
      return bytes;
    };
    s.ws.onmessage = async (e) => {
      const msg = JSON.parse(e.data);
      if (msg.type === 'welcome') s.features = msg.features;
      if (msg.type !== 'offer') return;
      s.pc?.close();
      s.control = null;
      const pc = new RTCPeerConnection({ bundlePolicy: 'max-bundle', rtcpMuxPolicy: 'require' });
      s.pc = pc;
      s.offers += 1;
      pc.onicecandidate = ({ candidate: c }) => {
        if (c) send({ type: 'candidate', candidate: c.candidate, sdpMid: c.sdpMid, sdpMLineIndex: c.sdpMLineIndex });
      };
      pc.ondatachannel = ({ channel }) => {
        if (channel.label !== 'control') return;
        s.control = channel;
        channel.onmessage = (m) => {
          if (typeof m.data === 'string' && JSON.parse(m.data).type === 'pong') s.pongs += 1;
        };
      };
      await pc.setRemoteDescription({ type: 'offer', sdp: msg.sdp });
      await pc.setLocalDescription(await pc.createAnswer());
      send({ type: 'answer', sdp: pc.localDescription.sdp });
    };
  };
}

test('a session without picture and sound gets neither, and an ordinary one both', { skip: !bin && 'WS_HOST_BIN not set', timeout: 180000 }, async (t) => {
  const dir = await mkdtemp(join(tmpdir(), 'ws-nomedia-'));
  const diag = join(dir, 'diag.log');
  const host = await startHost(t, ['--synthetic=2', '--no-clipboard'], { env: { WS_DIAG: diag } });
  // After the host's own clean-up, which ends the process that writes there.
  t.after(() => rm(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }));
  const browser = await launchBrowser(t);
  const ctx = await browser.newContext({ ignoreHTTPSErrors: true });
  const page = await ctx.newPage();
  // A file of the host's, shown as text: on its origin, so its cookie and socket work, without the
  // client running. A page made up here (page.route) won't do, as Chrome doesn't take that for one
  // from this PC and then blocks its socket to this PC.
  const url = `https://127.0.0.1:${host.port}/js/protocol.js`;
  await page.addInitScript(client);
  await page.goto(url);

  const from = host.out.length;
  host.type('pair');
  await host.says(/pair/i, from);
  const id = await page.evaluate(() => window.startPairing());
  const [, code] = await host.says(/PAIRING CODE (\d+)/, from);
  await page.evaluate(([id, code]) => window.confirmPairing(id, code), [id, code]);

  // How often the host opened its capture so far: for a connection, or ahead of one.
  const opened = async () => [...(await readFile(diag, 'utf8')).matchAll(/^\S+ \S+ (?:streaming|prewarm start) /gm)].length;
  const received = () => page.evaluate(() => window.session.received());
  const up = (offers = 1) => page.waitForFunction((n) => window.session.up(n), offers, { timeout: 20000 });
  const open = async (query) => {
    await page.evaluate((q) => window.openSession(q), query);
    await up();
  };
  const ask = (...msgs) => page.evaluate((m) => m.forEach((msg) => window.session.ask(msg)), msgs);
  // Nothing arrives for `ms`, and the host still answers: a dead session is quiet too.
  const quiet = async (what, ms, before) => {
    await sleep(ms);
    assert.deepEqual(await received(), { video: 0, audio: 0 }, what);
    assert.equal(await opened(), before, `${what}: capture was opened`);
    const pongs = await page.evaluate(() => window.session.pongs);
    await ask({ type: 'ping', clientTimeMs: 1 });
    await page.waitForFunction((n) => window.session.pongs > n, pongs, { timeout: 5000 });
  };
  const pictureAndSound = async (what, before) => {
    const got = () => page.evaluate(async () => {
      const { video, audio } = await window.session.received();
      return video > 20000 && audio > 500;
    });
    for (const end = Date.now() + 15000; !await got(); await sleep(200)) {
      assert.ok(Date.now() < end, `${what}: got only ${JSON.stringify(await received())} bytes`);
    }
    assert.ok(await opened() > before, `${what}: no capture in the diagnostic log`);
  };

  // The first session, so nothing is left over from an ordinary one.
  await open('?media=none');
  assert.ok((await page.evaluate(() => window.session.features)).includes('no-media'));
  await quiet('at first', 10000, 0);
  // Three requests make the host restart video that stalls.
  for (let i = 0; i < 3; i++) await ask({ type: 'requestKeyframe' });
  await quiet('after three keyframe requests', 3000, 0);
  await ask({ type: 'selectDisplay', id: 1 });
  await quiet('after choosing a display', 3000, 0);
  await ask(
    { type: 'setVideoConfig', config: { codec: 'h264', width: 1280, height: 720, fps: 30, bitrateKbps: 4000 } },
    { type: 'setAudioConfig', bitrateKbps: 96, frameMs: 20 },
  );
  await quiet('after video and audio settings', 3000, 0);
  await page.evaluate(() => window.session.restart());
  await up(2);
  await quiet('after a restart', 10000, 0);

  // The screen again, while the connection without media is still up.
  await page.evaluate(() => { window.last = window.session; });
  await open('');
  await page.evaluate(() => window.last.close());
  await pictureAndSound('an ordinary session', 0);

  // At once, so the host still has that session's picture and sound parked (15 s).
  await page.evaluate(() => window.session.close());
  const before = await opened();
  await open('?media=none');
  await quiet('right after an ordinary session', 10000, before);

  // And with the connection without media gone first.
  await page.evaluate(() => window.session.close());
  await open('');
  await pictureAndSound('an ordinary session after a closed one without media', before);
});
