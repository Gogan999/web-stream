import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import vm from 'node:vm';
import * as P from '../../js/protocol.js';
import { armRuns, inputLatency, parseArgs, runArms, streamedDisplay, videoFigures } from '../hardware/run.mjs';

test('options: a run of --arms gets everything but the options of the call itself', () => {
  const o = parseArgs(['--displays', '0,0;2560,0', '--arms=new=;old=|WS_X=1', '--out', 'x', '--host-arg', '--runs', '--gpu-load', '--runs', '3', '--gap=0', '--skip=mic,input']);
  // The value of --host-arg stays, though it looks like an option of the call.
  assert.deepEqual(o.runArgs, ['--displays', '0,0;2560,0', '--host-arg', '--runs', '--gpu-load', '--skip=mic,input']);
  assert.deepEqual([o.out, o.runs, o.gap, o.armList.length], ['x', 3, 0, 2]);
  assert.deepEqual(o.positions, [[0, 0], [2560, 0]]);
  assert.equal(parseArgs([]).armList, undefined);
  assert.throws(() => parseArgs(['--arms', 'a=']), /needs --out/);
  assert.throws(() => parseArgs(['--runs', '2']), /go with --arms/);
  assert.throws(() => parseArgs(['--arms', 'a=', '--out', 'x', '--runs', '0']), /at least 1/);
  assert.throws(() => parseArgs(['--arms', 'a=', '--out', 'x', '--gap', 'x']), /--gap/);
});

test('options: the extra key presses are off unless asked for, and reach the runs of --arms', () => {
  assert.equal(parseArgs([]).latencyKeys, 0);
  const o = parseArgs(['--latency-keys', '20', '--arms', 'a=', '--out', 'x']);
  assert.equal(o.latencyKeys, 20);
  assert.deepEqual(o.runArgs, ['--latency-keys', '20']);
  for (const bad of ['x', '-1', '1.5']) assert.throws(() => parseArgs([`--latency-keys=${bad}`]), /whole number/);
});

test('the runs of --arms: folder, environment, and an order of options in which the arm wins', () => {
  const o = parseArgs(['--arms', 'new=;old=--fps 30|WS_X=1 WS_DIAG=mine|q=arm', '--out', 'x', '--runs', '2', '--query', 'q=all', '--report', 'r.json']);
  const runs = armRuns(o, (dir) => ({ args: [`--report=${join(dir, 'report.json')}`], env: { WS_DIAG: join(dir, 'ws-diag.log') } }));
  assert.deepEqual(runs.map((r) => r.name), ['1-new', '1-old', '2-old', '2-new']);
  const [first, old] = runs;
  assert.equal(first.dir, join(resolve('x'), '1-new'));
  assert.deepEqual(first.env, { WS_DIAG: join(first.dir, 'ws-diag.log') });
  assert.deepEqual(old.env, { WS_DIAG: 'mine', WS_X: '1' });
  assert.deepEqual(old.args, ['--query', 'q=all', '--report', 'r.json', '--host-arg=--fps', '--host-arg=30', '--query=q=arm&q=all', `--report=${join(old.dir, 'report.json')}`]);
  // Read back as the run reads them.
  const child = parseArgs(old.args);
  assert.deepEqual([child.hostArgs, child.report], [['--fps', '30'], join(old.dir, 'report.json')]);
  assert.equal(new URLSearchParams(child.query).get('q'), 'arm');
});

test('--arms: a line per run, also for one that failed or left no report', async (t) => {
  const dir = await mkdtemp(join(tmpdir(), 'ws-arms-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  // Stands in for the harness: writes what it was given, and fails as its arm says.
  const script = join(dir, 'fake.mjs');
  await writeFile(script, `import { mkdirSync, writeFileSync } from 'node:fs';
    const dir = process.argv.at(-1);
    mkdirSync(dir, { recursive: true });
    if (process.env.FAKE !== 'dies') writeFileSync(dir + '/report.json', JSON.stringify({ problems: process.env.FAKE ? ['p'] : [], args: process.argv.slice(2, -1) }));
    process.exit(process.env.FAKE ? 1 : 0);`);
  const out = join(dir, 'out');
  const o = parseArgs(['--fps', '30', '--arms', 'good=--x;bad=|FAKE=1;dead=|FAKE=dies|q=1', '--out', out, '--gap', '0']);
  const ended = [];
  const how = {
    script, own: (d) => ({ args: [d] }), report: 'report.json', figures: (r) => r, keepAwake: false,
    begin: async ({ name }) => ({ finish: async () => { ended.push(name); } }),
  };
  assert.equal(await runArms(o, how), 1);
  const lines = (await readFile(join(out, 'runs.jsonl'), 'utf8')).trim().split('\n').map((l) => JSON.parse(l));
  assert.deepEqual(lines.map((l) => [l.rep, l.arm, l.dir, l.exit, l.problems, l.args, l.query]), [
    [1, 'good', '1-good', 0, [], ['--fps', '30', '--host-arg=--x'], undefined],
    [1, 'bad', '1-bad', 1, ['p'], ['--fps', '30'], undefined],
    [1, 'dead', '1-dead', 1, ['no report'], undefined, 'q=1'],
  ]);
  assert.deepEqual(ended, ['1-good', '1-bad', '1-dead']);
  // A second call must not add to the first one's runs.
  await assert.rejects(runArms(o, how), /pick a new --out/);
});

test('the browser\'s video figures are those of the window, not since the connection began', () => {
  // Before the window 100 frames that took 50 ms each to decode and 200 ms in the jitter buffer.
  const v0 = {
    framesDecoded: 100, framesDropped: 3, freezeCount: 1, packetsLost: 5, keyFramesDecoded: 1, bytesReceived: 1000,
    totalDecodeTime: 5, jitterBufferDelay: 20, jitterBufferEmittedCount: 100,
  };
  const v1 = {
    framesDecoded: 700, framesDropped: 4, freezeCount: 1, packetsLost: 5, keyFramesDecoded: 2, bytesReceived: 2_501_000,
    totalDecodeTime: 6.5, jitterBufferDelay: 26, jitterBufferEmittedCount: 700, decoderImplementation: 'D3D11', codec: 'video/H265',
  };
  assert.deepEqual(videoFigures(v0, v1, 10), {
    receivedFps: 60, receivedMbps: 2, framesDecoded: 600, framesDropped: 1, freezeCount: 0, packetsLost: 0, keyFrames: 1,
    decoder: 'D3D11', codec: 'video/H265', decodeMsPerFrame: 2.5, jitterBufferMs: 10,
  });
  // No frame in the window, and a browser that doesn't count the decode time.
  const still = videoFigures(v1, v1, 10);
  assert.deepEqual([still.decodeMsPerFrame, still.jitterBufferMs], [null, null]);
  const { totalDecodeTime, ...uncounted } = v1;
  assert.equal(videoFigures(v0, uncounted, 10).decodeMsPerFrame, null);
});

test('the probe reports the busiest video, with its decode time and codec', async () => {
  const window = { RTCPeerConnection: class { addEventListener() {} } };
  vm.runInNewContext(await readFile(new URL('../lib/probe.js', import.meta.url), 'utf8'), {
    window, RTCDataChannel: class {}, performance, document: { readyState: 'loading', addEventListener() {} },
  });
  const pc = new window.RTCPeerConnection();
  const video = (id, bytesReceived, more) => [id, { type: 'inbound-rtp', kind: 'video', bytesReceived, ...more }];
  pc.getStats = async () => new Map([
    video('v', 5000, { codecId: 'c', totalDecodeTime: 1.5 }), video('idle', 0, {}), ['c', { type: 'codec', mimeType: 'video/H265' }],
  ]);
  const { video: v } = await window.__probe.stats();
  assert.deepEqual([v.bytesReceived, v.totalDecodeTime, v.codec], [5000, 1.5, 'video/H265']);
});

test('the streamed display: from the stamps, or what the host said last where none can be read', () => {
  const said = 'INFO streaming display=1 config=VideoConfig { .. }\nINFO streaming display=2 config=VideoConfig { .. }\n';
  assert.equal(streamedDisplay({ displays: [1] }, '', 2), 1);
  assert.equal(streamedDisplay({ displays: [0] }, said, 2), 0);
  assert.equal(streamedDisplay({ displays: [] }, said, 2), 1);
  assert.equal(streamedDisplay({ displays: [] }, '', 2), 0);
  // A display that --displays doesn't have has no source page.
  assert.equal(streamedDisplay({ displays: [] }, said, 1), 0);
});

test('input latency: each message paired with its event by order, or left out', () => {
  const key = (t, down, age = 1) => ({ t, kind: 'key', down, age });
  const sends = [{ t: 100, kind: 'button', down: true, age: 2 }, { t: 101, kind: 'button', down: false, age: null }, key(200, true), key(201, false), key(300, true), key(301, false)];
  const events = [
    { type: 'mousemove', t: 90 }, { type: 'mousedown', t: 110 }, { type: 'mouseup', t: 112 }, { type: 'wheel', t: 120 },
    { type: 'keydown', t: 205 }, { type: 'keyup', t: 207 }, { type: 'keydown', t: 320 }, { type: 'keyup', t: 308 },
  ];
  assert.deepEqual(inputLatency(sends, events), {
    clientMs: { n: 5, p50: 1, p95: 2, max: 2 }, hostMs: { n: 6, p50: 7, p95: 20, max: 20 }, totalMs: { n: 5, p50: 8, p95: 21, max: 21 }, unmatched: {},
  });
  // One key press never arrived: which one can't be known, so none of them counts.
  const short = inputLatency(sends, events.filter((e) => e.t !== 205));
  assert.deepEqual(short.unmatched, { keydown: { sent: 2, arrived: 1 } });
  assert.equal(short.hostMs.n, 4);
  assert.deepEqual(inputLatency([], []).totalMs, { n: 0, p50: null, p95: null, max: null });
});

test('the probe notes clicks and keys as js/protocol.js writes them, and sends everything on', async () => {
  const sent = [];
  class RTCDataChannel {
    constructor(label) { this.label = label; }
    send(data) { sent.push(data); }
  }
  const window = { RTCPeerConnection: class {} };
  vm.runInNewContext(await readFile(new URL('../lib/probe.js', import.meta.url), 'utf8'), {
    window, RTCDataChannel, ArrayBuffer, Uint8Array, performance, document: { readyState: 'loading', addEventListener() {} },
  });
  const input = new RTCDataChannel('input');
  window.event = { type: 'mousedown', timeStamp: performance.now() - 5 };
  input.send(P.mouseButton(0, true));
  window.event = { type: 'pointermove', timeStamp: 0 }; // not the event the message is for
  input.send(P.mouseButton(0, false));
  window.event = undefined;
  input.send(P.key(0x14, true));
  input.send(P.key(0x14, false));
  // Not clicks or keys, and other channels: a file's first byte can be anything.
  for (const other of [P.mouseAbs(0.5, 0.5), P.wheel(0, 120), P.releaseAll()]) input.send(other);
  new RTCDataChannel('file').send(new Uint8Array([5, 0, 0, 1]).buffer);
  new RTCDataChannel('control').send('{}');
  const seen = window.__probe.sends;
  assert.deepEqual(Array.from(seen, (s) => `${s.kind} ${s.down}`), ['button true', 'button false', 'key true', 'key false']);
  assert.ok(seen[0].age >= 5 && seen[0].age < 1000);
  assert.deepEqual(Array.from(seen.slice(1), (s) => s.age), [null, null, null]);
  assert.ok(Math.abs(Date.now() - seen[0].t) < 1000);
  assert.equal(sent.length, 9);
});
