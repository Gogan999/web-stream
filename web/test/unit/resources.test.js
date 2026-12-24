import test from 'node:test';
import assert from 'node:assert/strict';
import {
  aggregateRuns, armFigures, BROWSER_FIGURES, browserSummary, clientRates, countDiag, diagPerSecond, formatBrowser, formatState, hostArgsFor, parseArgs, parseDiag,
  parseDisplays, parseGpuCsv, parseProcCsv, parseThreadCsv, slope, stateSummary, summarizeGpu, summarizeProc,
  threadRates, withThreadRates,
} from '../hardware/resources.mjs';

const MB = 1024 * 1024;

test('options: defaults, values, and what is required', () => {
  const o = parseArgs(['--out', 'x']);
  assert.equal(o.out, 'x');
  assert.equal(o.minutes, 10);
  assert.equal(o.runs, 1);
  assert.equal(o.display, 2);
  assert.equal(o.split, false);
  assert.equal(o.keepAwake, true);
  assert.deepEqual(hostArgsFor(o), ['--codec', 'h264', '--display', '2']);
  const p = parseArgs(['--out=y', '--minutes', '0.5', '--runs=3', '--split', '--display', '1', '--settings', '{"codec":"hevc"}',
    '--host-arg', '--fps', '--host-arg', '30', '--let-displays-sleep']);
  assert.equal(p.minutes, 0.5);
  assert.equal(p.runs, 3);
  assert.deepEqual(p.settings, { codec: 'hevc' });
  assert.equal(p.keepAwake, false);
  assert.deepEqual(hostArgsFor(p), ['--codec', 'h264', '--display', '1', '--split', '--fps', '30']);
  assert.throws(() => parseArgs([]), /--out/);
  assert.throws(() => parseArgs(['--out', 'x', '--runs', '1.5']), /--runs/);
  assert.throws(() => parseArgs(['--out', 'x', '--settings', '[1]']), /--settings/);
  assert.throws(() => parseArgs(['--out', 'x', '--bogus']), /unknown option/);
});

test('counter CSV: columns by header, empty cells null, repeated headers skipped', () => {
  const csv = [
    'time_ms,pid,cpu_pct,private_bytes,working_set,threads,handles,io_bytes_per_s,ctx_switches_per_s',
    '1000,10,1.500,104857600,209715200,40,300,12.5,120.0',
    '1000,11,0.250,52428800,62914560,12,90,0.0,',
    'time_ms,pid,cpu_pct,private_bytes,working_set,threads,handles,io_bytes_per_s,ctx_switches_per_s',
    'garbage',
    '',
  ].join('\r\n');
  const rows = parseProcCsv(csv);
  assert.equal(rows.length, 2);
  assert.deepEqual(rows[0], { t: 1000, pid: 10, cpuPct: 1.5, privateBytes: 104857600, workingSet: 209715200, threads: 40, handles: 300, ioBytesPerSec: 12.5, ctxPerSec: 120 });
  assert.equal(rows[1].ctxPerSec, null);
  assert.deepEqual(parseProcCsv(''), []);
});

test('context switches: threads matched by ID, so one that exits changes no other thread', () => {
  // Three threads; the second exits between the readings and the last one is new. Matched by index,
  // as the counters name them, 103 would be compared with 102's total and add 9000 switches.
  const csv = [
    'time_ms,ts_100ns,pid,threads',
    '1000,134273512610000000,10,101:500 102:1000 103:10000',
    '1000,134273512610000000,11,201:50',
    '11000,134273512710000000,10,101:600 103:10200 104:7000',
    '11000,134273512710000000,11,201:80',
    '21000,134273512810000000,10,101:7',
  ].join('\r\n'); // the last line has no newline: the sampler was killed while writing it
  const readings = parseThreadCsv(csv);
  assert.equal(readings.length, 4);
  assert.deepEqual([...readings[2].threads], [[101, 600], [103, 10200], [104, 7000]]);
  const rates = threadRates(readings);
  assert.deepEqual(rates, [
    { t: 11000, pid: 10, ctxPerSec: 30, threadsAppeared: 1, threadsVanished: 1 },
    { t: 11000, pid: 11, ctxPerSec: 3, threadsAppeared: 0, threadsVanished: 0 },
  ]);
  assert.deepEqual(parseThreadCsv(''), []);

  // On the samples they were taken with, summed over processes, and in the state's summary.
  const row = { cpuPct: 1, privateBytes: MB, workingSet: MB, threads: 3, handles: 1, ioBytesPerSec: 0 };
  const rows = withThreadRates([{ ...row, t: 10000, pid: 10 }, { ...row, t: 11000, pid: 10 }, { ...row, t: 11000, pid: 11 }], rates);
  assert.equal(rows[0].ctxPerSec, undefined);
  const proc = summarizeProc(rows, 0, 20000);
  assert.equal(proc.total.ctxSwitchesPerSec.mean, 33);
  assert.equal(proc.total.threadsAppeared, 1);
  assert.equal(proc.total.threadsVanished, 1);
  assert.equal(proc.processes[11].threadsVanished, 0);
  const s = stateSummary({ proc, diag: null, gpu: null });
  assert.equal(s.threadsVanished, 1);
  assert.match(formatState('r1 parked', s), /cs\/s 33 \(threads \+1 -1\)/);
});

test('context switches: a reused thread ID, no common thread, and a clock that did not move', () => {
  const at = (t, threads, pid = 10) => ({ t, ts: t * 10000, pid, threads: new Map(threads) });
  // 102's total went down: the thread that had the ID is gone and another has it.
  assert.deepEqual(threadRates([at(0, [[101, 10], [102, 900]]), at(10000, [[101, 30], [102, 5]])]),
    [{ t: 10000, pid: 10, ctxPerSec: 2, threadsAppeared: 1, threadsVanished: 1 }]);
  // Nothing to compare is not a rate of 0.
  assert.equal(threadRates([at(0, [[1, 1]]), at(10000, [[2, 1]])])[0].ctxPerSec, null);
  // The same reading twice gives no rate, and the next one is measured from the first.
  assert.deepEqual(threadRates([at(0, [[1, 0]]), at(0, [[1, 0]]), at(20000, [[1, 40]])]).map((r) => r.ctxPerSec), [2]);
});

test('least-squares slope', () => {
  assert.equal(slope([0, 1, 2, 3], [1, 3, 5, 7]), 2);
  assert.equal(slope([0, 1, 2], [5, 5, 5]), 0);
  assert.equal(slope([1], [1]), null);
  assert.equal(slope([2, 2], [1, 3]), null);
  // Noise around a line still gives its slope.
  assert.ok(Math.abs(slope([0, 1, 2, 3, 4], [0, 1.1, 1.9, 3.05, 3.95]) - 0.985) < 1e-9);
});

test('process summary: per process, summed per sample, windowed, and memory growth per hour', () => {
  const rows = [];
  // Two processes, one sample a second for an hour's worth of 600 s steps; the first grows 6 MB/h.
  for (let i = 0; i <= 6; i++) {
    const t = i * 600000;
    rows.push({ t, pid: 10, cpuPct: i === 6 ? 10 : 1, privateBytes: (100 + i) * MB, workingSet: 200 * MB, threads: 40, handles: 300, ioBytesPerSec: 0, ctxPerSec: 100 });
    rows.push({ t, pid: 11, cpuPct: 0.5, privateBytes: 50 * MB, workingSet: 60 * MB, threads: 10, handles: 100, ioBytesPerSec: 0, ctxPerSec: null });
  }
  const s = summarizeProc(rows, 0, Infinity, { 10: 'media', 11: 'network' });
  // t = 0 is outside (from, to]: six samples.
  assert.equal(s.total.samples, 6);
  assert.equal(s.processes[10].role, 'media');
  assert.equal(s.processes[10].privateMB.slopePerHour, 6);
  assert.equal(s.processes[11].privateMB.slopePerHour, 0);
  assert.equal(s.total.threads.mean, 50);
  assert.equal(s.total.handles.max, 400);
  // The network half has no thread figure: the sum is the media half's alone.
  assert.equal(s.total.ctxSwitchesPerSec.mean, 100);
  assert.equal(s.total.ctxSwitchesPerSec.median, 100);
  assert.equal(s.total.cpuPct.p95, 10.5);
  assert.equal(s.total.cpuPct.mean, 3);
  assert.equal(s.total.privateMB.max, 156);
  assert.equal(s.series.length, 6);
  assert.equal(summarizeProc(rows, 600000, 1200000).total.samples, 1);
});

test('diag counts: encodes, repeats and sends per second in a window, and other kinds', () => {
  const log = [
    '1000 0.0 streaming display=2 config=VideoConfig { codec: H264 }',
    '1050 0.05 transport_stats rtt_ms=Some(2) loss=Some(0.0) trouble=Trouble { late_frames: 0 }',
    '1100 0.1 frame idx=1 repeat=false',
    '1200 0.2 send lane=0 idx=1 result=Sent',
    '1300 0.3 frame idx=2 repeat=true',
    '1400 0.4 send lane=0 idx=2 result=Skipped',
    '2100 1.1 frame idx=3 repeat=true',
    '2500 1.5 hold start backlog_ms=3.00',
    '- - diag_dropped lines=4',
    '3000 2.0 frame idx=4 repeat=false',
    'not a diag line at all',
  ].join('\n');
  const { events, dropped } = parseDiag(log);
  assert.equal(dropped, 4);
  assert.equal(events.length, 9);
  const c = countDiag(events, 1000, 3000);
  assert.equal(c.encodes, 3);
  assert.equal(c.repeats, 2);
  assert.equal(c.sends, 2);
  assert.equal(c.encodesPerSec, 1.5);
  assert.equal(c.repeatsPerSec, 1);
  assert.equal(c.sendsPerSec, 1);
  assert.deepEqual(c.sendResults, { Sent: 1, Skipped: 1 });
  assert.deepEqual(c.kinds, { streaming: 1, transport_stats: 1, frame: 3, send: 2, hold: 1 });
  assert.deepEqual(diagPerSecond(events, 1000, 3), [
    { s: 0, encodes: 2, repeats: 1, sends: 2 },
    { s: 1, encodes: 1, repeats: 1, sends: 0 },
    { s: 2, encodes: 1, repeats: 0, sends: 0 },
  ]);
});

test('nvidia-smi CSV: local timestamps, units stripped, N/A as null, medians per window', () => {
  const csv = [
    'timestamp, pstate, clocks.current.graphics [MHz], clocks.current.video [MHz], utilization.gpu [%], utilization.encoder [%], utilization.decoder [%], memory.used [MiB]',
    '2026/12/22 10:00:00.250, P2, 1950 MHz, 1700 MHz, 10 %, 4 %, 0 %, 1200 MiB',
    '2026/12/22 10:00:00.750, P2, 1950 MHz, 1700 MHz, 30 %, 6 %, [N/A], 1210 MiB',
    '2026/12/22 10:00:01.250, P0, 2100 MHz, 1800 MHz, 20 %, 5 %, 2 %, 1220 MiB',
    '2026/12/22 10:00:01',
  ].join('\n');
  const rows = parseGpuCsv(csv);
  assert.equal(rows.length, 3); // not the header, nor the torn last line
  assert.equal(rows[0].t, new Date(2026, 11, 22, 10, 0, 0, 250).getTime());
  assert.deepEqual({ ...rows[1], t: 0 }, { t: 0, pstate: 'P2', grMhz: 1950, videoMhz: 1700, util: 30, enc: 6, dec: null, memMiB: 1210 });
  const g = summarizeGpu(rows.slice(0, 3));
  assert.equal(g.samples, 3);
  assert.equal(g.utilMedian, 20);
  assert.equal(g.encMedian, 5);
  assert.equal(g.decMedian, 0);
  assert.deepEqual(g.pstates, { P2: 2, P0: 1 });
  assert.equal(summarizeGpu(rows, rows[1].t, rows[2].t).samples, 1);
});

test('client rates from two readings', () => {
  const before = { at: 1000, video: { packets: 100, bytes: 100000, headerBytes: 1200 }, audio: { packets: 50, bytes: 5000, headerBytes: 600 }, transportBytes: 120000 };
  const after = { at: 3000, video: { packets: 300, bytes: 350000, headerBytes: 3600 }, audio: { packets: 250, bytes: 25000, headerBytes: 3000 }, transportBytes: 520000 };
  assert.deepEqual(clientRates(before, after), { seconds: 2, videoPktsPerSec: 100, audioPktsPerSec: 100, videoKbps: 1000, audioKbps: 80, wireKbps: 1600 });
  // Without transport stats: payload and RTP headers.
  const r = clientRates({ ...before, transportBytes: null }, { ...after, transportBytes: null });
  assert.equal(r.wireKbps, ((250000 + 2400 + 20000 + 2400) * 8) / 2 / 1000);
  assert.equal(clientRates(null, after), null);
  assert.equal(clientRates(after, after), null);
});

test('displays.ps1 lines', () => {
  const text = [
    '\\\\.\\DISPLAY1 2560x1440@144 at (0,0) primary=True rates=60,120,144',
    '\\\\.\\DISPLAY2 1920x1080@60 at (-1920,180) primary=False rates=60',
    'WARNING: something else',
  ].join('\r\n');
  assert.deepEqual(parseDisplays(text), [
    { name: '\\\\.\\DISPLAY1', width: 2560, height: 1440, hz: 144, x: 0, y: 0, primary: true },
    { name: '\\\\.\\DISPLAY2', width: 1920, height: 1080, hz: 60, x: -1920, y: 180, primary: false },
  ]);
});

test('a state summary, and the per-state figures across runs', () => {
  const rows = [1, 2, 3].map((i) => ({ t: i * 1000, pid: 1, cpuPct: i, privateBytes: 100 * MB, workingSet: 150 * MB, threads: 40, handles: 300, ioBytesPerSec: 10, ctxPerSec: 50 }));
  const proc = summarizeProc(rows, 0, 3000);
  const diag = countDiag(parseDiag('1000 0 frame repeat=true\n2000 0 frame repeat=true\n2500 0 send result=Sent').events, 0, 3000);
  const s = stateSummary({ proc, diag, gpu: summarizeGpu([]), client: { videoPktsPerSec: 10, audioPktsPerSec: 100, wireKbps: 90 } });
  assert.equal(s.cpuPctMean, 2);
  assert.equal(s.privateMBPerHour, 0);
  assert.equal(s.threadsMean, 40);
  assert.equal(s.ctxSwitchesPerSec, 50);
  assert.equal(s.encodesPerSec, 0.67);
  assert.equal(s.repeatsPerSec, 0.67);
  assert.equal(s.sendsPerSec, 0.33);
  assert.equal(s.audioPktsPerSec, 100);
  assert.equal(s.gpuUtilMedian, null);
  assert.match(formatState('r1 static', s), /cpu 2% .* audio pkt\/s 100 {2}wire 90 kb\/s {2}gpu - enc -/);
  const agg = aggregateRuns([
    { run: 1, states: { static: { ...s, cpuPctMean: 1 } } },
    { run: 2, states: { static: { ...s, cpuPctMean: 5 } } },
    { run: 3, states: { static: { ...s, cpuPctMean: 3 }, noclient: { ...s, wireKbps: null } } },
  ]);
  assert.deepEqual(agg.static.cpuPctMean, { runs: [1, 5, 3], median: 3 });
  assert.deepEqual(agg.noclient.wireKbps, { runs: [null], median: null });
});

test('--arms: what each run gets, and what stays with the call', () => {
  const o = parseArgs(['--out', 'x', '--runs=6', '--arms', 'new=;old=--fps 30|WS_G50_PARK=old|a=1', '--gap', '5', '--browser', '--minutes', '2', '--host-arg=--split', '--query', 'diag']);
  assert.deepEqual(o.runArgs, ['--browser', '--minutes', '2', '--host-arg=--split', '--query', 'diag']);
  assert.deepEqual(o.armList.map((a) => a.name), ['new', 'old']);
  assert.deepEqual([o.runs, o.gap, o.browser, o.query], [6, 5, true, 'diag']);
  assert.throws(() => parseArgs(['--out', 'x', '--gap', '5']), /goes with --arms/);
  assert.throws(() => parseArgs(['--out', 'x', '--arms', 'nonsense']), /--arms/);
  assert.equal(parseArgs(['--out', 'x']).armList, undefined);
});

// Two processes of a client browser, a second apart; the sample at 1000 is before the window.
const browserRows = [1000, 2000, 3000].flatMap((t) => [
  { t, pid: 7, cpuPct: t === 1000 ? 90 : 10, privateBytes: 100 * MB, workingSet: 200 * MB, threads: 30, handles: 1, ioBytesPerSec: 0 },
  { t, pid: 8, cpuPct: t === 1000 ? 90 : t / 1000, privateBytes: 50 * MB, workingSet: 80 * MB, threads: 10, handles: 1, ioBytesPerSec: 0 },
]);

test('the client browser: summed over its processes, and each one by its role', () => {
  const s = browserSummary(browserRows, 1000, 3000, { processes: [{ pid: 7, role: 'browser' }, { pid: 8, role: 'GPU' }], appeared: 1, vanished: 0 });
  assert.equal(s.browserCpuPctMean, 12.5);
  assert.equal(s.browserCpuPctP95, 13);
  assert.equal(s.browserPrivateMBMean, 150);
  assert.equal(s.browserWorkingSetMBMean, 280);
  assert.equal(s.browserThreadsMean, 40);
  assert.deepEqual([s.browser.samples, s.browser.appeared, s.browser.vanished], [2, 1, 0]);
  assert.deepEqual(Object.values(s.browser.processes).map((p) => [p.role, p.cpuPct.mean]), [['browser', 10], ['GPU', 2.5]]);
  assert.ok(BROWSER_FIGURES.every((k) => k in s)); // a figure renamed on one side only would read null for ever
  assert.match(formatBrowser('r1 static', s), /browser cpu 12.5% \(p95 13%\) {2}private 150 MB/);
  // Nothing sampled.
  const none = browserSummary([], 0, 1);
  assert.equal(none.browser.samples, 0);
  assert.equal(none.browserCpuPctMean, null);
});

test('the browser figures across runs, beside states without them', () => {
  const s = browserSummary(browserRows, 1000, 3000);
  const agg = aggregateRuns([{ states: { static: s, parked: {} } }, { states: { static: { ...s, browserCpuPctMean: 20.5 } } }], BROWSER_FIGURES);
  assert.deepEqual(agg.static.browserCpuPctMean.runs, [12.5, 20.5]);
  assert.equal(agg.parked.browserCpuPctMean.median, null);
  assert.equal(agg.static.cpuPctMean, undefined);
});

test('the line of an arm: its problems and the flat figures of each state', () => {
  const browser = browserSummary(browserRows, 1000, 3000);
  const r = armFigures({ runs: [{ problems: ['p'], states: { noclient: { cpuPctMean: 1, processes: {} }, static: { cpuPctMean: 2, ...browser } } }] });
  assert.deepEqual(r.problems, ['p']);
  assert.equal(r.states.noclient.cpuPctMean, 1);
  assert.equal(r.states.noclient.wireKbps, null);
  assert.ok(!('browserCpuPctMean' in r.states.noclient) && !('processes' in r.states.noclient));
  assert.equal(r.states.static.browserCpuPctMean, 12.5);
  // A run that failed before any state.
  assert.deepEqual(armFigures({ runs: [{ problems: ['run aborted'], states: {} }] }), { problems: ['run aborted'], states: {} });
});
