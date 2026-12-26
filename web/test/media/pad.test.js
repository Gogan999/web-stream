// "Trackpad only" against the real host: the page gets a session without picture and sound there, the
// screen again when asked, and back. Nothing touches the pad: the test host moves the real pointer of
// the PC it runs on. What the page sends for a touch is covered in test/e2e/pad.test.js.
//
//   cargo build -p ws-host --example test-host --features synthetic
//   WS_HOST_BIN=../target/debug/examples/test-host npm run test:media
import test from 'node:test';
import assert from 'node:assert/strict';
import { bin, launchBrowser, startHost } from '../lib/host.js';
import { fromMenu } from '../lib/menu.js';

test('the trackpad connects without picture and sound, and the screen comes back', { skip: !bin && 'WS_HOST_BIN not set', timeout: 120000 }, async (t) => {
  const host = await startHost(t, ['--synthetic=2', '--no-clipboard']);
  const browser = await launchBrowser(t);
  const ctx = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true, ignoreHTTPSErrors: true });
  const page = await ctx.newPage();
  const errors = [];
  page.on('pageerror', (e) => errors.push(e.message));
  const sockets = [];
  page.on('websocket', (ws) => sockets.push(ws.url()));
  await page.addInitScript(() => {
    localStorage.setItem('ws-gestures-seen', '1');
    window.peers = [];
    window.RTCPeerConnection = class extends RTCPeerConnection { constructor(...a) { super(...a); window.peers.push(this); } };
    window.received = async () => {
      const bytes = { video: 0, audio: 0 };
      for (const r of (await window.peers.at(-1).getStats()).values()) if (r.type === 'inbound-rtp') bytes[r.kind] += r.bytesReceived;
      return bytes;
    };
  });
  await page.goto(`https://127.0.0.1:${host.port}/?autoconnect`);
  const from = host.out.length;
  host.type('pair');
  await page.tap('#pair-start');
  const [, code] = await host.says(/PAIRING CODE (\d+)/, from);
  await page.fill('#pair-code', code);
  await page.tap('#pair-confirm');
  // Not waitForFunction, which takes the promise of an async check for a yes.
  const screen = async () => {
    const got = () => page.evaluate(async () => {
      if (!window.peers.length || !document.getElementById('video').videoWidth) return false;
      const { video, audio } = await window.received();
      return video > 20000 && audio > 500;
    });
    for (const end = Date.now() + 30000; !await got(); await page.waitForTimeout(250)) {
      assert.ok(Date.now() < end, 'no picture and sound in 30 s');
    }
  };
  const pad = async (what) => {
    await page.waitForSelector('#pad:not([hidden])', { timeout: 20000 });
    await page.waitForFunction(() => window.peers.at(-1).connectionState === 'connected' && !document.getElementById('pad-left').disabled, null, { timeout: 20000 });
    await page.waitForTimeout(6000);
    assert.deepEqual(await page.evaluate(() => window.received()), { video: 0, audio: 0 }, what);
    assert.equal(await page.evaluate(() => window.peers.at(-1).connectionState), 'connected', `${what}: still up`);
    assert.match(sockets.at(-1), /\/ws\?media=none$/, what);
    assert.equal(await page.locator('#stage-connect').isVisible(), false, `${what}: no message over it`);
  };
  await screen();
  assert.match(sockets.at(-1), /\/ws$/);
  await fromMenu(page, '#pad-toggle');
  await pad('from the list');
  await fromMenu(page, '#pad-toggle');
  await screen();
  await fromMenu(page, '#pad-toggle');
  await pad('again');
  await page.reload();
  await pad('after a reload');
  assert.deepEqual(errors, []);
});
