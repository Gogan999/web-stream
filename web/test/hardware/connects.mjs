// Scripted connects through the real host, for GOAL-50 C15 (how many of N fail, and why) and E11's
// guardrail (how long a browser that comes back waits for its first picture).
//
//   cargo build --release -p ws-host --example test-host
//   cd web && npm ci
//   node test/hardware/connects.mjs --out ../connects --connects 100
//   node test/hardware/connects.mjs --out ../reconnects --connects 20 --arms "new=;old=|WS_G50_PARK=old"
//   node test/hardware/connects.mjs --summarize ../connects
//
// One round is what a new viewer does: a browser context without any storage opens the page, pairs
// with the code the host shows, and waits for the stream (30 decoded frames, lib/host.js connect). It
// streams for --hold seconds, then the page's own button disconnects it, and after --away seconds
// the same button connects it again, while the host still has that viewer's capture parked (15 s,
// PARK_FOR in crates/host/src/media.rs). Then it disconnects for good, and the next round starts after
// --gap, by default once that park is over, so that every first connect finds a host at rest.
//
// The host is started afresh every --block rounds, with a fresh client Chrome, so a run holds several
// hosts, and with --arms the arms take turns by block (each repetition starts one arm further on). The host's
// limit of five pairings a minute (MAX_STARTS in crates/signaling/src/pairing.rs) is respected: rounds on
// one host start at least 13 s apart, whatever --gap says, or the limit would be counted as failures.
//
// Written to --out: connects.jsonl, one line per attempt as its round ends; and a folder per host,
// <block>-<arm>/, with the host's diagnostic log (ws-diag.log), host.log, conditions.json and gpu.csv
// (common.mjs). A line has the arm, block, round and kind ('connect' or 'reconnect'), `ok`, and:
//   - times in ms from the click that asked for the stream (the Pair button, or Connect), on the page's
//     clock: peerMs (the page has the host's offer), iceMs and connectedMs (the browser's ICE and
//     connection states), firstFrameMs (when the first picture is due on the screen, probe.js). They are
//     all of one connection: the one that worked, or the first if none did;
//   - `video`: what the host's media_start line says it did for video (parked, prewarmed, opened, ...);
//   - for a failure, `stage` (see whyFailed), `detail`, the page's errors and the host's warnings;
//   - `retries`, if the page made more than one connection for the attempt.
// A reconnect worked once its first picture was shown.
//
// What counts as a failure is the first try. When a connection fails, the page asks for another by itself
// (Session.restart in js/session.js), and a viewer only sees a slow start. Such an attempt is `ok: false`
// with `recovered: true`: `stage` and `detail` say how the first connection failed, the times are those of
// the one that worked. The summary counts it as failed, says on a line of its own how many recovered, and
// leaves its times out. The round goes on as after any connect that worked.
//
// `dropped` is something else: the attempt worked, and before it was disconnected the stream ended, or its
// connection was interrupted or made again, though the page may still have been streaming. It isn't
// counted as a failure. After a drop, or a connect that never worked, no reconnect is tried.
//
// It takes the displays over (source.html full screen, so there is always something to send): leave the
// machine alone. Exits 1 if any attempt failed (recovered or not), or a block was cut short
// (its rounds are then missing from the count, and a PROBLEM line says how many).
//
// Options:
//   --out DIR           where the results go (required; must not already hold a connects.jsonl)
//   --connects N        rounds per arm (default 100)
//   --block N           rounds on one host (default 10)
//   --arms LIST         as soak.mjs: "name=<host args>[|ENV=V ...[|<query>]];name2=..." (default "base=")
//   --query Q           added to the client page's address in every round (an arm's own counts where both
//                       set the same thing)
//   --hold S            streaming before each disconnect (default 2)
//   --away S            disconnected before the reconnect (default 3; 0 leaves the reconnect out)
//   --gap S             pause between rounds (default 17)
//   --timeout S         how long a reconnect may take (default 30, what connect() gives its last step)
//   --display N         the host display captured, from 1 (default 2)
//   --host-bin FILE     the host (default target/release/examples/test-host[.exe])
//   --host-arg ARG      an extra host option, repeatable, before the arm's own
//   --settings JSON     client settings merged over {"codec":"h264","minScale":100,"mic":false} and 1080p60
//   --chrome FILE       a Chrome to use instead of the installed Google Chrome
//   --summarize DIR     print the summary of DIR/connects.jsonl and exit
import { appendFileSync, existsSync, readFileSync } from 'node:fs';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { percentile } from '../lib/metrics.js';
import { parseLog } from './diaglog.mjs';
import { armOrder, parseArms, queryFor } from './soak.mjs';

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
// Five pairings a minute are allowed (see the header); this leaves a little room.
const PAIR_EVERY_MS = 13000;

export function parseArgs(argv) {
  const o = { connects: 100, block: 10, arms: 'base=', hold: 2, away: 3, gap: 17, timeout: 30, display: 2, hostArgs: [], settings: {} };
  for (let i = 0; i < argv.length; i++) {
    const [flag, inline] = argv[i].split(/=(.*)/s);
    const val = () => {
      const v = inline ?? argv[++i];
      if (v == null) throw new Error(`${flag} needs a value`);
      return v;
    };
    const number = () => {
      const v = Number(val());
      if (!Number.isFinite(v) || v < 0) throw new Error(`${flag} is a number, 0 or more`);
      return v;
    };
    switch (flag) {
      case '--out': o.out = val(); break;
      case '--connects': o.connects = number(); break;
      case '--block': o.block = number(); break;
      case '--arms': o.arms = val(); break;
      case '--query': o.query = val(); break;
      case '--hold': o.hold = number(); break;
      case '--away': o.away = number(); break;
      case '--gap': o.gap = number(); break;
      case '--timeout': o.timeout = number(); break;
      case '--display': o.display = number(); break;
      case '--host-bin': o.hostBin = val(); break;
      case '--host-arg': o.hostArgs.push(val()); break;
      case '--settings': o.settings = JSON.parse(val()); break;
      case '--chrome': o.chrome = val(); break;
      case '--summarize': o.summarize = val(); break;
      default: throw new Error(`unknown option ${argv[i]}`);
    }
  }
  if (o.summarize) return o;
  if (!o.out) throw new Error('--out DIR is required');
  for (const k of ['connects', 'block']) if (!Number.isInteger(o[k]) || o[k] < 1) throw new Error(`--${k} is a whole number, at least 1`);
  if (!(o.timeout > 0)) throw new Error('--timeout must be more than 0');
  o.armList = parseArms(o.arms);
  return o;
}

// The hosts of a run in order: { arm, block, first, rounds }, `first` being the arm's round number the
// block starts at.
export function blockOrder(o) {
  const blocks = armOrder(o.armList, Math.ceil(o.connects / o.block));
  return blocks.map(({ rep, arm }) => {
    const first = (rep - 1) * o.block + 1;
    return { arm, block: rep, first, rounds: Math.min(o.block, o.connects - first + 1) };
  });
}

// When the attempt that began with the last click on button `id` began.
const clickedAt = (seen, id) => seen?.clicks.findLast((c) => c.id === id)?.t;

// The connections the page made for that attempt, in order: { pc, states, shown }, `pc` being probe.js's
// number for it. More than one means the page retried. The attempt lasts until the next click, and the page
// closes a connection before it makes the next, so a picture is of the latest one.
function connections(seen, id) {
  const at = clickedAt(seen, id);
  if (at == null) return [];
  const end = seen.clicks.find((c) => c.t > at)?.t ?? Infinity;
  const made = seen.states.filter((s) => s.t >= at && s.t < end && s.kind === 'connection' && s.state === 'new');
  return made.map(({ pc, t }, i) => ({
    pc,
    states: seen.states.filter((s) => s.pc === pc),
    shown: seen.shown.filter((x) => x > t && x <= (made[i + 1]?.t ?? end)),
  }));
}

// The times of that attempt, from what readPage saw: those of its last connection, or of the `which`th.
export function stages(seen, id, which = -1) {
  const at = clickedAt(seen, id);
  const one = connections(seen, id).at(which);
  const since = (t) => (t == null ? null : Math.round((t - at) * 10) / 10);
  const reached = (kind, states) => since(one?.states.find((s) => s.kind === kind && states.includes(s.state))?.t);
  return {
    peerMs: reached('connection', ['new']),
    iceMs: reached('ice', ['connected', 'completed']),
    connectedMs: reached('connection', ['connected']),
    firstFrameMs: since(one?.shown[0]),
  };
}

// How far the first try of a failed attempt got: { stage, detail }. The stages, in order: 'host' (it exited),
// 'page' (it can't be asked), 'pairing', 'signaling' (paired, but no offer), 'connection' (an offer, but
// ICE or DTLS didn't finish), 'picture' (connected, and nothing shown) and 'stream' (a first picture,
// then too few). With `recovered` a retry worked, and what the page says now is about that one.
export function whyFailed(seen, id, { hostExit = null, error = '', recovered = false } = {}) {
  if (hostExit != null) return { stage: 'host', detail: `the host exited (${hostExit})` };
  if (!seen) return { stage: 'page', detail: error };
  const [first, ...retries] = connections(seen, id);
  const said = `page says "${seen.status}"`;
  if (!first) {
    const paired = id !== 'pair-confirm' || seen.paired;
    return paired ? { stage: 'signaling', detail: said } : { stage: 'pairing', detail: seen.pairMessage || error };
  }
  const last = (kind) => first.states.findLast((s) => s.kind === kind)?.state ?? 'new';
  const connected = first.states.some((s) => s.kind === 'connection' && s.state === 'connected');
  const stage = !connected ? 'connection' : first.shown.length ? 'stream' : 'picture';
  const detail = [
    // One that connected and was retried anyway failed later: how it ended is the reason then too.
    ...(!connected || retries.length ? [`connection ${last('connection')}, ice ${last('ice')}`] : []),
    ...(stage === 'stream' ? [`${first.shown.length} pictures shown`] : []),
    ...(recovered ? [] : [said]),
  ].join('; ');
  return { stage, detail };
}

// What an attempt's line says of how it went (see the header). `error` is the text of what it threw, null
// when the stream was there in the end. One that needed the page's retry is a failure that recovered.
export function outcome(seen, id, { error = null, hostExit = null } = {}) {
  const retries = Math.max(0, connections(seen, id).length - 1);
  const recovered = error == null && retries > 0;
  const ok = error == null && !recovered;
  return {
    ok, ...(recovered ? { recovered } : {}), ...(retries ? { retries } : {}),
    ...stages(seen, id, error == null ? -1 : 0),
    ...(ok ? {} : whyFailed(seen, id, recovered ? { recovered } : { hostExit, error })),
  };
}

// Why the stream of an attempt that worked isn't what it was, or null: `held` is what the page says after
// --hold, `pc` the connection the attempt ended with. The button alone doesn't tell: it says Disconnect
// all through an interruption and the page's retries.
export function whyDropped(held, id, pc) {
  if (!held) return 'the page is gone';
  if (!held.live) return held.status;
  const own = pc ?? connections(held, id)[0]?.pc;
  const states = held.states.filter((s) => s.kind === 'connection' && s.pc >= own);
  const after = states.slice(states.findIndex((s) => s.pc === own && s.state === 'connected') + 1);
  const bad = after.some((s) => s.pc > own || s.state === 'disconnected' || s.state === 'failed');
  return bad ? `connection ${after.map((s) => s.state).join(', ')}` : null;
}

// Added to the page before it opens: when each button was clicked.
const CLICKS = () => {
  window.__clicks = [];
  addEventListener('click', (e) => {
    const id = e.target.closest?.('button')?.id;
    if (id) window.__clicks.push({ id, t: performance.timeOrigin + e.timeStamp });
  }, true);
};

// In the page: all that outcome() and whyDropped() read.
const PAGE = () => ({
  clicks: window.__clicks,
  states: window.__probe.states,
  shown: window.__probe.frames.map((f) => f.shown),
  status: document.getElementById('status').textContent,
  pairMessage: document.getElementById('pair-msg').textContent,
  // The page turns the button off once the host took the code (main.js).
  paired: window.__clicks.some((c) => c.id === 'pair-confirm') && document.getElementById('pair-confirm').disabled,
  live: document.getElementById('connect').textContent === 'Disconnect',
});
// A page that crashed, or never opened, has nothing to say.
const readPage = (page) => (page ? Promise.race([page.evaluate(PAGE).catch(() => null), sleep(5000).then(() => null)]) : null);

// The toolbar's Connect/Disconnect button. Clicked from inside the page, because the toolbar can be
// hidden while streaming.
const pressConnect = (page) => page.evaluate(() => document.getElementById('connect').click());

// One round. Never throws: what went wrong is in the attempts it returns.
async function round(o, harness, { host, browser, settings, query, diagFile }) {
  const attempts = [];
  const errors = [];
  let page = null;
  // Adds the attempt that began with button `id`, `error` being what it threw, if it did. Returns the
  // connection it ended with, for whyDropped.
  const record = async (kind, id, startedAt, from, error) => {
    const seen = await readPage(page);
    const text = error ? String(error.message ?? error).split('\n')[0] : null;
    const a = { kind, at: new Date(startedAt).toISOString(), ...outcome(seen, id, { error: text, hostExit: host.proc.exitCode }) };
    if (!a.ok) {
      Object.assign(a, {
        ...(error ? { error: text } : {}), pageErrors: errors.slice(0, 5), hostSaid: host.out.slice(from).split(/\r?\n/).filter((l) => /WARN|ERROR/.test(l)).slice(-10),
      });
    }
    // Written by a thread of the host's, a moment later than it happened.
    await sleep(300);
    const until = Date.now();
    const log = parseLog(await readFile(diagFile, 'utf8').catch(() => ''));
    a.video = log.findLast((e) => e.kind === 'media_start' && e.wall >= startedAt && e.wall <= until)?.f.video ?? null;
    attempts.push(a);
    return connections(seen, id).at(-1)?.pc;
  };

  let startedAt = Date.now();
  let from = host.out.length;
  let failed = null;
  try {
    await harness.connect(browser, host, {
      settings, query, ready: 'decoded',
      onPage: async (p) => {
        page = p;
        p.on('pageerror', (e) => errors.push(e.message));
        await p.addInitScript(CLICKS);
      },
    });
  } catch (e) {
    failed = e;
  }
  let pc = await record('connect', 'pair-confirm', startedAt, from, failed);

  // Streams for --hold and disconnects, and notes a stream that dropped meanwhile. One that is still
  // there, or being retried, is disconnected all the same, so that the next round finds the host at rest;
  // for one that ended, the button would connect. Returns whether it held.
  const holdThenLeave = async (id) => {
    await sleep(o.hold * 1000);
    const held = await readPage(page);
    const why = whyDropped(held, id, pc);
    if (why != null) attempts.at(-1).dropped = why;
    if (held?.live) await pressConnect(page);
    return why == null;
  };
  try {
    if (!failed) {
      const left = await holdThenLeave('pair-confirm');
      if (left && o.away > 0) {
        await sleep(o.away * 1000);
        startedAt = Date.now();
        from = host.out.length;
        try {
          const at = await harness.now(page);
          await pressConnect(page);
          await page.waitForFunction((t) => window.__probe.frames.some((f) => f.shown > t), at, { timeout: o.timeout * 1000 });
        } catch (e) {
          failed = e;
        }
        pc = await record('reconnect', 'connect', startedAt, from, failed);
        if (!failed) await holdThenLeave('connect');
      }
    }
  } catch (e) {
    // The page went away between attempts: they are recorded already.
    attempts.at(-1).dropped ??= String(e.message ?? e).split('\n')[0];
  }
  await page?.context().close().catch(() => {});
  return attempts;
}

// The summary's lines for the records of a connects.jsonl: per arm and kind, the first tries that failed, by
// stage, how many of them recovered, and the median and range of each time over the attempts that worked at
// the first try.
export function summaryLines(rows) {
  const out = [];
  const fmt = (xs) => {
    const ys = xs.filter((x) => x != null);
    return ys.length ? `${percentile(ys, 50)} [${Math.min(...ys)}-${Math.max(...ys)}], p95 ${percentile(ys, 95)}` : 'n/a';
  };
  const tally = (xs) => {
    const n = {};
    for (const x of xs) n[x] = (n[x] ?? 0) + 1;
    return Object.entries(n).map(([k, v]) => `${k} ${v}`).join(', ');
  };
  for (const arm of new Set(rows.map((r) => r.arm))) {
    for (const kind of ['connect', 'reconnect']) {
      const all = rows.filter((r) => r.arm === arm && r.kind === kind);
      if (!all.length) continue;
      const bad = all.filter((r) => !r.ok);
      const good = all.filter((r) => r.ok);
      // With none failed, the highest rate of failure that still gives none in this many 5% of the time.
      const bound = bad.length ? '' : ` (under ${(100 * (1 - 0.05 ** (1 / all.length))).toFixed(1)}%, 95% confidence)`;
      out.push(`\n${arm} ${kind}: ${bad.length} of ${all.length} failed${bound}`);
      if (bad.length) out.push(`  failed at: ${tally(bad.map((r) => r.stage))}`);
      const recovered = bad.filter((r) => r.recovered);
      if (recovered.length) out.push(`  of these, worked on the page's own retry: ${recovered.length}`);
      for (const r of bad) out.push(`    block ${r.block} round ${r.round}: ${r.stage}: ${r.detail}${r.recovered ? ' (recovered)' : ''}`);
      const dropped = all.filter((r) => r.dropped);
      if (dropped.length) out.push(`  worked, then dropped: ${dropped.length} (${tally(dropped.map((r) => r.dropped))})`);
      for (const k of ['peerMs', 'iceMs', 'connectedMs', 'firstFrameMs']) out.push(`  ${k.padEnd(14)} ${fmt(good.map((r) => r[k]))}`);
      out.push(`  host's video: ${tally(good.map((r) => r.video ?? 'unknown')) || 'n/a'}`);
    }
  }
  return out;
}

function summarizeDir(dir) {
  const file = join(dir, 'connects.jsonl');
  if (!existsSync(file)) throw new Error(`no connects.jsonl in ${dir}`);
  const rows = readFileSync(file, 'utf8').split(/\r?\n/).filter(Boolean).map((l) => JSON.parse(l));
  console.log(`${rows.length} attempts in ${file}`);
  for (const line of summaryLines(rows)) console.log(line);
  return rows.some((r) => !r.ok) ? 1 : 0;
}

async function main() {
  const o = parseArgs(process.argv.slice(2));
  if (o.summarize) {
    summarizeDir(o.summarize);
    return 0;
  }
  // Both import Playwright, which --summarize and a unit test of the pure parts don't need.
  const harness = { ...await import('../lib/host.js'), ...await import('./common.mjs') };
  const out = resolve(o.out);
  const file = join(out, 'connects.jsonl');
  const hostBin = resolve(o.hostBin ?? harness.defaultHostBin());
  if (!existsSync(hostBin)) throw new Error(`host not found at ${hostBin}: build it (cargo build --release -p ws-host --example test-host) or pass --host-bin`);
  if (existsSync(file)) throw new Error(`${file} exists: pick a new --out so that two runs don't mix`);
  await mkdir(out, { recursive: true });
  const { displays, error } = await harness.listDisplays();
  const positions = displays.filter((d) => d.x != null).map((d) => [d.x, d.y]);
  if (!positions.length) throw new Error(`could not list the displays (${error ?? 'displays.ps1 printed nothing'})`);

  const settings = { resolution: '1080', fps: 60, bitrate: '20000', mouseMode: 'absolute', mic: false, codec: 'h264', minScale: 100, ...o.settings };
  const blocks = blockOrder(o);
  const awake = harness.keepDisplaysAwake();
  const chrome = harness.browsers({ chrome: o.chrome, onProblem: (m) => console.log(`PROBLEM: ${m}`) });
  let endBlock = null;
  let cutShort = 0;
  // As soak.mjs: process.exit skips the finally blocks, so what they stop is stopped here.
  let stopping = false;
  const interrupt = async (signal) => {
    if (stopping) process.exit(130);
    stopping = true;
    console.log(`\ninterrupted (${signal}): closing the windows and the host`);
    setTimeout(() => process.exit(130), 8000);
    await endBlock?.().catch(() => {});
    await chrome.closeAll();
    await awake.stop();
    process.exit(130);
  };
  for (const signal of ['SIGINT', 'SIGTERM', 'SIGBREAK', 'SIGHUP']) process.on(signal, interrupt);

  try {
    for (const [i, [x, y]] of positions.entries()) await chrome.openOn(x, y, 'source.html', `?display=${i}`);
    for (const [b, { arm, block, first, rounds }] of blocks.entries()) {
      const name = `${block}-${arm.name}`;
      const dir = join(out, name);
      const diagFile = join(dir, 'ws-diag.log');
      const env = { ...arm.env, WS_DIAG: diagFile };
      const query = queryFor(o.query, arm);
      const hostArgs = ['--size', '1920x1080', '--fps', '60', '--kbps', '20000', '--codec', 'h264', '--display', String(o.display), ...o.hostArgs, ...arm.args];
      const cond = await harness.startConditions(dir, { harness: 'connects', hostBin, hostArgs, env, block, arm: arm.name, rounds, settings, ...(query ? { query } : {}),
        holdSeconds: o.hold, awaySeconds: o.away, gapSeconds: o.gap });
      const cleanups = [];
      const t = { after: (fn) => cleanups.push(fn) }; // the shape lib/host.js wants
      let host = null, browser = null;
      endBlock = async () => {
        endBlock = null;
        await browser?.close().catch(() => {});
        if (host && host.proc.exitCode == null) {
          const exited = new Promise((r) => host.proc.once('exit', r));
          host.proc.kill();
          await Promise.race([exited, sleep(5000)]);
        }
        for (const fn of cleanups.reverse()) await Promise.resolve().then(fn).catch(() => {});
        if (host) await writeFile(join(dir, 'host.log'), host.out).catch(() => {});
        await cond.finish({ chrome: browser?.version() ?? null }).catch(() => {});
      };
      try {
        // Every LAN address and ICE-TCP, as it runs for real.
        host = await harness.startHost(t, hostArgs, { bin: hostBin, ip: null, iceTcp: true, env });
        browser = await chrome.launch(['--use-fake-device-for-media-stream'], { headless: true });
        for (let r = 0; r < rounds; r++) {
          const startedAt = Date.now();
          const attempts = await round(o, harness, { host, browser, settings, query, diagFile });
          // Cut short by interrupt(), which ends the process: not a failure of the host's.
          if (stopping) await new Promise(() => {});
          for (const a of attempts) {
            appendFileSync(file, `${JSON.stringify({ arm: arm.name, block, round: first + r, ...a })}\n`);
            const picture = `first picture after ${a.firstFrameMs} ms (${a.video ?? 'unknown'})`;
            const failure = `FAILED at ${a.stage}: ${a.detail}${a.recovered ? `; the page's retry worked, ${picture}` : ''}`;
            console.log(`[${b + 1}/${blocks.length}] ${arm.name} ${first + r}/${o.connects} ${a.kind}: ${a.ok ? picture : failure}${a.dropped != null ? `; then dropped: ${a.dropped}` : ''}`);
          }
          // Without its host or browser, the rest would only fail for the same reason.
          const gone = host.proc.exitCode != null ? `the host exited (${host.proc.exitCode})` : browser.isConnected() ? null : 'the client browser is gone';
          if (gone) {
            cutShort++;
            console.log(`PROBLEM: ${gone}; the block's other ${rounds - r - 1} rounds are left out`);
            break;
          }
          if (r < rounds - 1) await sleep(Math.max(o.gap * 1000, startedAt + PAIR_EVERY_MS - Date.now()));
        }
      } catch (e) {
        // The host or the browser didn't start: the other blocks can still say something.
        if (stopping) await new Promise(() => {});
        cutShort++;
        console.log(`PROBLEM: block ${name} did not run: ${e.message}`);
      } finally {
        await endBlock?.();
      }
    }
  } finally {
    await chrome.closeAll();
    await awake.stop();
  }
  console.log('');
  const failed = existsSync(file) ? summarizeDir(out) : 1;
  return failed || (cutShort ? 1 : 0);
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  try {
    process.exit(await main());
  } catch (e) {
    console.error(e.stack ?? e);
    process.exit(1);
  }
}
