// One command that checks the real host on a real Windows PC (or any machine with the host built
// and displays attached): video, display switching, game audio, input injection, the mic, and
// the same again with the GPU under load. Writes a JSON report and prints a summary.
//
//   cargo build --release -p ws-host --example test-host
//   cd web && npm ci
//   node test/hardware/run.mjs --displays "0,0;2560,0" --gpu-load
//
// How it works: for each display a Chrome window is opened full screen on it (source.html): it
// draws a stamp (capture time, display, frame index) over moving noise and beeps at the top of
// every Unix second. The host streams those displays, a second Chrome (headless) is the client,
// reads the stamps in what it receives (lib/probe.js), and sends mouse and keys, which the page
// on the streamed display records when the host injects them. The mic path plays the client's
// fake microphone into the host's virtual cable, and a third page listens on the cable's other
// end. It moves the real mouse pointer and steals the displays for the length of the run
// (a minute or two), so leave the machine alone. Windows Firewall may ask about test-host.exe the
// first time: Cancel is fine, everything runs on this machine.
//
// Options:
//   --host-bin FILE     the host (default target/release/examples/test-host[.exe])
//   --host-arg ARG      an extra host option, repeatable (e.g. --host-arg --display --host-arg 1)
//   --displays "x,y;..." top-left corner of each display in desktop coordinates, in the order the
//                       host lists them (default "0,0": one display). The host's own log line
//                       "streaming display=..." and Windows' display settings show them.
//   --size WxH --fps N --kbps N   what the client asks for (default 1920x1080 60 20000)
//   --seconds N         length of each steady measurement (default 20)
//   --gpu-load          repeat the measurements with a heavy shader running on --load-at
//   --load-at "x,y"     where the small load window goes (default: low on the right of the last display)
//   --skip LIST         comma list of: switch,input,mic,audio
//   --chrome FILE       a Chrome to use instead of the installed Google Chrome
//   --report FILE       where the JSON goes (default hardware-report.json)
//   --headed-client     run the client Chrome with a window (hardware decode as a real user has it)
//                       instead of headless; it opens small, low on the left of the first display
//   --settings JSON     client settings merged over the defaults below, e.g. '{"codec":"h264","minScale":100}'
//                       (without a codec the host picks one from what the browser decodes, and can change it)
//   --query Q           added to the client page's address, e.g. 'WS_G50_WATCHDOG=old'. With diag in it,
//                       the page's log is saved beside the report, as <report>.client-diag.log
//   --latency-keys N    press N more keys in the input phase, for enough input latency samples (see below).
//                       Default 0, so that a run keeps the timing of the stored baselines
//   --synthetic[=N]     development: stream the host's synthetic source (needs a host built with
//                       --features synthetic) and skip the pages, input and mic
//
// Several runs, to compare settings:
//   --arms LIST         named settings, as soak.mjs takes them: "name=<host args>[|ENV=V ...[|<query>]];..."
//                       e.g. "new=;old=|WS_G50_PASSES=old WS_G50_PACER=old". Every other option here goes
//                       to each run; an arm's host args come after --host-arg's, and where its query and
//                       --query set the same thing, the arm's counts
//   --out DIR           where the runs go (required with --arms; must not already hold a runs.jsonl)
//   --runs N            repetitions of the whole list (default 1)
//   --gap S             pause between runs, for the GPU to settle (default 10)
// Each run is this program again, started without these four, with the arm's environment. Every
// repetition starts one arm further on, so that no arm always goes first. DIR gets a folder per run,
// <rep>-<arm>/, with report.json, the host's diagnostic log (ws-diag.log, unless the arm sets WS_DIAG),
// conditions.json and gpu.csv (common.mjs), and runs.jsonl: one line per run, written as it ends, with the
// arm, its settings, the exit code, the problems and the report's phases. A run that failed has its
// line too, and the next one starts. The displays are held on until the last run ends.
//
// The input phase also times the clicks and keys (B6, inputLatency), from the client browser's event to
// the page on the streamed display. Both are on this PC, so no real network is in it. The phase itself has one
// click and two keys, too few for a percentile: --latency-keys 20 adds enough, and about 1.5 s to the run
// before the mic and later phases. Compare such a run only with others that had the same.
//
// Importing this file runs nothing: resources.mjs uses runArms, and test/unit/run.test.js the pure parts.
import { appendFile, mkdir, readFile, writeFile } from 'node:fs/promises';
import { execSync, spawn } from 'node:child_process';
import { existsSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { percentile, pictureSign, summarize } from '../lib/metrics.js';
import { armOrder, parseArms, queryFor } from './soak.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const repo = resolve(here, '../../..');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// The options of a call with --arms that its runs don't get: runArgs is the command line without them.
export const ARMS_OPTIONS = ['--arms', '--out', '--runs', '--gap'];

export function parseArgs(argv) {
  const o = { runArgs: [], hostArgs: [], displays: '0,0', size: '1920x1080', fps: 60, kbps: 20000, seconds: 20, gpuLoad: false, skip: [], latencyKeys: 0, report: 'hardware-report.json' };
  for (let i = 0; i < argv.length; i++) {
    const first = i;
    const [flag, inline] = argv[i].split(/=(.*)/s);
    const val = () => inline ?? argv[++i];
    switch (flag) {
      case '--host-bin': o.hostBin = val(); break;
      case '--host-arg': o.hostArgs.push(val()); break;
      case '--displays': o.displays = val(); break;
      case '--size': o.size = val(); break;
      case '--fps': o.fps = Number(val()); break;
      case '--kbps': o.kbps = Number(val()); break;
      case '--seconds': o.seconds = Number(val()); break;
      case '--gpu-load': o.gpuLoad = true; break;
      case '--load-at': o.loadAt = val(); break;
      case '--skip': o.skip = val().split(','); break;
      case '--chrome': o.chrome = val(); break;
      case '--report': o.report = val(); break;
      case '--settings': o.settings = JSON.parse(val()); break;
      case '--headed-client': o.headedClient = true; break;
      case '--latency-keys': o.latencyKeys = Number(val()); break;
      case '--synthetic': o.synthetic = Number(inline || 2); break;
      case '--query': o.query = val(); break;
      case '--arms': o.arms = val(); break;
      case '--out': o.out = val(); break;
      case '--runs': o.runs = Number(val()); break;
      case '--gap': o.gap = Number(val()); break;
      default: throw new Error(`unknown option ${argv[i]}`);
    }
    if (!ARMS_OPTIONS.includes(flag)) o.runArgs.push(...argv.slice(first, i + 1));
  }
  if (o.arms == null && [o.out, o.runs, o.gap].some((v) => v != null)) throw new Error('--out, --runs and --gap go with --arms');
  if (o.arms != null) {
    if (!o.out) throw new Error('--arms needs --out DIR');
    if (o.runs != null && !(Number.isInteger(o.runs) && o.runs >= 1)) throw new Error('--runs is a whole number, at least 1');
    if (o.gap != null && !(o.gap >= 0)) throw new Error('--gap is a number of seconds');
    o.armList = parseArms(o.arms);
  }
  if (!(Number.isInteger(o.latencyKeys) && o.latencyKeys >= 0)) throw new Error('--latency-keys is a whole number, 0 or more');
  const [w, h] = o.size.split('x').map(Number);
  if (!w || !h) throw new Error('--size is WxH');
  o.height = h;
  o.positions = o.displays.split(';').map((p) => p.split(',').map(Number));
  if (o.positions.some((p) => p.length !== 2 || p.some(Number.isNaN))) throw new Error('--displays is "x,y;x,y"');
  return o;
}

// Set by main(): Playwright and what lib/host.js exports are loaded for a run only, so that the unit tests
// work without them.
let chromium, collect, connect, now, saveDiag, startHost, wantsDiag;
let opts, report;
const cleanups = [];
const t = { after: (fn) => cleanups.push(fn) }; // the shape lib/host.js wants
const problem = (msg) => { report.problems.push(msg); console.log(`PROBLEM: ${msg}`); };
const say = (msg) => console.log(msg);

async function launch(extraArgs = [], { headless = false } = {}) {
  const browser = await chromium.launch({
    ...(opts.chrome ? { executablePath: opts.chrome } : { channel: 'chrome' }),
    headless,
    args: ['--no-proxy-server', '--autoplay-policy=no-user-gesture-required', '--use-fake-ui-for-media-stream',
      '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows',
      '--disable-infobars', '--no-first-run', ...extraArgs],
  });
  cleanups.push(() => browser.close().catch(() => {}));
  return browser;
}

// A full-screen Chrome on the display whose top-left corner is (x, y), showing `page` of this folder.
// `fullscreen: false` leaves a small window at (x, y) instead (the load page, which must not hide a
// source page's stamp).
async function openOn(x, y, file, query = '', { fullscreen = true } = {}) {
  const browser = await launch([`--window-position=${x},${y}`, '--window-size=800,600', ...(fullscreen ? ['--kiosk'] : [])]);
  const ctx = await browser.newContext({ viewport: null });
  const page = await ctx.newPage();
  page.on('pageerror', (e) => problem(`${file}: ${e.message}`));
  await page.goto(`${pathToFileURL(resolve(here, file)).href}${query}`);
  if (!fullscreen) return page;
  // --kiosk under Playwright leaves an ordinary window with borders (2544x1345 on a 2560x1440
  // display), so the stamp sits off the capture's top-left and no frame decodes. Ask for real full
  // screen, on the display the window was placed on.
  const cdp = await ctx.newCDPSession(page);
  const { windowId } = await cdp.send('Browser.getWindowForTarget');
  await cdp.send('Browser.setWindowBounds', { windowId, bounds: { windowState: 'fullscreen' } });
  await sleep(1000);
  return page;
}

// The browser's own video figures between two readings of probe.js's stats(), `secs` apart: all over that
// time only. jitterBufferMs and decodeMsPerFrame are null when no frame came out in it.
export function videoFigures(v0, v1, secs) {
  const grew = (k) => v1[k] - v0[k];
  const meanMs = (sum, count, digits) => (grew(count) > 0 && Number.isFinite(grew(sum)) ? +((grew(sum) / grew(count)) * 1000).toFixed(digits) : null);
  return {
    receivedFps: +(grew('framesDecoded') / secs).toFixed(1),
    receivedMbps: +((grew('bytesReceived') * 8) / secs / 1e6).toFixed(2),
    framesDecoded: grew('framesDecoded'),
    framesDropped: grew('framesDropped'),
    freezeCount: grew('freezeCount'),
    packetsLost: grew('packetsLost'),
    keyFrames: grew('keyFramesDecoded'),
    decoder: v1.decoderImplementation,
    codec: v1.codec ?? null,
    decodeMsPerFrame: meanMs('totalDecodeTime', 'framesDecoded', 2),
    jitterBufferMs: meanMs('jitterBufferDelay', 'jitterBufferEmittedCount', 1),
  };
}

// Which of --displays is streamed, from 0: what the stamps say, or where none can be read, the display the
// host last said it streams. Its ids start at 1, and --displays is in its order.
export function streamedDisplay(steady, hostOut, count) {
  const said = [...hostOut.matchAll(/streaming display=(\d+) config=/g)].at(-1)?.[1];
  const at = steady.displays[0] ?? (said ? said - 1 : 0);
  return at < count ? at : 0;
}

// Steady measurement of the client's stream: the stamps (latency, freezes, which display) and the
// browser's own counters (what it decoded, dropped, lost), over `ms`.
async function measure(client, ms) {
  const before = await client.evaluate(() => window.__probe.stats());
  const from = await now(client);
  await sleep(ms);
  const to = await now(client);
  const after = await client.evaluate(() => window.__probe.stats());
  const s = summarize(await collect(client), from, to);
  const video = videoFigures(before.video, after.video, (to - from) / 1000);
  return {
    ...s,
    // What showed that there was a picture. With 'decoded' none of the stamp figures above are real.
    picture: pictureSign({ stamped: s.frames, decoded: video.framesDecoded, codec: video.codec }),
    // Wall-clock span measured (ms since the epoch, this PC's clock), so host logs can be cut to it.
    window: [Math.round(from), Math.round(to)],
    ...video,
    rttMs: after.rttMs,
  };
}

// Switches the client through `order` (display ids) and times each switch from the click to the
// first frame stamped with the new display.
async function switching(client, order) {
  const out = [];
  // `order` holds display positions (the order of --displays, and the number the stamp carries); the
  // dropdown's values are the host's display ids, which start at 1.
  const values = await client.evaluate(() => [...document.getElementById('display').options].map((o) => o.value));
  for (const id of order) {
    const at = await now(client);
    // Set the value the way a pick does; the select sits in the collapsed settings panel, so it is not clickable.
    await client.evaluate((v) => {
      const s = document.getElementById('display');
      s.value = v;
      s.dispatchEvent(new Event('change'));
    }, values[id]);
    try {
      await client.waitForFunction(([id, at]) => window.__probe.frames.some((f) => f.display === id && f.shown > at), [id, at], { timeout: 10000 });
    } catch {
      problem(`display ${id} never showed after selecting it`);
      out.push({ to: id, switchMs: null });
      continue;
    }
    await sleep(1500);
    const data = await collect(client);
    const first = data.frames.find((f) => f.display === id && f.shown > at);
    const after = summarize(data, first.shown, first.shown + 1500);
    out.push({ to: id, switchMs: Math.round(first.shown - at), mixed: after.displays.length > 1, fps: after.fps, freezes: after.freezes, longestFreezeMs: after.longestFreezeMs });
  }
  return out;
}

function hostExe() {
  const exe = opts.hostBin ?? resolve(repo, 'target/release/examples', process.platform === 'win32' ? 'test-host.exe' : 'test-host');
  if (!existsSync(exe)) throw new Error(`host not found at ${exe}: build it (cargo build --release -p ws-host --example test-host) or pass --host-bin`);
  return exe;
}

// The runs of a call with --arms, in order. `own(dir)` is what the harness itself gives the run in `dir`:
// `args`, which come last because the last of a repeated option counts, and `env`, which the arm's own
// environment wins over.
export function armRuns(o, own) {
  return armOrder(o.armList, o.runs ?? 1).map(({ rep, arm }) => {
    const name = `${rep}-${arm.name}`;
    const dir = join(resolve(o.out), name);
    const query = queryFor(o.query, arm);
    const { args, env = {} } = own(dir);
    return {
      rep, arm, name, dir, query, env: { ...env, ...arm.env },
      args: [...o.runArgs, ...arm.args.map((a) => `--host-arg=${a}`), ...(query ? [`--query=${query}`] : []), ...args],
    };
  });
}

// --arms, for this harness and resources.mjs: every run in turn, each `script` started again as a child
// of this process, and a line for it in runs.jsonl (see the header). `own` is armRuns'; `begin(run, awake)`
// may record conditions beside the run, as startConditions does; `report` is the file in the run's folder
// that `figures` turns into the line's own fields. Returns the exit code.
export async function runArms(o, { script, own, begin = async () => null, report: file, figures, keepAwake = true }) {
  const out = resolve(o.out);
  const lines = join(out, 'runs.jsonl');
  if (existsSync(lines)) throw new Error(`${lines} exists: pick a new --out so that runs of two calls don't mix`);
  const runs = armRuns(o, own);
  await mkdir(out, { recursive: true });

  // common.mjs imports Playwright, which the unit tests do without.
  const awake = keepAwake ? (await import('./common.mjs')).keepDisplaysAwake() : null;
  let child = null, exited = null, cond = null, stopping = false;
  // Ctrl+C reaches the run too (it shares this console), and it needs a moment to stop its samplers,
  // host and browsers; the children without a console are stopped here. A second signal exits at once.
  const interrupt = async (signal) => {
    if (stopping) process.exit(130);
    stopping = true;
    say(`\ninterrupted (${signal})`);
    await Promise.race([exited, sleep(15000)]);
    if (child && child.exitCode == null) child.kill();
    await cond?.finish().catch(() => {});
    await awake?.stop();
    process.exit(130);
  };
  for (const signal of ['SIGINT', 'SIGTERM', 'SIGBREAK', 'SIGHUP']) process.on(signal, interrupt);

  let failures = 0;
  for (const [i, run] of runs.entries()) {
    const { rep, arm, name, dir, query, env, args } = run;
    say(`\n[${i + 1}/${runs.length}] ${name}`);
    cond = await begin(run, awake);
    if (stopping) return new Promise(() => {}); // interrupt() ends the process: start nothing more
    const startedAt = new Date().toISOString();
    child = spawn(process.execPath, [script, ...args], { stdio: 'inherit', env: { ...process.env, ...env } });
    exited = new Promise((r) => {
      child.once('exit', (code, signal) => r(code ?? signal));
      child.once('error', (e) => r(String(e.message ?? e)));
    });
    const exit = await exited;
    if (stopping) return new Promise(() => {});
    await cond?.finish();
    cond = null;
    const result = await readFile(join(dir, file), 'utf8').then(JSON.parse).catch(() => null);
    if (exit !== 0) failures++;
    await appendFile(lines, `${JSON.stringify({
      rep, arm: arm.name, hostArgs: arm.args, env: arm.env, ...(query ? { query } : {}), dir: name, startedAt, finishedAt: new Date().toISOString(), exit,
      ...(result ? figures(result) : { problems: ['no report'] }),
    })}\n`);
    if (i < runs.length - 1) await sleep((o.gap ?? 10) * 1000);
  }
  await awake?.stop();
  say(`\n${runs.length} runs, ${failures} with problems: ${lines}`);
  return failures ? 1 : 0;
}

// Input latency (B6), from what probe.js saw leave the client page and what source.html received:
//   clientMs  the browser's event to the send in the page
//   hostMs    the send to the event in the page on the streamed display: network, host, SendInput,
//             Windows, and the wait for that page, which draws a busy picture, to take the event
//   totalMs   the two together
// Both clocks are Date.now(), so a figure is good to about a millisecond. The messages carry no number, so
// each is paired with an event by order alone. That holds only when every one arrived and nobody else touched
// the mouse or keyboard: a type whose counts differ is left out and listed in `unmatched`.
export function inputLatency(sends, events) {
  const pairs = [];
  const unmatched = {};
  for (const [type, kind, down] of [['mousedown', 'button', true], ['mouseup', 'button', false], ['keydown', 'key', true], ['keyup', 'key', false]]) {
    const left = sends.filter((s) => s.kind === kind && s.down === down);
    const came = events.filter((e) => e.type === type);
    if (left.length !== came.length) unmatched[type] = { sent: left.length, arrived: came.length };
    else for (const [i, s] of left.entries()) pairs.push({ client: s.age, host: came[i].t - s.t });
  }
  const figures = (xs) => {
    const ys = xs.filter((x) => x != null).map((x) => Math.round(x * 10) / 10);
    return { n: ys.length, p50: percentile(ys, 50), p95: percentile(ys, 95), max: percentile(ys, 100) };
  };
  return {
    clientMs: figures(pairs.map((p) => p.client)), hostMs: figures(pairs.map((p) => p.host)),
    totalMs: figures(pairs.map((p) => (p.client == null ? null : p.client + p.host))), unmatched,
  };
}

async function run() {
  const synthetic = opts.synthetic != null;
  const exe = hostExe();
  const [w, h] = opts.size.split('x').map(Number);
  const hostArgs = ['--size', opts.size, '--fps', String(opts.fps), '--kbps', String(opts.kbps), ...(synthetic ? [`--synthetic=${opts.synthetic}`] : []), ...opts.hostArgs];

  // 1. Source pages on every display, first, so there is something to capture.
  const sources = [];
  if (!synthetic) {
    for (const [i, [x, y]] of opts.positions.entries()) sources.push(await openOn(x, y, 'source.html', `?display=${i}`));
    await sources[0].evaluate(() => window.__startAudio());
    await sleep(1000);
  }

  // 2. The host (every LAN address, as it runs for real) and the client.
  const host = await startHost(t, hostArgs, { bin: exe, ip: null, iceTcp: true });
  report.hostArgs = hostArgs;
  const [x0, y0] = opts.positions[0];
  const clientBrowser = opts.headedClient
    ? await launch(['--use-fake-device-for-media-stream', `--window-position=${x0},${y0 + 900}`, '--window-size=640,400'])
    : await launch(['--use-fake-device-for-media-stream'], { headless: true });
  const settings = { resolution: String(opts.height), fps: opts.fps, bitrate: String(opts.kbps), mouseMode: 'absolute', mic: false, ...opts.settings };
  const { page: client, errors } = await connect(clientBrowser, host, { settings, query: opts.query, ready: 'picture' });
  const [, config] = host.out.match(/streaming display=\d+ config=(.*)/) ?? [];
  report.streamingConfig = config ?? null;
  say(`connected; host says: ${config ?? '(no streaming line yet)'}`);
  await sleep(3000);

  // 3. Steady video and audio.
  say(`measuring ${opts.seconds} s of steady stream...`);
  const steady = await measure(client, opts.seconds * 1000);
  report.phases.steady = steady;
  say(`  ${steady.receivedFps} fps received, ${steady.receivedMbps} Mb/s, latency p50 ${steady.latencyMs.p50} / p95 ${steady.latencyMs.p95} ms, ${steady.freezes} freezes, size ${steady.size}, decode ${steady.decodeMsPerFrame} ms a frame`);
  if (!steady.picture) problem('no readable frames: is the source page on the streamed display, fullscreen?');
  else if (steady.picture === 'decoded') say(`  no stamp could be read in the HEVC picture: only the browser's own figures count (${steady.freezeCount} freezes)`);
  // The streamed display here, and again after the switching below.
  const ids = Array.from({ length: synthetic ? opts.synthetic : opts.positions.length }, (_, i) => i);
  const start = streamedDisplay(steady, host.out, ids.length);
  if (!opts.skip.includes('audio') && !synthetic) {
    if (steady.beeps < 3) problem(`heard ${steady.beeps} beeps in ${opts.seconds} s of game audio (is there a default output device?)`);
    else say(`  audio: ${steady.beeps} beeps, ${steady.audioLatencyMs.p50} ms late, sound ${steady.avOffsetMs} ms behind the picture`);
  }

  // 4. Display switching.
  let switchOrder = [1, 0, 1, 0];
  if (!opts.skip.includes('switch') && ids.length > 1) {
    // Away from the display the stream started on and back, twice, so the later phases measure
    // the same display as the steady one (--host-arg --display picks it).
    const other = ids.find((i) => i !== start);
    switchOrder = [other, start, other, start];
    report.phases.switch = await switching(client, switchOrder);
    say(`display switches: ${report.phases.switch.map((s) => `${s.to}:${s.switchMs}ms${s.mixed ? ' MIXED' : ''}`).join(' ')}`);
  } else if (!opts.skip.includes('switch')) {
    say('display switching skipped: only one display in --displays');
  }

  // 5. Input: mouse and keys from the client, as the page on the streamed display sees them.
  if (!opts.skip.includes('input') && !synthetic) {
    const target = sources[start];
    await sleep(1500);
    await target.evaluate(() => { window.__events.length = 0; });
    const sentBefore = await client.evaluate(() => window.__probe.sends.length);
    const box = await client.locator('#video').boundingBox();
    await client.mouse.move(box.x + box.width * 0.2, box.y + box.height * 0.5);
    await client.mouse.move(box.x + box.width * 0.8, box.y + box.height * 0.6, { steps: 40 });
    await client.mouse.down(); await client.mouse.up();
    await client.keyboard.press('q'); await client.keyboard.press('w');
    await client.mouse.wheel(0, 120);
    await sleep(1500);
    const events = await target.evaluate(() => ({ events: window.__events, last: window.__lastMove }));
    const count = (type) => events.events.filter((e) => e.type === type).length;
    const keys = new Set(events.events.filter((e) => e.type === 'keydown').map((e) => e.code));
    report.phases.input = { mousemoves: events.last?.moves ?? 0, mousedown: count('mousedown'), mouseup: count('mouseup'), wheel: count('wheel'), keys: [...keys], lastMove: events.last };
    say(`input: ${report.phases.input.mousemoves} mouse moves, ${report.phases.input.mousedown} clicks, keys ${[...keys].join(',') || 'none'}, ${report.phases.input.wheel} wheel`);
    if (!report.phases.input.mousemoves) problem(`no mouse movement reached the page on display ${start} (is it under another window?)`);
    if (!report.phases.input.mousedown) problem('no mouse click reached the page');
    if (!keys.has('KeyQ') || !keys.has('KeyW')) problem(`keys did not reach the page (got ${[...keys].join(',') || 'none'})`);
    else {
      // More of the key that is known to land on this page, for enough samples (B6). Only when asked for:
      // it delays every later phase.
      for (let i = 0; i < opts.latencyKeys; i++) {
        await client.keyboard.press('w');
        await sleep(50);
      }
      if (opts.latencyKeys) await sleep(500);
      const sends = await client.evaluate((n) => window.__probe.sends.slice(n), sentBefore);
      const latency = report.phases.input.latency = inputLatency(sends, await target.evaluate(() => window.__events));
      say(`  input latency p50 ${latency.totalMs.p50} / p95 ${latency.totalMs.p95} ms over ${latency.totalMs.n} clicks and keys (${latency.hostMs.p50} ms of it after the send)`);
      for (const [type, c] of Object.entries(latency.unmatched)) say(`  ${type} left out: ${c.sent} sent, ${c.arrived} arrived`);
    }
  }

  // 6. Mic: the client's fake microphone into the host's virtual cable, listened to at its other end.
  if (!opts.skip.includes('mic') && !synthetic) {
    const listenBrowser = await launch([], { headless: true });
    const lctx = await listenBrowser.newContext();
    const listen = await lctx.newPage();
    await listen.goto(`${pathToFileURL(resolve(here, 'mic-listen.html')).href}`);
    await listen.waitForFunction(() => window.__mic.state !== 'starting', null, { timeout: 15000 });
    const state = await listen.evaluate(() => window.__mic.state);
    if (state !== 'listening') {
      report.phases.mic = { state };
      say(`mic skipped: listener ${state} (install VB-CABLE, or the host has no virtual mic device)`);
    } else {
      await client.click('#more-toggle').catch(() => {});
      if (!(await client.isChecked('#mic'))) await client.evaluate(() => document.getElementById('mic').click());
      await sleep(8000);
      const mic = await listen.evaluate(() => window.__mic);
      const peak = Math.max(0, ...mic.levels);
      report.phases.mic = { state, device: mic.device, peakPerSecond: mic.levels, peak, hostSaid: (host.out.match(/mic playback started[^\n]*/) ?? [null])[0] };
      say(`mic: peak ${peak} on "${mic.device}"`);
      if (peak < 0.02) problem('nothing came out of the virtual cable while the browser mic was on');
      await client.evaluate(() => { if (document.getElementById('mic').checked) document.getElementById('mic').click(); });
    }
  }

  // 7. The same under GPU load.
  if (opts.gpuLoad) {
    // A small window low on the last display: load.html renders at a fixed big size whatever the window
    // is, so the GPU is as busy as full screen, and the stamp rows at the top of that display's source
    // page stay visible.
    const last = opts.positions.at(-1);
    const [lx, ly] = opts.loadAt ? opts.loadAt.split(',').map(Number) : [last[0] + 1700, last[1] + 700];
    const load = await openOn(lx, ly, 'load.html', '', { fullscreen: false });
    await sleep(4000);
    const gpu = () => { try { return execSync('nvidia-smi --query-gpu=utilization.gpu,utilization.encoder,clocks.sm --format=csv,noheader,nounits').toString().trim().split(/,\s*/).map(Number); } catch { return null; } };
    const [gpuUtil, encUtil, smMhz] = gpu() ?? [];
    report.gpuBeforeMeasure = { utilPct: gpuUtil, nvencPct: encUtil, smMhz };
    say(`GPU: ${gpuUtil ?? '?'}% busy, NVENC ${encUtil ?? '?'}%, ${smMhz ?? '?'} MHz`);
    if (gpuUtil != null && gpuUtil < 80) problem(`the load only kept the GPU ${gpuUtil}% busy: raise it with load.html?heavy=N`);
    say(`GPU load running (${await load.evaluate(() => window.__loadFrames)} frames so far); measuring...`);
    report.phases.loaded = await measure(client, opts.seconds * 1000);
    const l = report.phases.loaded;
    say(`  under load: ${l.receivedFps} fps, latency p50 ${l.latencyMs.p50} / p95 ${l.latencyMs.p95} ms, ${l.freezes} freezes, ${l.framesDropped} dropped`);
    if (!opts.skip.includes('switch') && ids.length > 1) {
      report.phases.loadedSwitch = await switching(client, switchOrder);
      say(`display switches under load: ${report.phases.loadedSwitch.map((s) => `${s.to}:${s.switchMs}ms`).join(' ')}`);
    }
    await load.context().browser().close().catch(() => {});
  }

  if (wantsDiag(opts.query)) {
    const file = `${resolve(opts.report).replace(/\.json$/i, '')}.client-diag.log`;
    await mkdir(dirname(file), { recursive: true });
    await saveDiag(client, file).catch((e) => problem(`the client's diag log was not saved: ${e.message}`));
  }
  if (errors.length) problem(`client page errors: ${errors.join('; ')}`);
  report.hostLog = host.out.split('\n').filter((l) => /WARN|ERROR/.test(l)).slice(0, 40);
  for (const l of report.hostLog) if (/ERROR/.test(l)) problem(`host: ${l.trim()}`);
}

async function main() {
  opts = parseArgs(process.argv.slice(2));
  if (opts.arms != null) {
    const hostBin = hostExe();
    const { startConditions } = await import('./common.mjs');
    return runArms(opts, {
      script: fileURLToPath(import.meta.url),
      own: (dir) => ({ args: [`--report=${join(dir, 'report.json')}`], env: { WS_DIAG: join(dir, 'ws-diag.log') } }),
      begin: ({ rep, arm, dir, args, env }, awake) => startConditions(dir, {
        harness: 'run', hostBin, hostArgs: [...opts.hostArgs, ...arm.args], env, rep, arm: arm.name, args, keepAwake: awake.active,
      }),
      report: 'report.json',
      figures: (r) => ({ problems: r.problems, streamingConfig: r.streamingConfig ?? null, gpuBeforeMeasure: r.gpuBeforeMeasure ?? null, phases: r.phases }),
    });
  }
  ({ chromium } = await import('playwright'));
  ({ collect, connect, now, saveDiag, startHost, wantsDiag } = await import('../lib/host.js'));
  const { runArgs, ...options } = opts;
  report = { startedAt: new Date().toISOString(), options, problems: [], phases: {} };

  let failed = false;
  try {
    await run();
  } catch (e) {
    failed = true;
    problem(`run aborted: ${e.stack ?? e}`);
  }
  report.finishedAt = new Date().toISOString();
  await mkdir(dirname(resolve(opts.report)), { recursive: true });
  await writeFile(opts.report, JSON.stringify(report, null, 2));
  say(`\nreport: ${resolve(opts.report)}`);
  say(report.problems.length ? `${report.problems.length} problem(s):\n- ${report.problems.join('\n- ')}` : 'no problems found');
  for (const fn of cleanups.reverse()) await Promise.resolve(fn()).catch(() => {});
  return failed || report.problems.length ? 1 : 0;
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  process.exit(await main().catch((e) => {
    console.error(e.stack ?? e);
    return 1;
  }));
}
