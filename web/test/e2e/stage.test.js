// What the stage says while there is no live picture, on a phone, an iPhone's fill-window mode and a
// desktop: each state's message and button, one announcement each, and nothing sent to the host.
import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdir } from 'node:fs/promises';
import net from 'node:net';
import { chromium } from 'playwright';
import { spawnDevServer } from '../lib/dev-server.js';
import { closeWithMenu, fromMenu, openMenu } from '../lib/menu.js';

const ARGS = ['--autoplay-policy=no-user-gesture-required', '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows'];
const PHONE = { viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true };
const DESKTOP = { viewport: { width: 1280, height: 720 } };
const MODES = [
  { name: 'phone', context: PHONE },
  { name: 'iPhone fill-window', context: PHONE, fake: true },
  { name: 'desktop', context: DESKTOP },
  { name: 'desktop fullscreen', context: DESKTOP, fullscreen: true },
];
// Set to a directory to keep a picture of each state.
const SHOTS = process.env.STAGE_SHOTS;

// A server that takes connections and never answers, so a socket stays connecting.
async function deadEnd(t) {
  const sockets = [];
  const server = net.createServer((s) => sockets.push(s));
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => {
    for (const s of sockets) s.destroy();
    server.close();
  });
  return `ws://127.0.0.1:${server.address().port}/ws`;
}

async function start(t, context, fake = false) {
  const { base, server } = await spawnDevServer(t);
  const browser = await chromium.launch({ args: ARGS });
  t.after(() => browser.close());
  const host = await (await browser.newContext()).newPage();
  await host.goto(`${base}/dev/mock-host.html`);
  await host.waitForFunction(() => window.mockLog?.some((e) => e.ev === 'signaling-open'));
  const ctx = await browser.newContext(context);
  const client = await ctx.newPage();
  const errors = [];
  client.on('pageerror', (e) => errors.push(e.message));
  await client.addInitScript((fake) => {
    if (fake) Element.prototype.requestFullscreen = () => Promise.reject(new Error('iPhone'));
    // window.__ws sends the page's sockets elsewhere.
    const Orig = window.WebSocket;
    window.WebSocket = class extends Orig {
      constructor(url, protocols) { super(window.__ws ?? url, protocols); }
    };
    const Pc = window.RTCPeerConnection;
    window.__pcs = [];
    window.RTCPeerConnection = function (...a) { const pc = new Pc(...a); window.__pcs.push(pc); return pc; };
    window.RTCPeerConnection.prototype = Pc.prototype;
    // Everything a screen reader is told.
    window.__said = [];
    addEventListener('DOMContentLoaded', () => {
      const live = document.getElementById('announce');
      new MutationObserver(() => window.__said.push(live.textContent)).observe(live, { childList: true });
    });
  }, fake);
  await client.goto(`${base}/`);
  await client.waitForSelector('#pair:not([hidden])');
  return { base, server, browser, host, ctx, client, errors };
}

async function pair(host, client) {
  await client.click('#pair-start');
  await host.waitForFunction(() => window.mockPairingCode);
  await client.fill('#pair-code', await host.evaluate(() => window.mockPairingCode));
  await client.click('#pair-confirm');
}

const live = (client) => client.waitForFunction(() => document.getElementById('stage-connect').hidden
  && document.getElementById('video').videoWidth > 0, null, { timeout: 20000 });
const titled = (client, title) => client.waitForFunction((t) => {
  const el = document.getElementById('stage-title');
  return el.checkVisibility() && new RegExp(t).test(el.textContent);
}, title, { timeout: 30000 });
// Emptying the region says nothing.
const said = async (client) => (await client.evaluate(() => window.__said)).filter(Boolean);
const forget = (client) => client.evaluate(() => { window.__said.length = 0; });

// The message is what is on top where it is drawn, inside the window, and the page has one next step.
async function shows(client, name, title, button, shot) {
  await titled(client, title);
  assert.equal(await client.textContent('#connect-big'), button, name);
  const bad = await client.evaluate(() => ['stage-title', 'connect-big', 'stage-detail'].filter((id) => {
    const el = document.getElementById(id);
    if (!el.checkVisibility()) return false;
    const b = el.getBoundingClientRect();
    const top = document.elementFromPoint(b.left + b.width / 2, b.top + b.height / 2);
    return !el.contains(top) || b.left < 0 || b.right > innerWidth || b.top < 0 || b.bottom > innerHeight;
  }));
  assert.deepEqual(bad, [], name);
  if (SHOTS) {
    await mkdir(SHOTS, { recursive: true });
    await client.screenshot({ path: `${SHOTS}/${shot}.png` });
  }
}

// Reports a connection state the network did not produce; null goes back to the real one.
const connectionState = (client, state) => client.evaluate((state) => {
  const pc = window.__pcs.at(-1);
  if (state) Object.defineProperty(pc, 'connectionState', { configurable: true, get: () => state });
  else delete pc.connectionState;
  pc.onconnectionstatechange();
}, state);

for (const { name, context, fake, fullscreen } of MODES) {
  test(`${name}: every state is on the stage, said once, with its next step`, { timeout: 180000 }, async (t) => {
    const { host, client, errors, server } = await start(t, context, fake);
    const touch = !!context.hasTouch;
    const press = (selector) => (touch ? client.tap(selector) : client.click(selector));
    const file = name.replaceAll(' ', '-');
    const see = (title, button, shot) => shows(client, `${name}: ${shot}`, title, button, `${file}-${shot}`);
    const sent = async () => (await host.evaluate(() => window.mockLog)).filter((e) => e.ev === 'input');
    const clearSent = () => host.evaluate(() => { window.mockLog.length = 0; });
    // In the menu button's list; with a mouse there is no such button.
    const keysOffered = async () => {
      if (touch) await openMenu(client);
      else assert.equal(await client.isVisible('#menu-button'), false);
      const offered = await client.evaluate(() => ['kbd-toggle', 'keys-toggle'].map((id) => document.getElementById(id))
        .map((el) => (el.checkVisibility() ? (el.disabled ? 'disabled' : 'on') : 'gone')));
      if (touch) await closeWithMenu(client);
      return offered;
    };

    if (SHOTS) await client.screenshot({ path: `${SHOTS}/${file}-pair-form.png` });
    assert.match((await said(client)).at(-1), /isn't paired/);
    await pair(host, client);
    await live(client);
    assert.match((await said(client)).at(-1), /^Connected to /);

    if (fake || fullscreen) {
      if (touch) await openMenu(client);
      await press(touch ? '#touch-fullscreen' : '#fullscreen');
      await client.waitForFunction(() => document.body.classList.contains('immersive'));
    }
    if (touch) assert.deepEqual(await keysOffered(), ['on', 'on']);
    const disconnect = async () => {
      if (touch) await fromMenu(client, '#connect');
      else if (!fullscreen) await press('#connect');
      else await client.evaluate(() => document.getElementById('connect').click());
    };

    // Not connected.
    await forget(client);
    await disconnect();
    await see('^Not connected$', 'Connect', 'idle');
    assert.deepEqual(await said(client), ['Not connected']);
    assert.deepEqual(await keysOffered(), ['gone', 'gone']);

    // Connecting, to a socket that never answers; Cancel while it is pending.
    const nowhere = await deadEnd(t);
    await client.evaluate((url) => { window.__ws = url; }, nowhere);
    await forget(client);
    await press('#connect-big');
    await see('^Connecting to ', 'Cancel', 'connecting');
    assert.equal((await said(client)).length, 1);
    await press('#connect-big');
    await see('^Not connected$', 'Connect', 'cancelled');
    // The rejected start of the cancelled session changes nothing.
    await client.waitForTimeout(500);
    assert.equal(await client.textContent('#status'), 'Not connected');
    assert.deepEqual(errors, []);
    await client.evaluate(() => { window.__ws = null; });

    // An interruption that outlasts the grace: the host lets go, then the message covers the frozen
    // picture, said once.
    await press('#connect-big');
    await live(client);
    await host.waitForFunction(() => window.mockLog.some((e) => e.ev === 'handoff'));
    await forget(client);
    await clearSent();
    const began = Date.now();
    await connectionState(client, 'disconnected');
    assert.equal(await client.isVisible('#stage-connect'), false, 'not at once');
    await see('interrupted', 'Disconnect', 'interrupted');
    assert.ok(Date.now() - began >= 1900, 'after the grace');
    await host.waitForFunction(() => window.mockLog.some((e) => e.type === 'release-all'));
    assert.deepEqual(await said(client), ['Connection interrupted. Waiting for it to return…']);
    if (touch) assert.deepEqual(await keysOffered(), ['disabled', 'disabled']);
    // Retrying is shown at once.
    await client.evaluate((url) => { window.__ws = url; }, nowhere);
    await connectionState(client, 'failed');
    assert.match(await client.textContent('#stage-title'), /Trying again/);
    await see('Trying again', 'Disconnect', 'reconnecting');
    await client.evaluate(() => { window.__ws = null; });
    await clearSent();
    await press('#connect-big');
    await see('^Not connected$', 'Connect', 'reconnect-cancelled');
    await client.waitForTimeout(400);
    assert.deepEqual((await sent()).filter((e) => e.type !== 'release-all'), []);

    // Ended by the host.
    for (const [reason, title, shot] of [['host_shutdown', 'shut down', 'ended-shutdown'], ['replaced', 'Another browser', 'ended-replaced']]) {
      await press('#connect-big');
      await live(client);
      await host.waitForFunction(() => window.__control?.readyState === 'open');
      await forget(client);
      await host.evaluate((reason) => window.__control.send(JSON.stringify({ type: 'bye', reason })), reason);
      await see(title, 'Connect again', shot);
      assert.equal((await said(client)).length, 1, shot);
      assert.match(await client.textContent('#stage-raw'), /^Disconnected: /);
    }
    // Informational messages are no states. Without a toolbar they are on a line of their own, which
    // is read out; on the toolbar they are not announced.
    await press('#connect-big');
    await live(client);
    await host.waitForFunction(() => window.__control?.readyState === 'open');
    await forget(client);
    await host.evaluate(() => window.__control.send(JSON.stringify({ type: 'error', message: 'just so you know' })));
    const toolbar = !touch && !fullscreen;
    await client.waitForFunction((id) => /just so you know/.test(document.getElementById(id).textContent), toolbar ? 'status' : 'message-line');
    assert.deepEqual(await said(client), toolbar ? [] : ['Host: just so you know']);
    assert.equal(await client.isVisible('#message-line'), !toolbar);
    if (touch) assert.equal(await client.isVisible('#bar'), false);
    assert.equal(await client.isVisible('#stage-connect'), false);

    // Live, a press on the stream reaches the host as before.
    await clearSent();
    const video = await client.locator('#video').boundingBox();
    const [x, y] = [video.x + video.width / 2, video.y + video.height / 2];
    if (touch) await client.touchscreen.tap(x, y);
    else {
      await client.evaluate(() => {
        const mode = document.getElementById('mouse-mode');
        mode.value = 'absolute';
        mode.dispatchEvent(new Event('change'));
      });
      await client.mouse.move(1, 1);
      await client.mouse.click(x, y);
    }
    await host.waitForFunction(() => window.mockLog.some((e) => e.type === 'mouse-button'));

    // The PC goes away: unreachable, told apart from unpaired.
    await disconnect();
    server.kill();
    await new Promise((r) => (server.exitCode === null && server.signalCode === null ? server.once('exit', r) : r()));
    await forget(client);
    await press('#connect-big');
    await see("^Can't reach ", 'Try again', 'unreachable');
    assert.equal((await said(client)).length, 2, JSON.stringify(await said(client)));
    assert.match((await said(client)).at(-1), /same network or tunnel/);
    await forget(client);
    await press('#connect-big');
    await client.waitForFunction(() => window.__said.some((s) => /^Can't reach/.test(s)));
    assert.deepEqual(errors, []);
  });
}

for (const { name, context } of [MODES[0], MODES[2]]) {
  test(`${name}: a PC that forgot this browser leads to pairing, from fill-window too`, { timeout: 90000 }, async (t) => {
    const { host, ctx, client, errors } = await start(t, context, !!context.hasTouch);
    const press = (selector) => (context.hasTouch ? client.tap(selector) : client.click(selector));
    await pair(host, client);
    await live(client);
    if (context.hasTouch) await openMenu(client);
    await press(context.hasTouch ? '#touch-fullscreen' : '#fullscreen');
    await client.waitForFunction(() => document.body.classList.contains('immersive'));
    await client.evaluate(() => document.getElementById('connect').click());
    await ctx.clearCookies();
    await press('#connect-big');
    await client.waitForSelector('#pair:not([hidden])', { timeout: 20000 });
    await client.waitForFunction(() => !document.fullscreenElement && !document.body.classList.contains('immersive'));
    assert.equal(await client.isVisible('#pair-start'), true);
    assert.match((await said(client)).at(-1), /isn't paired/);
    assert.deepEqual(errors, []);
  });
}

for (const { name, context } of [MODES[0], MODES[2]]) {
  test(`${name}: an interruption that mends itself is not mentioned and takes no click`, { timeout: 90000 }, async (t) => {
    const { host, client, errors } = await start(t, context);
    const touch = !!context.hasTouch;
    await pair(host, client);
    await live(client);
    await host.waitForFunction(() => window.mockLog.some((e) => e.ev === 'handoff'));
    if (!touch) {
      await client.evaluate(() => {
        const mode = document.getElementById('mouse-mode');
        mode.value = 'absolute';
        mode.dispatchEvent(new Event('change'));
      });
      await client.mouse.move(1, 1);
    }
    await forget(client);
    await connectionState(client, 'disconnected');
    await client.waitForTimeout(500);
    assert.equal(await client.isVisible('#stage-connect'), false);
    await host.evaluate(() => { window.mockLog.length = 0; });
    const video = await client.locator('#video').boundingBox();
    const [x, y] = [video.x + video.width / 2, video.y + video.height / 2];
    await (touch ? client.touchscreen.tap(x, y) : client.mouse.click(x, y));
    await host.waitForFunction(() => window.mockLog.some((e) => e.type === 'mouse-button' && !e.down));
    await connectionState(client, null);
    await client.waitForTimeout(2500);
    assert.equal(await client.isVisible('#stage-connect'), false);
    assert.deepEqual(await said(client), []);
    if (touch) assert.equal(await client.isEnabled('#keys-toggle'), true);
    assert.deepEqual(errors, []);
  });
}

// Desktop mouse mode, the pointer resting where the stage's button was: no mouseenter comes.
for (const { name, fullscreen } of MODES.slice(2)) {
  test(`${name}: a click works straight after connecting and reconnecting, the pointer never leaving`, { timeout: 90000 }, async (t) => {
    const { host, client, errors } = await start(t, DESKTOP);
    await client.addInitScript(() => localStorage.setItem('ws-stream-settings', JSON.stringify({ mouseMode: 'absolute' })));
    await client.reload();
    await client.waitForSelector('#pair:not([hidden])');
    await pair(host, client);
    await live(client);
    assert.equal(await client.inputValue('#mouse-mode'), 'absolute');
    if (fullscreen) {
      await client.click('#fullscreen');
      await client.waitForFunction(() => document.body.classList.contains('immersive'));
    }
    const clicks = async (what) => {
      await host.evaluate(() => { window.mockLog.length = 0; });
      await client.mouse.down();
      await client.mouse.up();
      await host.waitForFunction(() => window.mockLog.some((e) => e.type === 'mouse-button' && !e.down), null, { timeout: 5000 })
        .catch(() => assert.fail(`${what}: no click reached the host`));
    };
    for (const what of ['connecting', 'reconnecting']) {
      await client.evaluate(() => document.getElementById('connect').click());
      await titled(client, '^Not connected$');
      const button = await client.locator('#connect-big').boundingBox();
      await client.mouse.click(button.x + button.width / 2, button.y + button.height / 2);
      await live(client);
      await host.waitForFunction(() => window.mockLog.some((e) => e.ev === 'handoff'));
      await clicks(what);
    }
    assert.deepEqual(errors, []);
  });
}

// What a tunnel or a sign-in wall answers while the PC behind it is off.
const NOT_THE_HOST = [
  { what: '502', status: 502, body: '<h1>Bad gateway</h1>' },
  { what: 'an HTML 401', status: 401, body: '<h1>Sign in</h1>' },
];
const answers = ({ status, body }) => (route) => route.fulfill({ status, contentType: 'text/html', body, headers: { 'access-control-allow-origin': '*' } });

for (const wall of NOT_THE_HOST) {
  test(`${wall.what} from in front of this page's PC is unreachable, not unpaired`, { timeout: 90000 }, async (t) => {
    const { host, client, errors } = await start(t, DESKTOP);
    await pair(host, client);
    await live(client);
    await client.click('#connect');
    await client.route('**/api/session', answers(wall));
    await client.evaluate((url) => { window.__ws = url; }, 'ws://127.0.0.1:1/ws');
    await client.click('#connect-big');
    await titled(client, "^Can't reach ");
    assert.equal(await client.isVisible('#pair'), false);
    await client.reload();
    await titled(client, "^Can't reach ");
    assert.equal(await client.isVisible('#pair'), false);
    // The PC is back: the pairing is as it was.
    await client.unroute('**/api/session');
    await client.click('#connect-big');
    await live(client);
    assert.deepEqual(errors, []);
  });

  test(`${wall.what} from in front of a saved PC keeps its token`, { timeout: 90000 }, async (t) => {
    const { host, client, errors, browser } = await start(t, DESKTOP);
    const other = (await spawnDevServer(t)).base.replace('127.0.0.1', 'localhost');
    const otherHost = await (await browser.newContext()).newPage();
    await otherHost.goto(`${other}/dev/mock-host.html`);
    await otherHost.waitForFunction(() => window.mockLog?.some((e) => e.ev === 'signaling-open'));
    await client.click('#pair-other');
    await client.fill('#add-address', other);
    await client.click('#add-start');
    await otherHost.waitForFunction(() => window.mockPairingCode);
    await client.fill('#add-code', await otherHost.evaluate(() => window.mockPairingCode));
    await client.click('#add-confirm');
    await live(client);
    const saved = () => client.evaluate(() => JSON.parse(localStorage.getItem('ws-hosts')));
    const [{ token }] = await saved();
    await client.click('#connect');
    await client.route(`${other}/api/session`, answers(wall));
    await client.evaluate((url) => { window.__ws = url; }, 'ws://127.0.0.1:1/ws');
    await client.click('#connect-big');
    await titled(client, "^Can't reach ");
    assert.equal(await client.isVisible('#add-pc'), false);
    assert.equal((await saved())[0].token, token);
    // The host's own "not paired" does forget it.
    await client.route(`${other}/api/session`, (route) => route.fulfill({ status: 401, contentType: 'application/json', body: '{"paired":false}', headers: { 'access-control-allow-origin': '*' } }));
    await client.click('#connect-big');
    await client.waitForSelector('#add-pc:not([hidden])');
    assert.ok(!(await saved())[0].token);
    assert.deepEqual(errors, []);
  });
}

// The page's own PC does not answer as it opens; "Try again" is then held until `answer` is called.
for (const [what, answer] of [['answers', (route) => route.continue()], ['fails', (route) => route.abort()]]) {
  test(`Cancel during "Checking the PC…" holds when the check then ${what}`, { timeout: 90000 }, async (t) => {
    const { host, client, errors } = await start(t, DESKTOP);
    await pair(host, client);
    await live(client);
    await client.route('**/api/session', (route) => route.abort());
    await client.reload();
    await titled(client, "^Can't reach ");
    let release;
    const gate = new Promise((r) => { release = r; });
    await client.route('**/api/session', async (route) => {
      await gate;
      await answer(route);
    });
    await client.click('#connect-big');
    await titled(client, '^Checking the PC');
    await client.click('#connect-big');
    await titled(client, '^Not connected$');
    release();
    await client.waitForTimeout(1500);
    assert.equal(await client.textContent('#stage-title'), 'Not connected');
    assert.equal(await client.textContent('#status'), 'Not connected');
    assert.equal(await client.textContent('#connect'), 'Connect');
    assert.deepEqual(errors, []);
  });
}

test('phone: only a form has the toolbar, for its status, and the PC is named once', { timeout: 90000 }, async (t) => {
  const { host, client, errors } = await start(t, PHONE);
  const bar = async () => (await client.isVisible('#bar') ? client.$eval('#bar', (el) => [...el.children].filter((c) => c.checkVisibility()).map((c) => c.textContent).join()) : null);
  assert.equal(await bar(), 'Not paired');
  await pair(host, client);
  await live(client);
  assert.equal(await bar(), null);
  assert.deepEqual(await client.$eval('#video', (v) => { const b = v.getBoundingClientRect(); return [b.top, b.width, b.height]; }), [0, 390, 844], 'the picture has the whole window');
  await openMenu(client);
  assert.deepEqual(await client.$$eval('#menu-head > *', (els) => els.map((el) => el.innerText)), ['MOCK-PC', 'Connected', 'Disconnect']);
  await client.tap('#connect');
  await titled(client, '^Not connected$');
  assert.equal(await bar(), null);
  await client.tap('#pc-add');
  assert.equal(await bar(), 'Not connected');
  await client.tap('#add-cancel');
  assert.equal(await bar(), null);
  assert.equal(await client.isVisible('#pc-list'), true);
  assert.equal(await client.isVisible('#stage-host'), false);
  assert.deepEqual(errors, []);
});

test('phone: a host error sent while waiting for the picture is shown, and read once', { timeout: 90000 }, async (t) => {
  const { host, client, errors } = await start(t, PHONE);
  // No picture arrives: the stage stays up over a connected session.
  await client.evaluate(() => Object.defineProperty(document.getElementById('video'), 'videoWidth', { get: () => 0 }));
  await pair(host, client);
  await titled(client, 'Waiting for the picture');
  await client.waitForFunction(() => document.getElementById('status').textContent === 'Connected');
  // The page can say so before the host's end of the channel is open.
  await host.waitForFunction(() => window.__control?.readyState === 'open');
  await forget(client);
  const message = 'video is not available: no encoder for H.265 on this GPU, and H.264 failed to start (NV_ENC_ERR_UNSUPPORTED_PARAM)';
  const send = () => host.evaluate((message) => window.__control.send(JSON.stringify({ type: 'error', message })), message);
  await send();
  await send();
  await client.waitForSelector('#stage-raw', { state: 'visible' });
  await client.waitForTimeout(500);
  assert.equal(await client.textContent('#stage-raw'), `Host: ${message}`);
  assert.equal(await client.isVisible('#message-line'), false, 'the stage says it');
  const cut = await client.evaluate(() => {
    const el = document.getElementById('stage-raw');
    const box = el.getBoundingClientRect();
    return el.scrollWidth > el.clientWidth || box.left < 0 || box.right > innerWidth || box.bottom > innerHeight;
  });
  assert.equal(cut, false);
  assert.deepEqual(await said(client), [`Host: ${message}`]);
  if (SHOTS) await client.screenshot({ path: `${SHOTS}/phone-host-error.png` });
  // The next state starts clean.
  await fromMenu(client, '#connect');
  await titled(client, '^Not connected$');
  assert.equal(await client.isVisible('#stage-raw'), false);
  assert.deepEqual(errors, []);
});

test('a drop while the route is still being checked is not overwritten by "Connected"', { timeout: 90000 }, async (t) => {
  const { host, client, errors } = await start(t, DESKTOP);
  await pair(host, client);
  await live(client);
  await client.evaluate(() => {
    const pc = window.__pcs.at(-1);
    pc.onconnectionstatechange();
    Object.defineProperty(pc, 'connectionState', { configurable: true, get: () => 'disconnected' });
    pc.onconnectionstatechange();
  });
  await titled(client, 'Connection interrupted');
  assert.equal(await client.textContent('#status'), 'Connection interrupted…');
  assert.deepEqual(errors, []);
});

test('pair form: the next step is marked, and disabled buttons look it', { timeout: 60000 }, async (t) => {
  const { host, client, errors } = await start(t, PHONE);
  const look = () => client.evaluate(() => ['pair-start', 'pair-confirm'].map((id) => {
    const el = document.getElementById(id);
    const style = getComputedStyle(el);
    return [el.classList.contains('primary'), el.disabled, style.opacity, style.cursor];
  }));
  assert.deepEqual(await look(), [[true, false, '1', 'default'], [false, true, '0.4', 'not-allowed']]);
  await client.tap('#pair-start');
  await host.waitForFunction(() => window.mockPairingCode);
  // The PC has the code before this page has its answer.
  await client.waitForFunction(() => !document.getElementById('pair-confirm').disabled);
  assert.deepEqual(await look(), [[false, false, '1', 'default'], [true, false, '1', 'default']]);
  assert.equal(await client.locator('#pair-msg.failed').count(), 0);
  const code = await host.evaluate(() => window.mockPairingCode);
  await client.fill('#pair-code', code === '000000' ? '111111' : '000000');
  await client.tap('#pair-confirm');
  await client.waitForSelector('#pair-msg.failed');
  assert.match(await client.textContent('#pair-msg'), /Wrong code, 2 attempts left\. Check/);
  if (SHOTS) await client.screenshot({ path: `${SHOTS}/pair-form-wrong-code.png` });
  await client.route('**/api/pair/start', (route) => route.abort());
  await client.tap('#pair-start');
  await client.waitForFunction(() => /^Can't reach the PC\./.test(document.getElementById('pair-msg').textContent));
  // Disabled controls elsewhere get the same treatment.
  assert.equal(await client.evaluate(() => getComputedStyle(document.getElementById('display')).opacity), '0.4');
  assert.deepEqual(errors, []);
});

test('phone: with a saved PC to show, only the list of PCs says that the page\'s own does not answer', { timeout: 90000 }, async (t) => {
  const { client, errors } = await start(t, PHONE);
  await client.addInitScript(() => {
    localStorage.setItem('ws-hosts', JSON.stringify([{ id: 'other', origin: 'https://10.0.0.2:8443', token: 'x', name: 'OTHER' }]));
    localStorage.setItem('ws-stream-settings', JSON.stringify({ autoconnect: false }));
  });
  await client.route('**/api/session', (route) => route.abort());
  await client.reload();
  await client.locator('#pc-list li', { hasText: 'Not reachable. Try again' }).waitFor();
  // The stage and the list's head line are about the other one.
  assert.equal(await client.textContent('#stage-title'), 'Not connected');
  assert.doesNotMatch(await client.textContent('#stage-connect'), /Host unreachable/);
  await openMenu(client);
  assert.deepEqual(await client.$$eval('#menu-head > *', (els) => els.filter((el) => el.checkVisibility()).map((el) => el.textContent)), ['OTHER', 'Not connected']);
  assert.deepEqual(errors, []);
});

test('phone: a PC that never answered is "Not reachable" in the list, not offered for pairing', { timeout: 90000 }, async (t) => {
  const { client, errors } = await start(t, PHONE);
  await client.addInitScript(() => {
    localStorage.setItem('ws-hosts', JSON.stringify([{ id: 'other', origin: 'https://10.0.0.2:8443', token: 'x', name: 'OTHER' }]));
    localStorage.setItem('ws-stream-settings', JSON.stringify({ autoconnect: false }));
  });
  await client.route('**/api/session', (route) => route.abort());
  await client.reload();
  const row = client.locator('#pc-list li', { hasText: 'Not reachable' });
  await row.waitFor();
  assert.equal(await client.locator('#pc-list button', { hasText: /^Pair / }).count(), 0);
  // Trying again while it still does not answer leaves it so.
  const asked = client.waitForEvent('requestfailed');
  await row.locator('button').tap();
  await asked;
  await row.locator('button:enabled').waitFor();
  await client.unroute('**/api/session');
  await row.locator('button').tap();
  await client.locator('#pc-list button', { hasText: /^Pair / }).waitFor();
  assert.equal(await row.count(), 0);
  assert.deepEqual(errors, []);
});

// What leaves an unpair unconfirmed.
const UNCONFIRMED = [
  { what: 'a 502', fail: answers(NOT_THE_HOST[0]) },
  { what: 'no answer', fail: (route) => route.abort() },
];
const trusted = (client) => client.waitForFunction(() => {
  const el = document.getElementById('stage-raw');
  return el.checkVisibility() && /still trusts this browser.*Forget paired browsers.*not only this one/.test(el.textContent);
});

for (const { what, fail } of UNCONFIRMED) {
  test(`Unpair met by ${what} says the PC still trusts this browser`, { timeout: 90000 }, async (t) => {
    const { host, client, errors } = await start(t, DESKTOP);
    await pair(host, client);
    await live(client);
    client.on('dialog', (d) => d.accept());
    await client.route('**/api/unpair', fail);
    await client.click('#more-toggle');
    await client.click('#unpair');
    await trusted(client);
    assert.equal(await client.isVisible('#pair'), false);
    // Still paired: it connects, and unpairing works once the PC answers.
    await client.click('#connect');
    await live(client);
    await client.unroute('**/api/unpair');
    await client.click('#more-toggle');
    await client.click('#unpair');
    await client.waitForSelector('#pair:not([hidden])');
    assert.deepEqual(errors, []);
  });

  test(`removing a saved PC met by ${what} takes it off the list and says it is still trusted`, { timeout: 90000 }, async (t) => {
    const { client, errors } = await start(t, DESKTOP);
    await client.addInitScript(() => {
      localStorage.setItem('ws-hosts', JSON.stringify([{ id: 'other', origin: 'https://10.0.0.2:8443', token: 'x', name: 'OTHER' }]));
      localStorage.setItem('ws-stream-settings', JSON.stringify({ autoconnect: false }));
    });
    await client.route('https://10.0.0.2:8443/**', fail);
    client.on('dialog', (d) => d.accept());
    await client.reload();
    await client.click('#pc-list .pc-remove');
    await trusted(client);
    assert.match(await client.textContent('#stage-raw'), /^Removed OTHER from this device/);
    assert.deepEqual(await client.evaluate(() => JSON.parse(localStorage.getItem('ws-hosts'))), []);
    assert.deepEqual(errors, []);
  });
}

test('an unpair that fails after reconnecting leaves the session and Settings alone', { timeout: 90000 }, async (t) => {
  const { host, client, errors } = await start(t, DESKTOP);
  await pair(host, client);
  await live(client);
  client.on('dialog', (d) => d.accept());
  let held;
  await client.route('**/api/unpair', (route) => { held = route; });
  await client.click('#more-toggle');
  const asked = client.waitForRequest('**/api/unpair');
  await client.click('#unpair');
  await asked;
  await client.click('#connect');
  await live(client);
  await client.click('#more-toggle');
  await held.abort();
  await client.waitForFunction(() => /still trusts this browser/.test(document.getElementById('status').textContent));
  assert.equal(await client.getAttribute('#status', 'data-state'), 'connected');
  assert.equal(await client.evaluate(() => document.body.classList.contains('more-open')), true);
  assert.equal(await client.isVisible('#pair'), false);
  assert.deepEqual(errors, []);
});

test('phone: a PC that has not answered yet is being checked, not offered for pairing', { timeout: 90000 }, async (t) => {
  const { client, errors } = await start(t, PHONE);
  await client.addInitScript(() => {
    localStorage.setItem('ws-hosts', JSON.stringify([{ id: 'other', origin: 'https://10.0.0.2:8443', token: 'x', name: 'OTHER' }]));
    localStorage.setItem('ws-host-last', JSON.stringify('other'));
    localStorage.setItem('ws-stream-settings', JSON.stringify({ autoconnect: false }));
    window.__ws = 'ws://127.0.0.1:1/ws';
  });
  let held;
  await client.route('**/api/session', (route) => {
    if (route.request().url().startsWith('https://10.0.0.2')) return route.abort();
    held = route;
  });
  await client.reload();
  // Connecting and cancelling draws the list while the page's own PC is still silent.
  await client.locator('#connect-big').tap();
  const row = client.locator('#pc-list li', { hasText: 'Checking…' });
  await row.waitFor();
  assert.equal(await client.locator('#pc-list button', { hasText: /^Pair / }).count(), 0);
  await held.abort();
  await client.locator('#pc-list li', { hasText: 'Not reachable' }).waitFor();
  assert.deepEqual(errors, []);
});

test('a failure keeps its own detail when the toolbar says something later', { timeout: 90000 }, async (t) => {
  const { host, client, errors } = await start(t, DESKTOP);
  client.on('dialog', (d) => d.accept());
  await pair(host, client);
  await live(client);
  await host.waitForFunction(() => window.__control?.readyState === 'open');
  await host.evaluate(() => window.__control.send(JSON.stringify({ type: 'bye', reason: 'replaced' })));
  await titled(client, 'Another browser');
  await client.click('#more-toggle');
  await client.click('#reset-settings');
  await client.waitForFunction(() => document.getElementById('status').textContent === 'Settings reset to defaults');
  assert.match(await client.textContent('#stage-raw'), /^Disconnected: /);
  assert.deepEqual(errors, []);
});

// The message line and what it must keep clear of, as they are drawn: null for what is not there.
// `top`: nothing lies over the line, which itself lets every press through.
const lineNow = (client) => client.evaluate(async () => {
  await new Promise((r) => { requestAnimationFrame(() => requestAnimationFrame(r)); });
  await Promise.all(document.getElementById('menu-button').getAnimations().map((a) => a.finished));
  const box = (id) => {
    const el = document.getElementById(id);
    if (!el.checkVisibility()) return null;
    const { left, top, right, bottom } = el.getBoundingClientRect();
    return { left, top, right, bottom };
  };
  const line = box('message-line');
  if (!line) return null;
  const el = document.getElementById('message-line');
  el.style.pointerEvents = 'auto';
  const top = [0.02, 0.5, 0.98].every((x) => document.elementFromPoint(line.left + (line.right - line.left) * x, (line.top + line.bottom) / 2) === el);
  el.style.pointerEvents = '';
  return {
    ...line, text: el.textContent, onTop: top, stage: box('stage'),
    others: Object.fromEntries(['menu-button', 'menu-help', 'gesture-card', 'keys', 'set-head', 'more-close'].map((id) => [id, box(id)])),
  };
});
// In the middle at the top of the stage unless something is in the way, inside `safe`, touching nothing.
function checkLine(line, where, { safe = { top: 0, right: 0, bottom: 0, left: 0 }, middle = true } = {}) {
  const what = `${where}: ${JSON.stringify(line)}`;
  assert.ok(line?.onTop, what);
  if (middle) {
    assert.ok(Math.abs((line.left + line.right) / 2 - (line.stage.left + line.stage.right) / 2) < 0.6, what);
    assert.ok(Math.abs(line.top - (line.stage.top + safe.top + 8)) < 0.6, what);
  }
  assert.ok(line.left >= safe.left + 7.9 && line.right <= line.stage.right - safe.right - 7.9 && line.bottom <= line.stage.bottom - safe.bottom - 7.9, what);
  for (const [id, b] of Object.entries(line.others)) {
    assert.ok(!b || line.right <= b.left || b.right <= line.left || line.bottom <= b.top || b.bottom <= line.top, `${id}, ${what}`);
  }
}
const lineSays = (client, words) => client.waitForFunction((w) => {
  const el = document.getElementById('message-line');
  return el.checkVisibility() && new RegExp(w).test(el.textContent);
}, words, { timeout: 5000 });
const lineGone = (client) => client.waitForSelector('#message-line', { state: 'hidden', timeout: 10000 });
let shared = 100;
const share = (host, name) => host.evaluate(([id, name]) => window.mockShareFile(id, name, 'x'), [shared++, name]);
const LONG = 'a long name that needs more than one row on a phone held upright.txt';

test('phone: the message line is clear of everything else at every size', { timeout: 90000 }, async (t) => {
  const { host, ctx, client, errors } = await start(t, PHONE);
  await pair(host, client);
  await live(client);
  // The first-time help goes with the button's first use.
  await openMenu(client);
  await closeWithMenu(client);
  const cdp = await ctx.newCDPSession(client);
  const everySize = async (where) => {
    for (const [width, height, safe] of [
      [320, 568], [390, 844, { top: 59, right: 0, bottom: 34, left: 0 }], [844, 390, { top: 0, right: 47, bottom: 21, left: 47 }], [667, 375],
      // The strip a keyboard leaves sideways.
      [844, 130],
    ]) {
      const insets = safe ?? { top: 0, right: 0, bottom: 0, left: 0 };
      await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets });
      await client.setViewportSize({ width, height });
      await share(host, LONG);
      const line = await lineNow(client);
      // Upright the card is low; sideways and in the strip it may take the middle of the top.
      checkLine(line, `${where} ${width}x${height}`, { safe: insets, middle: where === 'button' && height !== 130 });
      if (SHOTS) await client.screenshot({ path: `${SHOTS}/line-${where}-${width}x${height}.png` });
    }
    await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets: { top: 0, right: 0, bottom: 0, left: 0 } });
    await client.setViewportSize(PHONE.viewport);
  };
  assert.equal(await client.isVisible('#gesture-card'), true);
  await everySize('card');
  // It takes its full width as soon as the card is gone.
  const wide = ({ left, right }) => right - left > 400;
  await client.setViewportSize({ width: 844, height: 130 });
  await share(host, LONG);
  assert.equal(wide(await lineNow(client)), false, 'beside the card');
  await client.tap('#gesture-ok');
  const alone = await lineNow(client);
  checkLine(alone, 'card closed');
  assert.equal(wide(alone), true, 'the card is gone');
  await client.setViewportSize(PHONE.viewport);
  await everySize('button');
  // The button and its first-time help at the very top, on either side.
  for (const side of ['right', 'left']) {
    await client.evaluate((side) => localStorage.setItem('ws-ui', JSON.stringify({ v: 1, button: { upright: { side, y: 0 }, sideways: { side, y: 0 } }, seen: { button: false } })), side);
    await client.reload();
    await live(client);
    for (const [width, height] of [[320, 568], [390, 844], [844, 390], [667, 375]]) {
      await client.setViewportSize({ width, height });
      await share(host, LONG);
      const line = await lineNow(client);
      assert.ok(line.others['menu-help'], 'no help');
      checkLine(line, `button at the top ${side}, ${width}x${height}`, { middle: false });
      if (SHOTS) await client.screenshot({ path: `${SHOTS}/line-help-${side}-${width}x${height}.png` });
    }
    await client.setViewportSize(PHONE.viewport);
  }
  // The extra keys are at the top as well.
  await openMenu(client);
  await share(host, LONG);
  const before = await lineNow(client);
  await client.tap('#keys-toggle');
  const line = await lineNow(client);
  assert.ok(line.others.keys, 'no keys');
  assert.ok(line.top > before.top, 'it moves below them as they come up');
  checkLine(line, 'keys', { middle: false });
  assert.deepEqual(errors, []);
});

test('phone: a message shows 5 s, is read once, and a tap on it reaches the PC as if it were not there', { timeout: 90000 }, async (t) => {
  const { host, client, errors } = await start(t, { ...PHONE, viewport: { width: 844, height: 390 } });
  await client.addInitScript(() => {
    localStorage.setItem('ws-gestures-seen', '1');
    localStorage.setItem('ws-stream-settings', JSON.stringify({ mouseMode: 'absolute' }));
  });
  await client.reload();
  await client.waitForSelector('#pair:not([hidden])');
  await pair(host, client);
  await live(client);
  // The first-time help goes with the button's first use.
  await openMenu(client);
  await closeWithMenu(client);
  assert.equal(await client.isVisible('#message-line'), false);
  const tapAt = async (x, y) => {
    await host.evaluate(() => { window.mockLog.length = 0; });
    await client.touchscreen.tap(x, y);
    await host.waitForFunction(() => window.mockLog.some((e) => e.type === 'mouse-button' && !e.down), null, { timeout: 5000 });
    return (await host.evaluate(() => window.mockLog)).filter((e) => e.ev === 'input' && e.type !== 'release-all').map(({ type, x, y, button, down }) => ({ type, x, y, button, down }));
  };
  await forget(client);
  const began = Date.now();
  await share(host, 'notes.txt');
  await lineSays(client, '^Host shared notes\\.txt');
  const line = await lineNow(client);
  checkLine(line, 'sideways');
  const [x, y] = [Math.round((line.left + line.right) / 2) + 5, Math.round((line.top + line.bottom) / 2)];
  const through = await tapAt(x, y);
  assert.equal(await client.isVisible('#message-line'), true);
  await lineGone(client);
  assert.ok(Date.now() - began >= 4900, `gone after ${Date.now() - began} ms`);
  assert.deepEqual(through, await tapAt(x, y));
  assert.deepEqual(await said(client), ['Host shared notes.txt (1 B): see Files']);
  assert.deepEqual(errors, []);
});

test('phone: a refused paste, a mic error and auto-tune show on the line; the stage has its own words', { timeout: 90000 }, async (t) => {
  const { host, client, errors } = await start(t, PHONE);
  await client.addInitScript(() => {
    localStorage.setItem('ws-gestures-seen', '1');
    navigator.clipboard.readText = () => Promise.reject(new Error('no'));
    navigator.mediaDevices.getUserMedia = () => Promise.reject(new Error('Permission denied'));
  });
  await client.reload();
  await client.waitForSelector('#pair:not([hidden])');
  await pair(host, client);
  await live(client);
  await fromMenu(client, '#touch-paste');
  await lineSays(client, '^Allow clipboard access to paste$');
  checkLine(await lineNow(client), 'paste');

  // Also over Settings, where the mic was switched on.
  await fromMenu(client, '#touch-settings');
  await client.tap('label:has(> #mic)');
  await lineSays(client, '^Mic unavailable: Permission denied$');
  const over = await lineNow(client);
  assert.ok(over.others['more-close'], 'Settings is not open');
  checkLine(over, 'over Settings, clear of its Close button', { middle: false });
  await client.tap('#more-close');
  checkLine(await lineNow(client), 'back at the top with Settings closed');
  // One that is already up makes way too.
  await openMenu(client);
  await share(host, LONG);
  await client.tap('#touch-settings');
  checkLine(await lineNow(client), 'there before Settings', { middle: false });

  await forget(client);
  await client.tap('#autotune');
  await client.tap('#more-close');
  await lineSays(client, '^Auto-tune: trying ');
  const progress = await lineNow(client);
  checkLine(progress, 'progress');
  await client.waitForTimeout(6000);
  await lineSays(client, '^Auto-tune: trying ');
  assert.deepEqual(await said(client), []);
  await fromMenu(client, '#touch-settings');
  assert.equal((await lineNow(client)).onTop, false, 'progress does not cover Settings');
  await client.tap('#autotune');
  await client.tap('#more-close');
  await lineSays(client, '^Auto-tune stopped, nothing kept$');
  assert.deepEqual(await said(client), ['Auto-tune stopped, nothing kept']);

  // Over a dropped connection the stage says everything.
  await connectionState(client, 'disconnected');
  await titled(client, 'interrupted');
  assert.equal(await client.isVisible('#message-line'), false);
  await share(host, 'late.txt');
  await client.waitForFunction(() => /^Host shared late\.txt/.test(document.getElementById('stage-raw').textContent));
  assert.equal(await client.isVisible('#message-line'), false);
  assert.deepEqual(errors, []);
});

test('desktop fullscreen: a message shows on the line, a click goes through it, and in a window the toolbar has it', { timeout: 90000 }, async (t) => {
  const { host, client, errors } = await start(t, DESKTOP);
  await client.addInitScript(() => localStorage.setItem('ws-stream-settings', JSON.stringify({ mouseMode: 'absolute' })));
  await client.reload();
  await client.waitForSelector('#pair:not([hidden])');
  await pair(host, client);
  await live(client);
  await share(host, 'one.txt');
  await client.waitForFunction(() => /^Host shared one\.txt/.test(document.getElementById('status').textContent));
  assert.equal(await client.isVisible('#message-line'), false);
  await client.waitForFunction(() => document.getElementById('status').textContent === 'Connected', null, { timeout: 10000 });
  await client.click('#fullscreen');
  await client.waitForFunction(() => document.fullscreenElement?.id === 'stage' && document.body.classList.contains('immersive'));
  await share(host, 'two.txt');
  await lineSays(client, '^Host shared two\\.txt');
  const line = await lineNow(client);
  checkLine(line, 'desktop');
  await host.evaluate(() => { window.mockLog.length = 0; });
  await client.mouse.move(300, 300);
  await client.mouse.click((line.left + line.right) / 2, (line.top + line.bottom) / 2);
  await host.waitForFunction(() => window.mockLog.some((e) => e.type === 'mouse-button' && !e.down), null, { timeout: 5000 });
  assert.equal(await client.isVisible('#message-line'), true);
  assert.deepEqual(errors, []);
});
