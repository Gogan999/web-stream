// Host resource use per state, for GOAL-50 (metrics E1 CPU, E2 memory and threads, E3 encodes per
// second, E9 audio packets per second, E12 wakeups, E15 static wire bitrate): runs the test host,
// walks it through four states and samples the host's own processes in each, by PID.
//
//   cargo build --release -p ws-host --example test-host
//   cd web && npm ci
//   node test/hardware/resources.mjs --out ../.claude/work/goal50/evidence/E-head/resources --runs 3
//
// The states, in this order in every run, each sampled for --minutes:
//   noclient  the host just started, nobody connected (after a --settle wait)
//   static    one client connected, every display showing static.html (a still picture, so the
//             host only sends idle repeats), after a --settle wait
//   motion    the same client, every display showing source.html (animated), after a --settle wait
//   parked    from the moment the client's page is closed (a disconnect): the host keeps capture
//             and audio running for 15 s (PARK_FOR, crates/host/src/media.rs:264, set up at
//             :806-830), then stops them. The first 20 s are also reported second by second.
// A run starts a fresh host (so "noclient" is a host that has never had a client) and stops it
// after "parked". The pages are full-screen Chrome windows on every display that displays.ps1
// lists, so the run takes over the screens for its whole length: leave the machine alone.
//
// What is sampled, every second, per host process:
//   - Windows performance counters (one long-running PowerShell child per state, killed at the end
//     of the state): % Processor Time (as % of one core: the Process counter is summed over cores),
//     Private Bytes, Working Set, Thread Count, Handle Count, IO Data Bytes/sec. Instances
//     are matched by their "ID Process" counter, not by name: Windows names same-image instances test-host,
//     test-host#1, ... and renumbers them as processes come and go, so a name can point at another
//     process from one sample to the next. Get-Process can't stand in: it can't read the SYSTEM
//     service's processes, and this harness should work the same way on them.
//   - Every ~10 s, each host thread's running total of context switches (E12's wakeups), written raw
//     to threads.csv by process and thread ID. The rate is summed here over the threads present in
//     two readings in a row (threadRates below), and the threads that appeared or vanished between
//     them are counted: their switches in that time are in no rate, so a state with many of them
//     has a rate that reads low, and says so.
//   - The host's diag log (WS_DIAG, one per run): frames encoded and how many were idle repeats
//     (`frame ... repeat=true`), frames handed to the transport (`send`), and a count of every
//     other line kind (holds, keyframe causes, losses), per state.
//   - The client's getStats (static and motion): video and audio packets and bytes received, and
//     the transport's bytes received (the wire bitrate, E15: payload, RTP headers, RTCP, DTLS and
//     SCTP, but not UDP/IP headers).
//   - nvidia-smi every 500 ms (GPU, encoder and decoder utilisation, clocks, P-state, memory). The
//     headless client decodes on the same GPU, so in static and motion this is host plus client.
//
// Output, under --out:
//   r<N>/conditions.json   run conditions (GOAL-50 R4): commit and dirty files, times, host binary,
//                          arguments and environment, client settings, Chrome version, displays,
//                          GPU name and driver, HAGS
//   r<N>/diag.log          the host's diag log;  r<N>/host.log  what the host printed
//   r<N>/client-diag.log   the client page's log up to the disconnect (with diag in --query)
//   r<N>-<state>/proc.csv  the counter samples;  r<N>-<state>/gpu.csv  nvidia-smi's samples
//   r<N>-<state>/threads.csv    the context-switch totals per thread
//   r<N>-<state>/client.jsonl   the client's counters every 10 s (static, motion)
//   r<N>-<state>/browser/proc.csv  the same samples of the client's Chrome (--browser)
//   summary.json           per run and state, then per state across runs (each figure's per-run
//                          values and their median); the same is printed
//
// Options:
//   --out DIR           where everything goes (required)
//   --minutes M         length of each state's sample (default 10; fractions allowed for a quick try)
//   --runs N            how many runs of the four states (default 1)
//   --arms LIST         named settings to compare, as run.mjs takes them: "name=<host args>[|ENV=V ...[|<query>]];...".
//                       Every run is then this program again with the arm's environment, --runs counts
//                       repetitions of the list, and each repetition starts one arm further on. --out gets a
//                       folder per run, <rep>-<arm>/, holding the files listed above (as r1), and
//                       runs.jsonl: a line per run with the arm, its settings, the exit code, the
//                       problems and each state's figures. --out must not already hold a runs.jsonl
//   --gap S             with --arms: pause between runs (default 10)
//   --settle S          seconds to wait before sampling noclient, static and motion (default 30)
//   --split             run the host as the installed service does, two processes (test-host
//                       --split: the media half, and its child the network half, found by its
//                       ParentProcessId); both are sampled. test-host only supports this on Unix
//                       today (crates/host/examples/test-host.rs:146-163), so on Windows the host
//                       exits at start and the harness says so.
//   --display N         the host display to stream, passed as --display N (default 2)
//   --host-bin FILE     the host (default target/release/examples/test-host[.exe])
//   --host-arg ARG      an extra host option, repeatable (the defaults are --codec h264 --display N)
//   --settings JSON     client settings merged over {"mic":false,"codec":"h264","minScale":100}.
//                       H.264 because Auto switches headless Chrome to HEVC mid-session and the
//                       picture is then unreadable; minScale 100 stops the client-decode bottleneck
//                       from shrinking the stream, which would change the work per frame mid-state.
//   --query Q           added to the client page's address, e.g. 'WS_G50_WATCHDOG=old'
//   --chrome FILE       a Chrome to use instead of the installed Google Chrome
//   --browser           also sample the client's Chrome in static and motion (E13), with the counters
//                       the host gets, except context switches: all of its processes (browser, page, GPU
//                       and the rest), found by asking that Chrome for their PIDs, so neither the
//                       windows on the displays nor anyone else's Chrome counts. Off by default: it
//                       is a second PowerShell, reading counters each second beside the host's.
//                       Working Set counts memory the processes share once for each of them, so
//                       Private Bytes is the figure to compare
//   --let-displays-sleep   don't hold the displays on. By default a small PowerShell child holds
//                       SetThreadExecutionState(ES_DISPLAY_REQUIRED) for the run, because nothing
//                       in the harness touches the mouse or keyboard: Windows would turn the monitors
//                       off part-way through a 10-minute state, and the host's capture of a display
//                       that is off is not the state being measured. It does not stop a screen saver
//                       or the lock screen; turn those off for the run.
import { execFile, spawn } from 'node:child_process';
import { createWriteStream, existsSync } from 'node:fs';
import { appendFile, mkdir, readFile, writeFile } from 'node:fs/promises';
import { basename, dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { promisify } from 'node:util';
import { percentile } from '../lib/metrics.js';
import { parseLine } from './diaglog.mjs';
import { ARMS_OPTIONS, runArms } from './run.mjs';
import { parseArms } from './soak.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const repo = resolve(here, '../../..');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const run = promisify(execFile);

export const STATES = ['noclient', 'static', 'motion', 'parked'];
// The client settings every run starts from (see --settings above for why).
export const CLIENT_DEFAULTS = Object.freeze({ mic: false, codec: 'h264', minScale: 100 });
// How long before a state's window the samplers start: PowerShell takes about a second to start and
// Get-Counter another to produce its first rate, and the window should not begin with a gap.
const LEAD_MS = 4000;
// The park lasts 15 s (media.rs PARK_FOR); 20 s covers it and the teardown after.
const PARK_DETAIL_MS = 20000;
// How often the client's counters are written to client.jsonl.
const CLIENT_EVERY_MS = 10000;

// ---------------------------------------------------------------------------------------------
// Pure parts (unit-tested in test/unit/resources.test.js)

export function parseArgs(argv) {
  const o = { minutes: 10, runs: 1, settle: 30, split: false, display: 2, runArgs: [], hostArgs: [], settings: {}, keepAwake: true };
  for (let i = 0; i < argv.length; i++) {
    const first = i;
    const [flag, inline] = argv[i].split(/=(.*)/s);
    const val = () => {
      const v = inline ?? argv[++i];
      if (v == null) throw new Error(`${flag} needs a value`);
      return v;
    };
    switch (flag) {
      case '--out': o.out = val(); break;
      case '--minutes': o.minutes = Number(val()); break;
      case '--runs': o.runs = Number(val()); break;
      case '--settle': o.settle = Number(val()); break;
      case '--split': o.split = true; break;
      case '--display': o.display = Number(val()); break;
      case '--host-bin': o.hostBin = val(); break;
      case '--host-arg': o.hostArgs.push(val()); break;
      case '--settings': o.settings = JSON.parse(val()); break;
      case '--chrome': o.chrome = val(); break;
      case '--browser': o.browser = true; break;
      case '--query': o.query = val(); break;
      case '--arms': o.arms = val(); break;
      case '--gap': o.gap = Number(val()); break;
      case '--let-displays-sleep': o.keepAwake = false; break;
      default: throw new Error(`unknown option ${argv[i]}`);
    }
    if (!ARMS_OPTIONS.includes(flag)) o.runArgs.push(...argv.slice(first, i + 1));
  }
  if (!o.out) throw new Error('--out DIR is required');
  if (!(o.minutes > 0)) throw new Error('--minutes must be more than 0');
  if (!Number.isInteger(o.runs) || o.runs < 1) throw new Error('--runs must be a whole number, at least 1');
  if (!(o.settle >= 0)) throw new Error('--settle must be 0 or more');
  if (!Number.isInteger(o.display) || o.display < 0) throw new Error('--display must be a display number');
  if (o.gap != null && o.arms == null) throw new Error('--gap goes with --arms');
  if (o.gap != null && !(o.gap >= 0)) throw new Error('--gap is a number of seconds');
  if (o.arms != null) o.armList = parseArms(o.arms);
  if (typeof o.settings !== 'object' || o.settings === null || Array.isArray(o.settings)) throw new Error('--settings must be a JSON object');
  return o;
}

// The host's arguments for a run: the defaults, then --split, then --host-arg in order (so a
// repeated option there wins, as the host takes the last one).
export function hostArgsFor(opts) {
  return ['--codec', 'h264', '--display', String(opts.display), ...(opts.split ? ['--split'] : []), ...opts.hostArgs];
}

const round = (v, digits = 2) => (v == null || !Number.isFinite(v) ? null : Math.round(v * 10 ** digits) / 10 ** digits);
const mean = (xs) => (xs.length ? xs.reduce((a, b) => a + b, 0) / xs.length : null);
const max = (xs) => (xs.length ? Math.max(...xs) : null);
const median = (xs) => percentile(xs, 50);

// The header the sampler writes (PROC_SAMPLER below), and the field each column becomes. The last one
// is only in files from before threads.csv: a rate matched by thread name, which reads too high for
// any sample in which a thread exited.
export const PROC_COLUMNS = {
  time_ms: 't', pid: 'pid', cpu_pct: 'cpuPct', private_bytes: 'privateBytes', working_set: 'workingSet',
  threads: 'threads', handles: 'handles', io_bytes_per_s: 'ioBytesPerSec', ctx_switches_per_s: 'ctxPerSec',
};

// proc.csv -> one row per process per sample. Columns are found by the header, so a sampler that
// adds one doesn't break this; an empty or unreadable cell is null.
export function parseProcCsv(text) {
  const lines = text.split(/\r?\n/).filter((l) => l.trim());
  if (!lines.length) return [];
  const header = lines[0].split(',').map((h) => h.trim());
  const rows = [];
  for (const line of lines.slice(1)) {
    if (line.startsWith('time_ms')) continue; // a repeated header
    const cells = line.split(',');
    const row = {};
    header.forEach((h, i) => {
      const key = PROC_COLUMNS[h];
      if (!key) return;
      const cell = cells[i]?.trim();
      const v = cell === '' || cell == null ? null : Number(cell);
      row[key] = Number.isFinite(v) ? v : null;
    });
    if (row.t != null && row.pid != null) rows.push(row);
  }
  return rows;
}

// threads.csv -> one entry per process per reading: { t, ts, pid, threads: Map(thread ID -> total) }.
// t is the time_ms of the proc.csv sample it was taken with; ts is the counters' own clock, in 100 ns.
// The sampler is killed at the end of a state, so a last line without its newline may be cut short,
// and the threads missing from it would look like exits: it is left out.
export function parseThreadCsv(text) {
  const readings = [];
  for (const line of text.slice(0, text.lastIndexOf('\n') + 1).split(/\r?\n/)) {
    const m = /^(\d+),(\d+),(\d+),(.+)$/.exec(line);
    if (!m) continue; // the header, or a blank line
    const threads = new Map();
    for (const pair of m[4].trim().split(/\s+/)) {
      const [tid, total] = pair.split(':').map(Number);
      if (Number.isFinite(tid) && Number.isFinite(total)) threads.set(tid, total);
    }
    readings.push({ t: Number(m[1]), ts: Number(m[2]), pid: Number(m[3]), threads });
  }
  return readings;
}

// Context switches per second between each reading of a process and the one before it, over the
// threads present in both. Threads are matched by process and thread ID, never by instance name: the
// names are indexes ("test-host/3"), so one exit renames every later thread, and each of those is
// then compared with another thread's total. A total that went down means Windows gave the ID of a
// thread that exited to a new one: one gone and one new, not the same thread.
export function threadRates(readings) {
  const last = new Map();
  const out = [];
  for (const r of readings) {
    const before = last.get(r.pid);
    const secs = before ? (r.ts - before.ts) / 1e7 : null;
    if (before && !(secs > 0)) continue;
    last.set(r.pid, r);
    if (!before) continue;
    let both = 0, switches = 0;
    for (const [tid, total] of r.threads) {
      const then = before.threads.get(tid);
      if (then == null || total < then) continue;
      both++;
      switches += total - then;
    }
    out.push({
      t: r.t, pid: r.pid,
      ctxPerSec: both ? switches / secs : null, // no thread to compare is not a rate of 0
      threadsAppeared: r.threads.size - both, threadsVanished: before.threads.size - both,
    });
  }
  return out;
}

// proc.csv's rows with the figures of threadRates on the rows they were taken with.
export function withThreadRates(rows, rates) {
  const at = new Map(rates.map((r) => [`${r.t} ${r.pid}`, r]));
  return rows.map((r) => ({ ...r, ...at.get(`${r.t} ${r.pid}`) }));
}

// Least-squares slope of ys over xs, or null with fewer than two distinct xs.
export function slope(xs, ys) {
  const n = Math.min(xs.length, ys.length);
  if (n < 2) return null;
  const mx = mean(xs.slice(0, n)), my = mean(ys.slice(0, n));
  let sxy = 0, sxx = 0;
  for (let i = 0; i < n; i++) {
    sxy += (xs[i] - mx) * (ys[i] - my);
    sxx += (xs[i] - mx) ** 2;
  }
  return sxx > 0 ? sxy / sxx : null;
}

const MB = 1024 * 1024;

// Figures for a list of samples (one process, or the per-sample sums over all of them).
export function procFigures(rows) {
  const v = (k) => rows.map((r) => r[k]).filter((x) => x != null && Number.isFinite(x));
  const cpu = v('cpuPct');
  const priv = rows.filter((r) => r.privateBytes != null);
  const privMB = priv.map((r) => r.privateBytes / MB);
  const ws = v('workingSet').map((b) => b / MB);
  const threads = v('threads'), handles = v('handles'), ctx = v('ctxPerSec'), io = v('ioBytesPerSec');
  // A total over the state, null when no two thread readings could be compared.
  const total = (xs) => (xs.length ? xs.reduce((a, b) => a + b, 0) : null);
  return {
    samples: rows.length,
    cpuPct: { mean: round(mean(cpu), 3), p95: round(percentile(cpu, 95), 3) },
    // Growth in MB per hour: the slope over the whole state, so one allocation spike near the end
    // moves it less than a first-to-last difference would.
    privateMB: { mean: round(mean(privMB)), max: round(max(privMB)), slopePerHour: round(slope(priv.map((r) => r.t / 3.6e6), privMB), 3) },
    workingSetMB: { mean: round(mean(ws)), max: round(max(ws)) },
    threads: { mean: round(mean(threads), 1), max: max(threads) },
    handles: { mean: round(mean(handles), 1), max: max(handles) },
    // The median too: there is a reading only every ~10 s, so one busy stretch moves the mean.
    ctxSwitchesPerSec: { mean: round(mean(ctx), 1), median: round(median(ctx), 1) },
    // Threads whose switches in part of the state are in no rate (threadRates).
    threadsAppeared: total(v('threadsAppeared')), threadsVanished: total(v('threadsVanished')),
    ioBytesPerSec: { mean: round(mean(io), 0) },
  };
}

// Samples with from < t <= to (a rate sample at t covers the second before it), per process and
// summed over processes per sample time. `roles` names each pid ({1234: 'host'}).
export function summarizeProc(rows, from = -Infinity, to = Infinity, roles = {}) {
  const inWindow = rows.filter((r) => r.t > from && r.t <= to);
  const byPid = new Map();
  const byTime = new Map();
  for (const r of inWindow) {
    if (!byPid.has(r.pid)) byPid.set(r.pid, []);
    byPid.get(r.pid).push(r);
    if (!byTime.has(r.t)) byTime.set(r.t, []);
    byTime.get(r.t).push(r);
  }
  // One sampler call reads every process at once, so rows that share a time are one sample.
  const sum = (rs, k) => (rs.some((r) => r[k] != null) ? rs.reduce((a, r) => a + (r[k] ?? 0), 0) : null);
  const totals = [...byTime.entries()].sort((a, b) => a[0] - b[0]).map(([t, rs]) => {
    const row = { t, processes: rs.length };
    for (const k of [...Object.values(PROC_COLUMNS), 'threadsAppeared', 'threadsVanished']) if (k !== 't' && k !== 'pid') row[k] = sum(rs, k);
    return row;
  });
  return {
    total: procFigures(totals),
    processes: Object.fromEntries([...byPid.entries()].map(([pid, rs]) => [pid, { role: roles[pid] ?? null, ...procFigures(rs) }])),
    series: totals,
  };
}

// The whole log, kept small: every line's time and kind, and the fields this harness counts. A
// 40-minute log is a few hundred thousand lines, too many to keep every field of (diaglog.mjs's
// parseLog keeps them all). Lines are read by diaglog.mjs's parseLine, so both harnesses read the
// format the same way. The writer's "- - diag_dropped lines=N" lines have no time: they are
// totalled for the run, and a run with any says its counts are short.
export function parseDiag(text) {
  const events = [];
  let dropped = 0;
  for (const line of text.split(/\r?\n/)) {
    const p = parseLine(line);
    if (!p) continue;
    if (p.kind === 'diag_dropped') {
      dropped += Number(p.f.lines) || 0;
      continue;
    }
    if (p.wall == null) continue;
    const e = { wall: p.wall, kind: p.kind };
    if (p.kind === 'frame') e.repeat = p.f.repeat === 'true';
    else if (p.kind === 'send') e.result = p.f.result ?? null;
    events.push(e);
  }
  return { events, dropped };
}

// Counts for from <= wall < to.
export function countDiag(events, from, to) {
  const secs = (to - from) / 1000;
  let encodes = 0, repeats = 0, sends = 0;
  const kinds = {}, sendResults = {};
  for (const e of events) {
    if (e.wall < from || e.wall >= to) continue;
    kinds[e.kind] = (kinds[e.kind] ?? 0) + 1;
    if (e.kind === 'frame') {
      encodes++;
      if (e.repeat) repeats++;
    } else if (e.kind === 'send') {
      sends++;
      sendResults[e.result] = (sendResults[e.result] ?? 0) + 1;
    }
  }
  const per = (n) => (secs > 0 ? round(n / secs, 2) : null);
  return { seconds: round(secs, 1), encodes, repeats, sends, encodesPerSec: per(encodes), repeatsPerSec: per(repeats), sendsPerSec: per(sends), sendResults, kinds };
}

// The same counts in whole-second buckets from `from`, for the park's first seconds.
export function diagPerSecond(events, from, seconds) {
  const out = Array.from({ length: seconds }, (_, s) => ({ s, encodes: 0, repeats: 0, sends: 0 }));
  for (const e of events) {
    const s = Math.floor((e.wall - from) / 1000);
    if (s < 0 || s >= seconds) continue;
    if (e.kind === 'frame') {
      out[s].encodes++;
      if (e.repeat) out[s].repeats++;
    } else if (e.kind === 'send') out[s].sends++;
  }
  return out;
}

// The nvidia-smi query the GPU sampler runs, in the order parseGpuCsv reads it.
export const GPU_QUERY = 'timestamp,pstate,clocks.gr,clocks.video,utilization.gpu,utilization.encoder,utilization.decoder,memory.used';

// nvidia-smi's CSV ("2026/12/22 10:00:00.123, P2, 1950 MHz, ..., 12 %, ..."): its timestamp is
// local time. Cells it can't read ("[N/A]") become null.
export function parseGpuCsv(text) {
  const rows = [];
  for (const line of text.split(/\r?\n/)) {
    const c = line.split(/,\s*/);
    const m = /^(\d{4})\/(\d{2})\/(\d{2}) (\d{2}):(\d{2}):(\d{2})(?:\.(\d+))?$/.exec(c[0]?.trim() ?? '');
    if (!m || c.length < 8) continue; // the header, or a torn last line
    const [, y, mo, d, h, mi, s, frac = '0'] = m;
    const t = new Date(+y, +mo - 1, +d, +h, +mi, +s, Math.round(Number(`0.${frac}`) * 1000)).getTime();
    const num = (i) => {
      const v = parseFloat(c[i]);
      return Number.isFinite(v) ? v : null;
    };
    rows.push({ t, pstate: c[1]?.trim() || null, grMhz: num(2), videoMhz: num(3), util: num(4), enc: num(5), dec: num(6), memMiB: num(7) });
  }
  return rows;
}

export function summarizeGpu(rows, from = -Infinity, to = Infinity) {
  const w = rows.filter((r) => r.t >= from && r.t < to);
  const v = (k) => w.map((r) => r[k]).filter((x) => x != null);
  const pstates = {};
  for (const r of w) if (r.pstate) pstates[r.pstate] = (pstates[r.pstate] ?? 0) + 1;
  return {
    samples: w.length,
    utilMedian: median(v('util')), encMedian: median(v('enc')), decMedian: median(v('dec')),
    grMhzMedian: median(v('grMhz')), videoMhzMedian: median(v('videoMhz')), memMiBMedian: median(v('memMiB')), pstates,
  };
}

// Rates between two readings of CLIENT_STATS (below).
export function clientRates(before, after) {
  if (!before || !after) return null;
  const secs = (after.at - before.at) / 1000;
  if (!(secs > 0)) return null;
  const rate = (a, b) => (a == null || b == null ? null : round((b - a) / secs, 2));
  const kbps = (a, b) => (a == null || b == null ? null : round(((b - a) * 8) / secs / 1000, 2));
  return {
    seconds: round(secs, 1),
    videoPktsPerSec: rate(before.video?.packets, after.video?.packets),
    audioPktsPerSec: rate(before.audio?.packets, after.audio?.packets),
    videoKbps: kbps(before.video?.bytes, after.video?.bytes),
    audioKbps: kbps(before.audio?.bytes, after.audio?.bytes),
    // Without transport stats, payload plus RTP headers is the nearest figure.
    wireKbps: before.transportBytes != null && after.transportBytes != null
      ? kbps(before.transportBytes, after.transportBytes)
      : kbps(sumBytes(before), sumBytes(after)),
  };
}
const sumBytes = (s) => ['video', 'audio'].reduce((a, k) => a + (s[k]?.bytes ?? 0) + (s[k]?.headerBytes ?? 0), 0);

// displays.ps1's lines -> where each display is, for placing a full-screen page on it.
export function parseDisplays(text) {
  const out = [];
  for (const line of text.split(/\r?\n/)) {
    const m = /^(\S+) (\d+)x(\d+)@(\d+) at \((-?\d+),(-?\d+)\) primary=(\w+)/.exec(line.trim());
    if (m) out.push({ name: m[1], width: +m[2], height: +m[3], hz: +m[4], x: +m[5], y: +m[6], primary: m[7] === 'True' });
  }
  return out;
}

// One state's summary: the figures GOAL-50 compares first, flat, then the detail they came from.
export function stateSummary({ proc, diag, gpu, client = null }) {
  const t = proc.total;
  return {
    seconds: diag?.seconds ?? null,
    samples: t.samples,
    cpuPctMean: t.cpuPct.mean, cpuPctP95: t.cpuPct.p95,
    privateMBMean: t.privateMB.mean, privateMBMax: t.privateMB.max, privateMBPerHour: t.privateMB.slopePerHour,
    workingSetMBMean: t.workingSetMB.mean,
    threadsMean: t.threads.mean, threadsMax: t.threads.max,
    handlesMean: t.handles.mean, handlesMax: t.handles.max,
    ctxSwitchesPerSec: t.ctxSwitchesPerSec.mean, ctxSwitchesPerSecMedian: t.ctxSwitchesPerSec.median,
    threadsAppeared: t.threadsAppeared, threadsVanished: t.threadsVanished,
    ioBytesPerSec: t.ioBytesPerSec.mean,
    encodesPerSec: diag?.encodesPerSec ?? null, repeatsPerSec: diag?.repeatsPerSec ?? null, sendsPerSec: diag?.sendsPerSec ?? null,
    videoPktsPerSec: client?.videoPktsPerSec ?? null, audioPktsPerSec: client?.audioPktsPerSec ?? null,
    videoKbps: client?.videoKbps ?? null, audioKbps: client?.audioKbps ?? null, wireKbps: client?.wireKbps ?? null,
    gpuUtilMedian: gpu?.utilMedian ?? null, encoderUtilMedian: gpu?.encMedian ?? null,
    processes: proc.processes,
    diag: diag ? { encodes: diag.encodes, repeats: diag.repeats, sends: diag.sends, sendResults: diag.sendResults, kinds: diag.kinds } : null,
    client,
    gpu,
  };
}

// The client browser's figures in a state (--browser): summed over its processes, then each one.
// `processes` is what browserProcesses listed when the state began; one that started later is not in
// the samples, and is counted in `appeared`.
export function browserSummary(rows, from, to, { processes = [], appeared = null, vanished = null } = {}) {
  const { total: t, processes: each } = summarizeProc(rows, from, to, Object.fromEntries(processes.map((p) => [p.pid, p.role])));
  return {
    browserCpuPctMean: t.cpuPct.mean, browserCpuPctP95: t.cpuPct.p95,
    browserPrivateMBMean: t.privateMB.mean, browserPrivateMBMax: t.privateMB.max, browserPrivateMBPerHour: t.privateMB.slopePerHour,
    browserWorkingSetMBMean: t.workingSetMB.mean, browserThreadsMean: t.threads.mean,
    browser: { samples: t.samples, appeared, vanished, processes: each },
  };
}
export const BROWSER_FIGURES = ['browserCpuPctMean', 'browserCpuPctP95', 'browserPrivateMBMean', 'browserPrivateMBMax', 'browserPrivateMBPerHour',
  'browserWorkingSetMBMean', 'browserThreadsMean'];

// The flat figures of stateSummary, compared across runs.
export const KEY_FIGURES = ['cpuPctMean', 'cpuPctP95', 'privateMBMean', 'privateMBMax', 'privateMBPerHour', 'threadsMean', 'handlesMean',
  'ctxSwitchesPerSec', 'threadsAppeared', 'threadsVanished', 'encodesPerSec', 'repeatsPerSec', 'sendsPerSec', 'videoPktsPerSec', 'audioPktsPerSec', 'wireKbps', 'gpuUtilMedian', 'encoderUtilMedian'];

// [{ run, states: { name: stateSummary } }] -> { name: { figure: { runs: [per run], median } } }.
// Per-run values rather than pooled samples: GOAL-50 R5 compares runs, and a run's samples are
// not independent of each other.
export function aggregateRuns(runs, keys = KEY_FIGURES) {
  const out = {};
  for (const r of runs) {
    for (const [name, s] of Object.entries(r.states ?? {})) {
      out[name] ??= Object.fromEntries(keys.map((k) => [k, { runs: [] }]));
      for (const k of keys) out[name][k].runs.push(s?.[k] ?? null);
    }
  }
  for (const figures of Object.values(out)) {
    for (const f of Object.values(figures)) f.median = median(f.runs.filter((v) => v != null));
  }
  return out;
}

// What a run of --arms has in runs.jsonl, from its summary.json: the problems, and per state the figures
// above (the browser's too where it was sampled).
export function armFigures(summary) {
  const runs = summary.runs;
  const states = {};
  for (const [name, s] of Object.entries(runs.at(-1)?.states ?? {})) {
    states[name] = Object.fromEntries([...KEY_FIGURES, ...(s.browser ? BROWSER_FIGURES : [])].map((k) => [k, s[k] ?? null]));
  }
  return { problems: runs.flatMap((r) => r.problems), states };
}

// One printed line for a state.
export function formatState(label, s) {
  const f = (v, unit = '') => (v == null ? '-' : `${v}${unit}`);
  return `${label.padEnd(18)} cpu ${f(s.cpuPctMean, '%')} (p95 ${f(s.cpuPctP95, '%')})  private ${f(s.privateMBMean)} MB (max ${f(s.privateMBMax)}, ${f(s.privateMBPerHour)} MB/h)`
    + `  threads ${f(s.threadsMean)}  handles ${f(s.handlesMean)}  cs/s ${f(s.ctxSwitchesPerSec)} (threads +${f(s.threadsAppeared)} -${f(s.threadsVanished)})`
    + `  enc/s ${f(s.encodesPerSec)} (repeats ${f(s.repeatsPerSec)})  send/s ${f(s.sendsPerSec)}`
    + `  audio pkt/s ${f(s.audioPktsPerSec)}  wire ${f(s.wireKbps)} kb/s  gpu ${f(s.gpuUtilMedian, '%')} enc ${f(s.encoderUtilMedian, '%')}`;
}

// The same for the client browser (--browser).
export function formatBrowser(label, s) {
  const f = (v, unit = '') => (v == null ? '-' : `${v}${unit}`);
  return `${label.padEnd(18)} browser cpu ${f(s.browserCpuPctMean, '%')} (p95 ${f(s.browserCpuPctP95, '%')})  private ${f(s.browserPrivateMBMean)} MB`
    + ` (max ${f(s.browserPrivateMBMax)}, ${f(s.browserPrivateMBPerHour)} MB/h)  working set ${f(s.browserWorkingSetMBMean)} MB  threads ${f(s.browserThreadsMean)}`;
}

// ---------------------------------------------------------------------------------------------
// Conditions and GPU sampling. Kept behind these two functions so they can move to a module the
// other harnesses share.

// -EncodedCommand (base64 UTF-16LE) for inline scripts: Windows PowerShell's own command-line
// parsing mangles quotes inside a -Command argument.
const encoded = (script) => ['-EncodedCommand', Buffer.from(script, 'utf16le').toString('base64')];
const powershell = (args, opts = {}) => run('powershell', ['-NoProfile', '-ExecutionPolicy', 'Bypass', ...args], { windowsHide: true, maxBuffer: 16 << 20, ...opts });
const tryRun = async (fn) => {
  try {
    return (await fn()).stdout.trim();
  } catch (e) {
    return { error: String(e.message ?? e).split('\n')[0] };
  }
};

// Writes <dir>/conditions.json with what GOAL-50 R4 asks every run to record, plus `extra` (the
// harness's own: host arguments, environment, client settings, Chrome version, ...), and returns
// it. Call it again at the end with { finishedAt } in `extra` to rewrite it complete. Every probe
// is read-only, and one that fails records its error instead of stopping the run.
export async function recordConditions(dir, extra = {}) {
  const status = await tryRun(() => run('git', ['status', '--porcelain'], { cwd: repo }));
  const lines = typeof status === 'string' ? status.split(/\r?\n/).filter(Boolean) : [];
  const conditions = {
    commit: await tryRun(() => run('git', ['rev-parse', 'HEAD'], { cwd: repo })),
    branch: await tryRun(() => run('git', ['rev-parse', '--abbrev-ref', 'HEAD'], { cwd: repo })),
    // Untracked files don't change the build; tracked changes might, so they decide "dirty".
    dirty: typeof status === 'string' ? lines.some((l) => !l.startsWith('??')) : status,
    changedFiles: lines.slice(0, 100),
    startedAt: new Date().toISOString(),
    displays: await tryRun(() => powershell(['-File', join(here, 'displays.ps1')])),
    gpu: await tryRun(() => run('nvidia-smi', ['--query-gpu=name,driver_version,pstate,clocks.gr,clocks.video', '--format=csv,noheader'], { windowsHide: true })),
    // Hardware-accelerated GPU scheduling: HwSchMode 2 is on, 1 off; absent means the default.
    hags: process.platform === 'win32'
      ? await tryRun(() => run('reg', ['query', 'HKLM\\SYSTEM\\CurrentControlSet\\Control\\GraphicsDrivers', '/v', 'HwSchMode'], { windowsHide: true }))
      : null,
    node: process.version,
    ...extra,
  };
  await mkdir(dir, { recursive: true });
  await writeFile(join(dir, 'conditions.json'), JSON.stringify(conditions, null, 2));
  return conditions;
}

// Starts nvidia-smi writing <dir>/gpu.csv every 500 ms. stop() kills that one child (never by
// image name: another nvidia-smi may be someone else's). Without nvidia-smi it does nothing.
export function startGpuSampler(dir) {
  const child = spawn('nvidia-smi', [`--query-gpu=${GPU_QUERY}`, '--format=csv', '-lms', '500', '-f', join(dir, 'gpu.csv')], { stdio: 'ignore', windowsHide: true });
  let exited = false;
  const closed = new Promise((r) => {
    child.on('error', () => { exited = true; r(); });
    child.on('exit', () => { exited = true; r(); });
  });
  return {
    child,
    async stop() {
      if (!exited) child.kill();
      await Promise.race([closed, sleep(3000)]);
    },
  };
}

// ---------------------------------------------------------------------------------------------
// Process sampling

// The counter sampler: one PowerShell for a state, printing proc.csv lines. Each loop takes one
// Get-Counter sample (two raw readings a second apart, for the rates) of every counter of the
// image's processes and keeps the instances whose "ID Process" is one of ours; every ~10 s it also
// writes each thread's context-switch total to threads.csv (see the script). It asks again each
// second instead of using -Continuous because -Continuous expands the wildcards once, and process
// instance names shift as processes exit. Numbers are printed in the invariant culture so a decimal
// comma can't split a column.
const PROC_SAMPLER = String.raw`
$ErrorActionPreference = 'SilentlyContinue'
$image = $env:WS_PROC_IMAGE
$want = @{}
foreach ($p in $env:WS_PROC_PIDS.Split(' ')) { if ($p) { $want[[int]$p] = $true } }
$names = 'ID Process', '% Processor Time', 'Private Bytes', 'Working Set', 'Thread Count', 'Handle Count', 'IO Data Bytes/sec'
$procPaths = @($names | ForEach-Object { "\Process($image*)\$_" })
$re = [regex]::new('\\(process)\((.+)\)\\([^\\]+)$', 'IgnoreCase')
$inv = [Globalization.CultureInfo]::InvariantCulture
# Context switches come from the threads' raw counters through CIM, every ~10 s: a Get-Counter
# wildcard over \Thread(...) walks every thread on the machine and takes minutes per sample, so it
# can't run each second. Only the totals are written, one line per process with "<thread ID>:<total>"
# for each thread; the harness matches the threads and works out the rate (threadRates).
# Without WS_THREADS_CSV they are left out.
$threadsCsv = $null
if ($env:WS_THREADS_CSV) {
  $threadsCsv = [IO.StreamWriter]::new($env:WS_THREADS_CSV, $false)
  $threadsCsv.AutoFlush = $true
  $threadsCsv.WriteLine('time_ms,ts_100ns,pid,threads')
}
function Write-Switches([long]$at) {
  if (-not $threadsCsv) { return }
  foreach ($id in $want.Keys) {
    $rows = Get-CimInstance Win32_PerfRawData_PerfProc_Thread -Filter "IDProcess=$id" -Property Name, IDThread, ContextSwitchesPersec, Timestamp_Sys100NS
    $totals = @(); $ts = 0
    foreach ($r in @($rows)) { if ($r) { $totals += "$($r.IDThread):$($r.ContextSwitchesPersec)"; $ts = $r.Timestamp_Sys100NS } }
    if ($ts -gt 0) { $threadsCsv.WriteLine("$at,$ts,$id,$($totals -join ' ')") }
  }
}
Write-Switches ([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds())
$lastSw = [DateTime]::UtcNow
[Console]::Out.WriteLine('time_ms,pid,cpu_pct,private_bytes,working_set,threads,handles,io_bytes_per_s')
[Console]::Out.Flush()
while ($true) {
  $set = Get-Counter -Counter $procPaths -SampleInterval 1 -MaxSamples 1
  if (-not $set) { Start-Sleep -Milliseconds 500; continue }
  $ms = ([DateTimeOffset]$set.Timestamp).ToUnixTimeMilliseconds()
  # The sample's own time, so the harness can put the rate on this sample's rows.
  if (([DateTime]::UtcNow - $lastSw).TotalSeconds -ge 10) { Write-Switches $ms; $lastSw = [DateTime]::UtcNow }
  $proc = @{}
  foreach ($s in $set.CounterSamples) {
    $m = $re.Match($s.Path)
    if (-not $m.Success) { continue }
    $inst = $m.Groups[2].Value
    if (-not $proc.ContainsKey($inst)) { $proc[$inst] = @{} }
    $proc[$inst][$m.Groups[3].Value.ToLowerInvariant()] = $s.CookedValue
  }
  foreach ($p in $proc.Values) {
    $id = [int]$p['id process']
    if (-not $want.ContainsKey($id)) { continue }
    $line = [string]::Format($inv, '{0},{1},{2:F3},{3:F0},{4:F0},{5:F0},{6:F0},{7:F1}', $ms, $id,
      $p['% processor time'], $p['private bytes'], $p['working set'], $p['thread count'], $p['handle count'], $p['io data bytes/sec'])
    [Console]::Out.WriteLine($line)
  }
  [Console]::Out.Flush()
}
`;

// Starts the counter sampler for `pids` (processes of `image`, the exe name without .exe),
// writing <dir>/proc.csv and, unless `threads` is false, <dir>/threads.csv. stop() kills that one
// PowerShell.
async function startProcSampler(dir, pids, image, { threads = true } = {}) {
  const script = join(dir, 'procstat.ps1');
  await writeFile(script, PROC_SAMPLER);
  const out = createWriteStream(join(dir, 'proc.csv'));
  const child = spawn('powershell', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', script], {
    stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true,
    env: { ...process.env, WS_PROC_IMAGE: image, WS_PROC_PIDS: pids.join(' '), WS_THREADS_CSV: threads ? join(dir, 'threads.csv') : '' },
  });
  child.stdout.pipe(out);
  let err = '';
  child.stderr.on('data', (d) => { err += d; });
  const closed = new Promise((r) => child.on('close', r));
  let stopping;
  return {
    // Safe to call twice (the state's end, then Ctrl-C's cleanup).
    stop() {
      stopping ??= (async () => {
        child.kill();
        await Promise.race([closed, sleep(3000)]);
        await new Promise((r) => out.end(r));
        if (err.trim()) await writeFile(join(dir, 'proc.err.txt'), err);
      })();
      return stopping;
    },
  };
}

// The processes of a browser this harness started, by its own account: { pid, role }, the role
// being 'browser', 'renderer', 'GPU', 'utility' and so on.
async function browserProcesses(browser) {
  const cdp = await browser.newBrowserCDPSession();
  try {
    const { processInfo } = await cdp.send('SystemInfo.getProcessInfo');
    return processInfo.map((p) => ({ pid: p.id, role: p.type }));
  } finally {
    await cdp.detach().catch(() => {});
  }
}

// The direct children of `pid`, with their command lines.
async function childProcesses(pid) {
  const { stdout } = await powershell(encoded(
    `Get-CimInstance Win32_Process -Filter "ParentProcessId=${Number(pid)}" | ForEach-Object { "$($_.ProcessId)\`t$($_.CommandLine)" }`));
  return stdout.split(/\r?\n/).filter(Boolean).map((l) => {
    const [id, ...cmd] = l.split('\t');
    return { pid: Number(id), command: cmd.join('\t') };
  });
}

// Whether `pid` is still a test-host network half.
async function isNetworkHalf(pid) {
  try {
    const { stdout } = await powershell(encoded(`(Get-CimInstance Win32_Process -Filter "ProcessId=${Number(pid)}").CommandLine`));
    return /\bnetwork-half\b/.test(stdout);
  } catch {
    return false;
  }
}

// The host's processes: the one spawned, and under --split the network half it starts
// (test-host.rs: its first argument is "network-half").
async function hostProcesses(host, split) {
  const list = [{ pid: host.proc.pid, role: split ? 'media' : 'host' }];
  if (!split) return list;
  for (let i = 0; i < 20; i++) {
    const net = (await childProcesses(host.proc.pid)).find((c) => /\bnetwork-half\b/.test(c.command));
    if (net) return [...list, { pid: net.pid, role: 'network' }];
    await sleep(250);
  }
  throw new Error(`--split: no network-half child of the host (pid ${host.proc.pid}) found`);
}

// Holds the displays on (and the PC awake) until killed: SetThreadExecutionState with
// ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED lasts until the thread that set it ends.
function startKeepAwake() {
  const script = 'Add-Type -Namespace Ws -Name Power -MemberDefinition \'[DllImport("kernel32.dll")] public static extern uint SetThreadExecutionState(uint f);\';'
    + ' [void][Ws.Power]::SetThreadExecutionState([uint32]"0x80000003"); while ($true) { Start-Sleep -Seconds 3600 }';
  const child = spawn('powershell', ['-NoProfile', ...encoded(script)], { stdio: 'ignore', windowsHide: true });
  child.on('error', () => {});
  return { stop: () => child.kill() };
}

// ---------------------------------------------------------------------------------------------
// The client

// Read in the client page: every inbound stream summed per kind (an idle second lane counts, it
// still costs packets), and the transport's bytes. Its own reading rather than __probe.stats(),
// which keeps only the busiest stream of each kind and has no header or transport bytes.
const CLIENT_STATS = async () => {
  const pcs = window.__probe.pcs;
  const pc = pcs.findLast((p) => p.connectionState === 'connected') || pcs.at(-1);
  if (!pc) return null;
  const out = { at: performance.timeOrigin + performance.now(), video: { packets: 0, bytes: 0, headerBytes: 0, lost: 0 }, audio: { packets: 0, bytes: 0, headerBytes: 0, lost: 0 }, transportBytes: null };
  (await pc.getStats()).forEach((r) => {
    if (r.type === 'inbound-rtp' && out[r.kind]) {
      out[r.kind].packets += r.packetsReceived ?? 0;
      out[r.kind].bytes += r.bytesReceived ?? 0;
      out[r.kind].headerBytes += r.headerBytesReceived ?? 0;
      out[r.kind].lost += r.packetsLost ?? 0;
      if (r.kind === 'video') Object.assign(out.video, { frameWidth: r.frameWidth, frameHeight: r.frameHeight, decoder: r.decoderImplementation, framesDecoded: (out.video.framesDecoded ?? 0) + (r.framesDecoded ?? 0) });
    } else if (r.type === 'transport') {
      out.transportBytes = (out.transportBytes ?? 0) + (r.bytesReceived ?? 0);
    }
  });
  return out;
};

// ---------------------------------------------------------------------------------------------
// The harness

// What to stop when the harness ends, however it ends: the browsers, the keep-awake child, and
// (through each run's own list) the host and the samplers.
const cleanups = [];
const cleanup = async () => {
  for (const fn of cleanups.splice(0).reverse()) await Promise.resolve().then(fn).catch(() => {});
};
// Takes back a cleanup that is about to be run in the ordinary way (it may be gone already, if
// Ctrl-C's cleanup took the list).
const forget = (fn) => {
  const i = cleanups.indexOf(fn);
  if (i >= 0) cleanups.splice(i, 1);
};

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const exe = resolve(opts.hostBin ?? resolve(repo, 'target/release/examples', process.platform === 'win32' ? 'test-host.exe' : 'test-host'));
  if (!existsSync(exe)) throw new Error(`host not found at ${exe}: build it (cargo build --release -p ws-host --example test-host) or pass --host-bin`);
  if (opts.arms != null) {
    // Each run records its own conditions and samples the GPU itself, so nothing is added here.
    return runArms(opts, {
      script: fileURLToPath(import.meta.url), own: (dir) => ({ args: [`--out=${dir}`, '--runs=1'] }),
      report: 'summary.json', figures: armFigures, keepAwake: opts.keepAwake,
    });
  }
  // Ctrl-C still stops the samplers, the keep-awake child and the host, not only this process.
  process.once('SIGINT', () => { cleanup().finally(() => process.exit(130)); });
  // Loaded here, not at the top, so the unit tests can import this file without Playwright.
  const { chromium } = await import('playwright');
  const { connect, saveDiag, startHost, wantsDiag } = await import('../lib/host.js');
  const image = basename(exe).replace(/\.exe$/i, '');
  const out = resolve(opts.out);
  await mkdir(out, { recursive: true });
  const say = (msg) => console.log(`[${new Date().toISOString().slice(11, 19)}] ${msg}`);

  if (opts.keepAwake && process.platform === 'win32') {
    const awake = startKeepAwake();
    cleanups.push(() => awake.stop());
  }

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
  // A full-screen Chrome on the display whose top-left corner is (x, y) (as run.mjs's openOn).
  // show() navigates it and asks for full screen again, in case a navigation dropped it.
  async function openOn(x, y) {
    const browser = await launch([`--window-position=${x},${y}`, '--window-size=800,600', '--kiosk']);
    const ctx = await browser.newContext({ viewport: null });
    const page = await ctx.newPage();
    const cdp = await ctx.newCDPSession(page);
    const show = async (file, query) => {
      await page.goto(`${pathToFileURL(resolve(here, file)).href}${query}`);
      // --kiosk under Playwright leaves an ordinary window with borders: ask for real full screen.
      const { windowId } = await cdp.send('Browser.getWindowForTarget');
      await cdp.send('Browser.setWindowBounds', { windowId, bounds: { windowState: 'fullscreen' } });
    };
    return { page, show };
  }

  const displaysText = await tryRun(() => powershell(['-File', join(here, 'displays.ps1')]));
  const displays = typeof displaysText === 'string' ? parseDisplays(displaysText) : [];
  if (!displays.length) throw new Error(`displays.ps1 listed no displays: ${JSON.stringify(displaysText)}`);
  say(`displays: ${displays.map((d) => `${d.name} ${d.width}x${d.height}@${d.hz} at ${d.x},${d.y}`).join('; ')}`);
  const sources = [];
  for (const d of displays) sources.push(await openOn(d.x, d.y));
  const showAll = async (file) => {
    for (const [i, s] of sources.entries()) await s.show(file, `?display=${i}`);
    await sleep(1500); // the resize to full screen, and the page's first paint
  };
  const clientBrowser = await launch(['--use-fake-device-for-media-stream'], { headless: true });
  const chrome = await clientBrowser.version();
  const browserImage = opts.chrome ? basename(opts.chrome).replace(/\.exe$/i, '') : 'chrome';
  const settings = { ...CLIENT_DEFAULTS, ...opts.settings };
  const hostArgs = hostArgsFor(opts);

  const { runArgs, ...options } = opts;
  const results = { startedAt: new Date().toISOString(), options, hostBin: exe, hostArgs, settings, chrome, runs: [] };
  const writeSummary = async () => {
    results.byState = aggregateRuns(results.runs);
    if (opts.browser) results.browserByState = aggregateRuns(results.runs, BROWSER_FIGURES);
    await writeFile(join(out, 'summary.json'), JSON.stringify(results, null, 2));
  };

  for (let r = 1; r <= opts.runs; r++) {
    const name = `r${r}`;
    const runDir = join(out, name);
    await mkdir(runDir, { recursive: true });
    const diagPath = join(runDir, 'diag.log');
    // The host inherits this process's environment when it is spawned.
    process.env.WS_DIAG = diagPath;
    await showAll('static.html');
    const extra = {
      harness: 'web/test/hardware/resources.mjs', run: r, states: STATES, minutes: opts.minutes, settleSeconds: opts.settle,
      // With every WS_ switch the host inherits, an arm's or the shell's: they change what is measured.
      hostBin: exe, hostArgs, env: Object.fromEntries(Object.entries(process.env).filter(([k]) => k.startsWith('WS_'))),
      split: opts.split, clientSettings: settings, ...(opts.query ? { query: opts.query } : {}), chrome,
      keepDisplaysOn: opts.keepAwake, displaysParsed: displays,
    };
    const conditions = await recordConditions(runDir, extra);
    say(`${name}: commit ${conditions.commit}${conditions.dirty === true ? ' (dirty)' : ''}, host ${hostArgs.join(' ')}`);

    const runCleanups = [];
    const t = { after: (fn) => runCleanups.push(fn) }; // the shape lib/host.js wants
    // The host's own cleanups (kill it, remove its data folder), also run by Ctrl-C.
    const endRun = async () => {
      for (const fn of runCleanups.splice(0).reverse()) await Promise.resolve().then(fn).catch(() => {});
    };
    cleanups.push(endRun);
    const runResult = { run: r, dir: runDir, states: {}, windows: {}, problems: [] };
    results.runs.push(runResult);
    let host;
    let clientCtx;
    let pids = [];
    const hostLines = []; // [arrival ms, text] of what the host printed, for the park's timeline
    try {
      try {
        host = await startHost(t, hostArgs, { bin: exe, ip: null, iceTcp: true });
      } catch (e) {
        if (opts.split && process.platform === 'win32') {
          throw new Error(`the host did not start with --split: test-host's split mode needs Unix (crates/host/examples/test-host.rs:146-163)\n${e.message}`);
        }
        throw e;
      }
      host.proc.stdout.on('data', (d) => hostLines.push([Date.now(), String(d)]));
      host.proc.stderr.on('data', (d) => hostLines.push([Date.now(), String(d)]));
      pids = await hostProcesses(host, opts.split);
      say(`${name}: host ${pids.map((p) => `${p.role}=${p.pid}`).join(' ')}`);

      // Runs the samplers for one state: they start LEAD_MS early, `during(from)` runs once the
      // window opens (the parked state's disconnect), and the window lasts the state's minutes.
      const sample = async (state, client, during) => {
        const dir = join(out, `${name}-${state}`);
        await mkdir(dir, { recursive: true });
        const gpu = startGpuSampler(dir);
        const proc = await startProcSampler(dir, pids.map((p) => p.pid), image);
        let browserProc = null;
        const stopSamplers = async () => {
          await proc.stop();
          await browserProc?.stop();
          await gpu.stop();
        };
        cleanups.push(stopSamplers); // so Ctrl-C mid-state doesn't leave them running
        try {
          let browser = null;
          if (opts.browser && client) {
            try {
              browser = { dir: join(dir, 'browser'), processes: await browserProcesses(clientBrowser) };
              await mkdir(browser.dir, { recursive: true });
              browserProc = await startProcSampler(browser.dir, browser.processes.map((p) => p.pid), browserImage, { threads: false });
            } catch (e) {
              browser = null;
              runResult.problems.push(`${state}: the client browser was not sampled: ${e.message}`);
            }
          }
          await sleep(LEAD_MS);
          const from = Date.now();
          const reading = client ? async () => {
            const s = await client.evaluate(CLIENT_STATS).catch(() => null);
            if (s) await appendFile(join(dir, 'client.jsonl'), JSON.stringify(s) + '\n');
            return s;
          } : null;
          const before = reading ? await reading() : null;
          if (during) await during(from);
          const end = from + opts.minutes * 60000;
          while (Date.now() < end) {
            await sleep(Math.min(CLIENT_EVERY_MS, end - Date.now()));
            if (reading && Date.now() < end) await reading();
          }
          const after = reading ? await reading() : null;
          const to = Date.now();
          runResult.windows[state] = { from, to, dir, client: clientRates(before, after) };
          if (browser) {
            const then = new Set(browser.processes.map((p) => p.pid));
            const last = await browserProcesses(clientBrowser).catch(() => null);
            if (last) {
              browser.appeared = last.filter((p) => !then.has(p.pid)).length;
              browser.vanished = then.size - (last.length - browser.appeared);
            }
            runResult.windows[state].browser = browser;
          }
          if (client) {
            runResult.windows[state].frames = await client.evaluate(([a, b]) => {
              const fs = window.__probe.frames.filter((f) => f.shown >= a && f.shown < b);
              return { presented: fs.length, readable: fs.filter((f) => !f.bad).length, displays: [...new Set(fs.filter((f) => !f.bad).map((f) => f.display))] };
            }, [from, to]).catch(() => null);
          }
        } finally {
          forget(stopSamplers);
          await stopSamplers();
        }
      };

      // (a) No client.
      say(`${name}: noclient, settling ${opts.settle} s then sampling ${opts.minutes} min`);
      await sleep(opts.settle * 1000);
      await sample('noclient');

      // (b) Connected, static desktop.
      const { ctx, page: client, errors } = await connect(clientBrowser, host, { settings, query: opts.query });
      clientCtx = ctx;
      runResult.streaming = (host.out.match(/streaming display=\d+ config=[^\n]*/g) ?? []).at(-1) ?? null;
      say(`${name}: connected (${runResult.streaming ?? 'no streaming line yet'}); static, settling ${opts.settle} s`);
      await sleep(opts.settle * 1000);
      await sample('static', client);

      // (c) Motion: the same client, the animated page on every display.
      await showAll('source.html');
      say(`${name}: motion, settling ${opts.settle} s`);
      await sleep(opts.settle * 1000);
      await sample('motion', client);
      if (errors.length) runResult.problems.push(`client page errors: ${errors.join('; ')}`);
      if (wantsDiag(opts.query)) {
        await saveDiag(client, join(runDir, 'client-diag.log')).catch((e) => runResult.problems.push(`the client's diag log was not saved: ${e.message}`));
      }

      // (d) Parked: the window opens as the client's context closes.
      say(`${name}: parked (closing the client)`);
      await sample('parked', null, async () => {
        await ctx.close();
        clientCtx = null;
      });
    } catch (e) {
      runResult.problems.push(`run aborted: ${e.stack ?? e}`);
      say(`${name}: PROBLEM ${e.message}`);
    } finally {
      // A run that stopped early may still have its client open, streaming from this host.
      if (clientCtx) await clientCtx.close().catch(() => {});
      if (host) {
        // Quit first so the diag log is flushed; the run's cleanups then kill the host if it is
        // still there. A network half left behind is killed by PID, but only once its command line
        // shows it is still that process: a PID can be reused once its process has gone.
        host.proc.stdin.on('error', () => {});
        if (host.proc.exitCode == null) {
          host.type('quit');
          await Promise.race([new Promise((r) => host.proc.once('exit', r)), sleep(10000)]);
        }
        for (const p of pids.filter((p) => p.role === 'network')) {
          if (await isNetworkHalf(p.pid)) {
            try { process.kill(p.pid); } catch { /* gone meanwhile */ }
          }
        }
        await writeFile(join(runDir, 'host.log'), host.out);
      }
      forget(endRun);
      await endRun();
      await sleep(1000);
    }

    // Per-state figures, from the files.
    const diag = existsSync(diagPath) ? parseDiag(await readFile(diagPath, 'utf8')) : { events: [], dropped: 0 };
    runResult.diagDroppedLines = diag.dropped;
    if (!diag.events.length) runResult.problems.push('the diag log is empty or missing: counts of encodes and sends are unknown');
    if (diag.dropped) runResult.problems.push(`the diag writer dropped ${diag.dropped} lines: encode and send counts are low`);
    const roles = Object.fromEntries(pids.map((p) => [p.pid, p.role]));
    for (const state of STATES) {
      const w = runResult.windows[state];
      if (!w?.to) continue;
      const rates = threadRates(parseThreadCsv(await readFile(join(w.dir, 'threads.csv'), 'utf8').catch(() => '')));
      const procRows = withThreadRates(parseProcCsv(await readFile(join(w.dir, 'proc.csv'), 'utf8').catch(() => '')), rates);
      const gpuRows = parseGpuCsv(await readFile(join(w.dir, 'gpu.csv'), 'utf8').catch(() => ''));
      const proc = summarizeProc(procRows, w.from, w.to, roles);
      if (!proc.total.samples) runResult.problems.push(`${state}: no counter samples (see ${join(w.dir, 'proc.err.txt')})`);
      runResult.states[state] = stateSummary({ proc, diag: countDiag(diag.events, w.from, w.to), gpu: summarizeGpu(gpuRows, w.from, w.to), client: w.client });
      if (w.frames) runResult.states[state].frames = w.frames;
      if (w.browser) {
        const figures = browserSummary(parseProcCsv(await readFile(join(w.browser.dir, 'proc.csv'), 'utf8').catch(() => '')), w.from, w.to, w.browser);
        if (!figures.browser.samples) runResult.problems.push(`${state}: no counter samples of the client browser (see ${join(w.browser.dir, 'proc.err.txt')})`);
        Object.assign(runResult.states[state], figures);
      }
      if (state === 'parked') {
        // The park itself, second by second, and the rest of the state on its own.
        const detail = Math.min(PARK_DETAIL_MS, w.to - w.from);
        const split = w.from + detail;
        const perSecond = diagPerSecond(diag.events, w.from, Math.floor(detail / 1000));
        for (const row of perSecond) {
          const s = proc.series.find((p) => p.t > w.from + row.s * 1000 && p.t <= w.from + (row.s + 1) * 1000);
          row.cpuPct = s?.cpuPct ?? null;
          row.privateMB = s?.privateBytes != null ? round(s.privateBytes / MB) : null;
          row.threads = s?.threads ?? null;
          row.ctxPerSec = s?.ctxPerSec ?? null;
          row.gpuUtil = median(gpuRows.filter((g) => g.t >= w.from + row.s * 1000 && g.t < w.from + (row.s + 1) * 1000 && g.util != null).map((g) => g.util));
        }
        runResult.states.parked.first20s = {
          perSecond,
          summary: stateSummary({ proc: summarizeProc(procRows, w.from, split, roles), diag: countDiag(diag.events, w.from, split), gpu: summarizeGpu(gpuRows, w.from, split) }),
        };
        if (w.to > split) {
          runResult.states.parked.after20s = stateSummary({ proc: summarizeProc(procRows, split, w.to, roles), diag: countDiag(diag.events, split, w.to), gpu: summarizeGpu(gpuRows, split, w.to) });
        }
        // What the host printed in the park's first seconds: when it saw the disconnect.
        runResult.states.parked.hostSaid = hostLines.filter(([at]) => at >= w.from && at < split)
          .flatMap(([at, text]) => text.split(/\r?\n/).filter(Boolean).map((l) => `+${((at - w.from) / 1000).toFixed(1)}s ${l}`)).slice(0, 40);
      }
    }
    await recordConditions(runDir, { ...extra, startedAt: conditions.startedAt, finishedAt: new Date().toISOString(), problems: runResult.problems });
    for (const state of STATES) if (runResult.states[state]) console.log(formatState(`${name} ${state}`, runResult.states[state]));
    for (const state of STATES) if (runResult.states[state]?.browser) console.log(formatBrowser(`${name} ${state}`, runResult.states[state]));
    if (runResult.states.parked?.first20s) console.log(formatState(`${name} parked 0-20s`, runResult.states.parked.first20s.summary));
    for (const p of runResult.problems) console.log(`PROBLEM ${name}: ${p}`);
    await writeSummary();
  }

  results.finishedAt = new Date().toISOString();
  await writeSummary();
  console.log('\nacross runs (median of per-run values):');
  for (const [state, figures] of Object.entries(results.byState)) {
    console.log(formatState(state, Object.fromEntries(Object.entries(figures).map(([k, f]) => [k, f.median]))));
  }
  for (const [state, figures] of Object.entries(results.browserByState ?? {})) {
    if (figures.browserCpuPctMean.median != null) console.log(formatBrowser(state, Object.fromEntries(Object.entries(figures).map(([k, f]) => [k, f.median]))));
  }
  console.log(`\nsummary: ${join(out, 'summary.json')}`);
  return results.runs.some((r) => r.problems.length) ? 1 : 0;
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const code = await main().catch((e) => {
    console.error(e.stack ?? e);
    return 1;
  });
  await cleanup();
  process.exit(code);
}
