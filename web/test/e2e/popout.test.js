// Pop out with the second monitor off: it turns the second monitor on in its own window, which
// survives a reconnect and goes with the session. Nothing is left behind when the window is blocked
// or the host can't stream the second monitor.
import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';

const port = 23000 + Math.floor(Math.random() * 500);
const base = `http://127.0.0.1:${port}`;

test('pop out turns the second monitor on', { timeout: 60000 }, async (t) => {
  const server = spawn(process.execPath, [fileURLToPath(new URL('../../dev/server.mjs', import.meta.url)), String(port)], { stdio: ['ignore', 'pipe', 'inherit'] });
  t.after(() => server.kill());
  await new Promise((r) => server.stdout.once('data', r));

  const browser = await chromium.launch({ args: ['--autoplay-policy=no-user-gesture-required', '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows'] });
  t.after(() => browser.close());
  const ctx = await browser.newContext({ viewport: { width: 1280, height: 720 } });
  const host = await ctx.newPage();
  await host.goto(`${base}/dev/mock-host.html`);
  await host.waitForFunction(() => window.mockLog?.some((e) => e.ev === 'signaling-open'));

  const client = await ctx.newPage();
  const errors = [];
  client.on('pageerror', (e) => errors.push(e.message));
  await client.addInitScript(() => {
    const Orig = window.RTCPeerConnection;
    window.__pcs = [];
    window.RTCPeerConnection = function (...a) { const pc = new Orig(...a); window.__pcs.push(pc); return pc; };
    window.RTCPeerConnection.prototype = Orig.prototype;
  });
  await client.goto(`${base}/`);
  await client.waitForSelector('#pair:not([hidden])');
  await client.click('#pair-start');
  await host.waitForFunction(() => window.mockPairingCode);
  await client.fill('#pair-code', await host.evaluate(() => window.mockPairingCode));
  await client.click('#pair-confirm');
  await client.waitForFunction(() => document.getElementById('display').options.length === 2
    && document.getElementById('video').videoWidth > 0, null, { timeout: 15000 });

  const asked = () => host.evaluate(() => window.mockLog.filter((e) => e.type === 'selectSecondDisplay').map((e) => e.id));
  await client.click('#more-toggle');
  assert.equal(await client.inputValue('#display2'), 'off');
  const [popup] = await Promise.all([client.waitForEvent('popup'), client.click('#popout')]);
  await popup.waitForFunction(() => document.querySelector('video')?.videoWidth === 1920, null, { timeout: 15000 });
  assert.equal(await client.inputValue('#display2'), '1');
  assert.deepEqual(await asked(), [1]);
  assert.equal(await client.textContent('#popout'), 'Pop in');
  assert.equal(await client.evaluate(() => document.body.classList.contains('dual')), false);

  // The Settings shortcut from that window frees its captured mouse. Headless Chromium grants no
  // pointer lock to a pop-up, so the window's lock is stood in for.
  await client.click('#more-toggle');
  await popup.evaluate(() => {
    window.locked = document.querySelector('video');
    Object.defineProperty(document, 'pointerLockElement', { get: () => window.locked });
    document.exitPointerLock = () => { window.locked = null; };
  });
  await popup.keyboard.press('Control+Alt+Shift+KeyO');
  assert.equal(await popup.evaluate(() => window.locked), null);
  assert.equal(await client.isVisible('#display2'), true);

  // Closing the window leaves the second monitor on, in the page.
  await popup.close();
  await client.waitForFunction(() => document.body.classList.contains('dual') && document.getElementById('video2').videoWidth === 1920);
  await client.selectOption('#display2', 'off');
  await client.waitForFunction(() => !document.body.classList.contains('dual'));
  assert.equal(await client.isVisible('#popout'), true);

  const popOut = async () => (await Promise.all([client.waitForEvent('popup'), client.click('#popout')]))[0];
  // The click that asked for the second monitor closed with the window and left it off.
  const gone = async (win) => {
    if (!win.isClosed()) await win.waitForEvent('close', { timeout: 5000 });
    await client.waitForFunction(() => document.getElementById('popout').textContent === 'Pop out');
    assert.equal(await client.inputValue('#display2'), 'off');
    assert.equal(await client.evaluate(() => document.getElementById('video2').hidden), true);
  };

  for (const [mode, message] of [['mockNoSecond', /could not stream the second monitor/], ['mockRefuseSecond', /must be a different display/]]) {
    await host.evaluate((m) => { window[m] = true; }, mode);
    await gone(await popOut());
    assert.match(await client.textContent('#status'), message);
    await host.evaluate((m) => { window[m] = false; }, mode);
  }

  // An automatic reconnect keeps the window, and its picture comes back.
  const kept = await popOut();
  await kept.waitForFunction(() => document.querySelector('video').videoWidth === 1920, null, { timeout: 15000 });
  await host.waitForFunction(() => window.mockLog.some((e) => e.ev === 'handoff'));
  const peers = await client.evaluate(() => {
    const pc = window.__pcs.at(-1);
    Object.defineProperty(pc, 'connectionState', { get: () => 'failed' });
    pc.onconnectionstatechange();
    return window.__pcs.length;
  });
  await client.waitForFunction((n) => window.__pcs.length > n && document.getElementById('status').dataset.state === 'connected', peers, { timeout: 15000 });
  await kept.waitForFunction(() => {
    const video = document.querySelector('video');
    return video.srcObject?.getVideoTracks()[0]?.readyState === 'live' && video.videoWidth === 1920;
  }, null, { timeout: 15000 });
  assert.equal(kept.isClosed(), false);
  assert.equal(await client.textContent('#popout'), 'Pop in');

  // The session ending takes the window with it.
  await host.evaluate(() => window.__control.send(JSON.stringify({ type: 'bye', reason: 'host_shutdown' })));
  if (!kept.isClosed()) await kept.waitForEvent('close', { timeout: 5000 });
  await client.waitForFunction(() => document.getElementById('popout').hidden);

  await client.click('#connect');
  await client.waitForFunction(() => document.getElementById('status').dataset.state === 'connected'
    && document.getElementById('display').options.length === 2, null, { timeout: 15000 });
  await client.click('#more-toggle');
  await client.selectOption('#display2', 'off');
  await client.waitForFunction(() => !document.body.classList.contains('dual'));

  await client.evaluate(() => { window.open = () => null; });
  const before = (await asked()).length;
  await client.click('#popout');
  await client.waitForFunction(() => /blocked the pop-up/.test(document.getElementById('status').textContent));
  assert.equal(await client.inputValue('#display2'), 'off');
  assert.equal((await asked()).length, before);

  await client.click('#connect');
  assert.equal(await client.locator('#popout').evaluate((el) => el.hidden), true);
  assert.deepEqual(errors, []);
});
