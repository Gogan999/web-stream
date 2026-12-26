// Runs the test host (cargo build -p ws-host --example test-host --features synthetic) and pairs
// a browser with it, for the media tests. The host's output is kept so a test can wait on it.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';
import { pictureSign } from './metrics.js';

export const bin = process.env.WS_HOST_BIN;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// opts.bin: the host program (default WS_HOST_BIN). opts.ip: the one address media binds to,
// '127.0.0.1' by default so a test never depends on the machine's network; null binds every LAN
// address, as a real host does (a browser that offers its LAN addresses, which Chrome does once
// it has media permission, can't connect to a loopback-only host). opts.iceTcp: also listen for ICE-TCP.
// opts.env: variables added to the host's environment (this process's otherwise), e.g. WS_DIAG, so
// a harness can give each host its own without changing its own environment. opts.webRoot: the web
// client it serves (default this checkout's); a host of another version needs the one it came with.
export async function startHost(t, args = [], { bin: exe = bin, ip = '127.0.0.1', iceTcp = false, env, webRoot = fileURLToPath(new URL('../..', import.meta.url)) } = {}) {
  const dir = await mkdtemp(join(tmpdir(), 'ws-media-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const port = 20000 + Math.floor(Math.random() * 20000);
  const proc = spawn(exe, ['--port', String(port), ...(iceTcp ? [] : ['--no-ice-tcp']), '--data-dir', join(dir, 'data'), ...(ip ? ['--ip', ip] : []),
    '--web-root', webRoot, ...args], { stdio: ['pipe', 'pipe', 'pipe'], ...(env ? { env: { ...process.env, ...env } } : {}) });
  t.after(() => proc.kill());
  const host = { port, proc, out: '' };
  proc.stdout.on('data', (d) => { host.out += d; });
  proc.stderr.on('data', (d) => { host.out += d; });
  // Waits for `re` in what the host printed after `from`, and returns the match.
  host.says = async (re, from = 0, timeoutMs = 30000) => {
    for (const end = Date.now() + timeoutMs; Date.now() < end;) {
      const m = host.out.slice(from).match(re);
      if (m) return m;
      if (proc.exitCode != null) break;
      await sleep(50);
    }
    assert.fail(`host never said ${re}:\n${host.out.slice(-3000)}`);
  };
  host.type = (line) => proc.stdin.write(line + '\n');
  await host.says(/signaling listening/);
  return host;
}

// Google Chrome by default: Playwright's own Chromium has no H.264, which the synthetic source
// sends. CHROME_PATH picks another binary. The test host listens on 127.0.0.1 only, which Windows,
// unlike Linux, doesn't let Chrome's LAN addresses reach: hence the loopback switch.
export async function launchBrowser(t) {
  const browser = await chromium.launch({
    ...(process.env.CHROME_PATH ? { executablePath: process.env.CHROME_PATH } : { channel: 'chrome' }),
    args: ['--no-proxy-server', '--autoplay-policy=no-user-gesture-required', '--use-fake-ui-for-media-stream', '--use-fake-device-for-media-stream',
      '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows', '--allow-loopback-in-peer-connection'],
  });
  t.after(() => browser.close());
  return browser;
}

// Opens the client in a new context with the probe loaded, pairs it and waits for the stream.
// `proxyPort` sends the media through an impairment proxy (impair.js) in front of the host.
// `ready` is what counts as the stream being there: 'stamps' (30 readable stamps), 'decoded'
// (30 decoded frames), for a link so slow that the host may shrink the stream, and with it the
// stamps, below what can be read before 30 of them arrive, or 'picture' (30 stamps, or with HEVC 30
// decoded frames: pictureSign in metrics.js).
// `query` is added to the page's address: 'diag' (the page's diagnostic log, see saveDiag), or a
// switch the page reads there, such as 'WS_G50_WATCHDOG=old'; several are joined with &.
// `onPage(page)` is called before the page opens, so a caller can add scripts of its own, and can
// still ask the page what went wrong when this throws.
export async function connect(browser, host, { proxyPort, settings, ready = 'stamps', query = '', onPage } = {}) {
  const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 }, ignoreHTTPSErrors: true });
  const page = await ctx.newPage();
  const errors = [];
  page.on('pageerror', (e) => errors.push(e.message));
  if (settings) {
    await page.addInitScript((s) => {
      try { localStorage.setItem('ws-stream-settings', JSON.stringify(s)); } catch {}
    }, settings);
  }
  await page.addInitScript((c) => { window.__probeConfig = c; }, { mediaPort: host.port, proxyPort });
  await page.addInitScript({ content: await readFile(new URL('./stamp.js', import.meta.url), 'utf8') });
  await page.addInitScript({ content: await readFile(new URL('./probe.js', import.meta.url), 'utf8') });
  await onPage?.(page);
  await page.goto(`https://127.0.0.1:${host.port}/?autoconnect${query ? `&${query}` : ''}`);
  const from = host.out.length;
  host.type('pair');
  await page.click('#pair-start');
  const [, code] = await host.says(/PAIRING CODE (\d+)/, from);
  await page.fill('#pair-code', code);
  await page.click('#pair-confirm');
  if (ready === 'decoded') {
    await page.waitForFunction(async () => ((await window.__probe.stats())?.video?.framesDecoded ?? 0) > 30, null, { timeout: 30000, polling: 250 });
  } else if (ready === 'picture') {
    const seen = () => page.evaluate(async () => {
      const v = (await window.__probe.stats())?.video;
      return { stamped: window.__probe.frames.filter((f) => !f.bad).length, decoded: v?.framesDecoded, codec: v?.codec };
    });
    const enough = ({ stamped, decoded, codec }) => pictureSign({ stamped: stamped > 30 ? stamped : 0, decoded: decoded > 30 ? decoded : 0, codec });
    for (const end = Date.now() + 30000; !enough(await seen()); await sleep(100)) {
      if (Date.now() > end) throw new Error('no picture in 30 s: too few readable stamps, and no HEVC decoded instead');
    }
  } else {
    await page.waitForFunction(() => window.__probe.frames.filter((f) => !f.bad).length > 30, null, { timeout: 30000 });
  }
  return { ctx, page, errors };
}

// Whether a page opened with this `query` keeps its diagnostic log (diagEnabled in js/diag.js).
export function wantsDiag(query) {
  const params = new URLSearchParams(query ?? '');
  return params.has('diag') && params.get('diag') !== '0';
}

// Writes the page's diagnostic log to `file`, through the page's own button: nothing else reaches it.
// The button sits in the collapsed settings panel, so it is not clickable.
export async function saveDiag(page, file) {
  const [download] = await Promise.all([
    page.waitForEvent('download', { timeout: 10000 }),
    page.evaluate(() => document.getElementById('diag-save').click()),
  ]);
  await download.saveAs(file);
}

// Everything the probe has collected so far.
export const collect = (page) => page.evaluate(() => ({ frames: window.__probe.frames, beeps: window.__probe.beeps }));
export const now = (page) => page.evaluate(() => performance.timeOrigin + performance.now());
