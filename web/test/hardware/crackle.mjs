// Where does the crackle in game audio come from? Sends a known signal through the host's audio path
// into a headless Chromium and scores it at each step: the packets as encoded, the RTP headers on the
// wire, and what the browser played. One row per run; every number goes to a JSON lines file.
//
//   cargo build --release -p ws-transport --example audio_path -p ws-host --example split-audio
//   cargo build --release -p ws-audio --example audio-quality
//   cd web && npm ci && node test/hardware/crackle.mjs
//
// Runs every combination of the lists, interleaved, `--runs` times over, in real time. A run marked
// INVALID lost part of its recording and says nothing about the audio; the exit code is then 1. Each
// concealment is listed under its run with how late the packets around it were.
//
// The split path needs Windows, and its first run may raise a Windows Firewall prompt for
// split-audio.exe: Cancel is fine, everything runs on this machine. Nothing is heard, captured or
// injected, and the installed service is not touched.
//
// Seconds of the signal count from its start, 8 before the scored part. `late` packets are counted
// twice: as they reached the relay, with how many of them came with a bandwidth probe, and as they left
// its link. Node takes a probe in more slowly than it is sent, so some of the first kind are the relay's.
//
//   --path LIST      direct (encoder and transport in one process) and split (two processes and the
//                    bridge between them, as in the Windows service); default split,direct
//   --audio LIST     kb/s and frame ms; default 192/10,510/20
//   --loss LIST      percent of audio packets the relay drops; default 0
//   --video LIST     kb/s of synthetic video beside the audio; default 0
//   --still N        the video is a still picture until this second of the signal; default 0
//   --ceiling BPS    what the sender probes the bandwidth up to; default 27166666, as the host has it at
//                    its 20 Mb/s setting; 0 leaves it to the sender (its default is nearly twice that),
//                    as examples built before this option need
//   --jitter LIST    ms each packet is held up at most, at random and in order, both ways; default 0
//   --rate LIST      kb/s the link to the browser carries, 0 for no limit; default 0. It may change at
//                    seconds of the signal: 60000/68:8000/98:60000
//   --pauses         silences of 0.3, 1, 3 and 10 s in the signal, with the delay after each
//   --seconds N      how much audio is scored in each run; default 60
//   --runs N         default 3
//   --buffer LIST    ms of the browser's jitterBufferTarget; default unset, what the client leaves it
//                    at. Named twice, a value runs twice: how much do equal runs differ?
//   --seed N         which packets the first run loses and holds up, the next ones by N + 1, ...;
//                    default 1
//   --bin-dir DIR    where the three examples are; default target/release/examples
//   --out FILE       default target/crackle/<time>.jsonl
import { execFile } from 'node:child_process';
import { appendFile, mkdir, mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs, promisify } from 'node:util';
import { playThroughBrowser } from '../lib/audio.js';
import { RATE, estimates, lateness, linkTimes, pausePattern, problems, score, scoreBlocks, scoreWire, statsDelta, stretches, testSignal, trace } from '../lib/crackle.js';
import { parseRate } from '../lib/impair.js';

const repo = resolve(dirname(fileURLToPath(import.meta.url)), '../../..');
const exe = process.platform === 'win32' ? '.exe' : '';
// Long enough for the jitter buffer to have settled from the start of the stream.
const LEAD_S = 8;
// Scoring and statistics stop this long before the signal does. What is scored must have been played by
// then however far behind the browser is, and its buffer holds 200 packets: 4 s of 20 ms frames.
const TAIL_S = 5;
const EXAMPLES = { direct: 'audio_path', split: 'split-audio' };

const { values: opts } = parseArgs({
  options: {
    path: { type: 'string', default: 'split,direct' },
    audio: { type: 'string', default: '192/10,510/20' },
    loss: { type: 'string', default: '0' },
    video: { type: 'string', default: '0' },
    still: { type: 'string', default: '0' },
    ceiling: { type: 'string', default: '27166666' },
    jitter: { type: 'string', default: '0' },
    rate: { type: 'string', default: '0' },
    pauses: { type: 'boolean', default: false },
    seconds: { type: 'string', default: '60' },
    runs: { type: 'string', default: '3' },
    buffer: { type: 'string', default: 'unset' },
    seed: { type: 'string', default: '1' },
    'bin-dir': { type: 'string', default: join(repo, 'target/release/examples') },
    out: { type: 'string', default: join(repo, 'target/crackle', `${new Date().toISOString().replace(/[:.]/g, '-')}.jsonl`) },
  },
});
const list = (s) => s.split(',').map((v) => v.trim());
const bin = (name) => join(opts['bin-dir'], name + exe);
const seconds = Number(opts.seconds);
const ceilingBps = Number(opts.ceiling);
const stillS = Number(opts.still);
const pauses = opts.pauses ? pausePattern(LEAD_S, LEAD_S + seconds) : [];
const signal = testSignal(LEAD_S + seconds + TAIL_S, pauses);
// The lead's last packets are still playing when it ends.
const range = { from: LEAD_S + 0.1, to: LEAD_S + seconds, pauses };

// Every combination of `lists`, { name: values }.
const combinations = (lists) => Object.entries(lists).reduce(
  (all, [name, values]) => all.flatMap((arm) => values.map((value) => ({ ...arm, [name]: value }))), [{}]);
const buffers = list(opts.buffer).map((name, i, all) => {
  const bufferMs = name === 'unset' ? null : Number(name);
  if (Number.isNaN(bufferMs)) throw new Error(`no such buffer: ${name}`);
  const before = all.slice(0, i).filter((n) => n === name).length;
  return { buffer: before ? `${name}#${before + 1}` : name, bufferMs };
});
const paths = list(opts.path);
for (const path of paths) if (!EXAMPLES[path]) throw new Error(`no such path: ${path}`);

// The paths and buffers of each arm side by side.
const groups = combinations({
  video: list(opts.video).map(Number),
  rate: list(opts.rate),
  jitter: list(opts.jitter).map(Number),
  loss: list(opts.loss).map(Number),
  audio: list(opts.audio),
}).map(({ audio, ...arm }) => {
  const [kbps, frameMs] = audio.split('/').map(Number);
  if (!kbps || !frameMs || Number.isNaN(arm.jitter)) throw new Error(`no such arm: ${audio}, jitter ${arm.jitter}`);
  parseRate(arm.rate);
  return combinations({ buffer: buffers, path: paths }).map(({ buffer, path }) => ({ path, kbps, frameMs, ...arm, ...buffer }));
});

const floats = (b) => new Float32Array(b.buffer.slice(b.byteOffset, b.byteOffset + b.length));

// The packets as encoded: their timestamps' steps and what they decode to.
async function encoderStep(file, frameMs) {
  const dump = await readFile(file);
  const times = [];
  for (let at = 0; at < dump.length; at += 12 + dump.readUInt32LE(at + 8)) times.push(Number(dump.readBigUInt64LE(at)));
  const steps = times.slice(LEAD_S * 100).map((t, i, all) => (i ? t - all[i - 1] : frameMs * 1000)).slice(1);
  const decoded = `${file}.f32`;
  await promisify(execFile)(bin('audio-quality'), ['decode', file, decoded]);
  return {
    steps: steps.length,
    irregular: steps.filter((s) => s !== frameMs * 1000).length,
    ...score(signal, floats(await readFile(decoded)), range),
  };
}

async function measure(arm, run) {
  // Each run loses other packets, every arm the same ones.
  const seed = Number(opts.seed) + run - 1;
  const rate = parseRate(arm.rate);
  const limited = rate.some(([, kbps]) => kbps);
  const dir = await mkdtemp(join(tmpdir(), 'ws-crackle-'));
  try {
    const packetsFile = join(dir, 'packets');
    const samples = [];
    const r = await playThroughBrowser(bin(EXAMPLES[arm.path]), signal, {
      kbps: arm.kbps,
      frameMs: arm.frameMs,
      leadMs: LEAD_S * 1000,
      bufferMs: arm.bufferMs,
      // The only one the split path has, and the host's own.
      mode: 'auto',
      loss: arm.loss ? { rate: arm.loss / 100, seed } : null,
      link: arm.jitter || limited ? { jitterMs: arm.jitter, rate, seed } : null,
      cleanRelay: true,
      videoKbps: arm.video,
      ceilingBps,
      stillMs: Math.round(stillS * 1000),
      tailMs: TAIL_S * 1000,
      packetsFile,
      recorder: 'track',
      onSample: (s) => samples.push({ ...s, at: performance.now() }),
    });
    const last = r.log.match(/STATS .*/g)?.at(-1) ?? '';
    const bandwidth = estimates(r.log);
    const rows = trace(samples, r.wire, r.startedAt);
    const late = (time) => lateness(r.wire, r.resends, { skip: LEAD_S * 100, frameMs: arm.frameMs, startedAt: r.startedAt, time });
    const result = {
      ceiling: r.log.match(/CEILING (\w+)/)?.[1] ?? 'unknown',
      seed,
      chrome: r.chrome,
      sent: r.sent,
      relayed: r.relayed,
      redundant: /redundant=true/.test(r.log),
      videoKbps: arm.video ? Number(last.match(/video_kbps=(\d+)/)?.[1]) : 0,
      encoder: await encoderStep(packetsFile, arm.frameMs),
      wire: scoreWire(r.wire, { skip: LEAD_S * 100, samples: (RATE / 1000) * arm.frameMs }),
      browser: score(signal, r.recording, range),
      recorder: scoreBlocks(r.blocks),
      stats: statsDelta(r.atLead, r.stats),
      late: late('at'),
      lateOut: late('out'),
      ...bandwidth,
      link: arm.video && limited ? linkTimes(bandwidth, rate, { videoAt: stillS, videoKbps: arm.video }) : null,
      stretches: stretches(rows, range),
      trace: rows,
    };
    return { invalid: problems(result), ...result };
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

const signed = (ms) => (ms == null ? 'none' : `${ms > 0 ? '+' : ''}${ms}`);
const sum = (gaps) => gaps.reduce((n, g) => n + g.ms, 0).toFixed(0);
const COLUMNS = [
  ['run', (r) => r.run],
  ['path', (r) => r.arm.path],
  ['audio', (r) => `${r.arm.kbps}/${r.arm.frameMs}`],
  ['loss%', (r) => r.arm.loss],
  ['video', (r) => r.videoKbps],
  ['jitter', (r) => r.arm.jitter],
  ['rate', (r) => r.arm.rate],
  ['buffer', (r) => r.arm.buffer],
  ['RED', (r) => (r.redundant ? 'yes' : 'no')],
  ['enc ts!=', (r) => `${r.encoder.irregular}/${r.encoder.steps}`],
  ['enc clk/gap/bad/worst', (r) => `${r.encoder.clicks.length}/${r.encoder.gaps.length}/${r.encoder.badWindows}/${r.encoder.worst.db}`],
  ['wire ts!=', (r) => `${r.wire.irregular}/${r.wire.steps}`],
  ['ts err min/med/max', (r) => `${r.wire.errorSamples.min}/${r.wire.errorSamples.median}/${r.wire.errorSamples.max}`],
  ['seq gaps', (r) => r.wire.missing],
  ['clicks', (r) => r.browser.clicks.length],
  ['gaps(ms)', (r) => `${r.browser.gaps.length}(${sum(r.browser.gaps)})`],
  ['moves', (r) => r.browser.moves.length],
  ['skip/rep smp', (r) => `${r.browser.skipped}/${r.browser.repeated}`],
  ['bad 10ms', (r) => `${r.browser.badWindows}/${Math.round(r.browser.seconds * 100)}`],
  ['worst dB', (r) => r.browser.worst.db],
  ['conceal smp', (r) => r.stats.concealedSamples],
  ['silent smp', (r) => r.stats.silentConcealedSamples],
  ['events', (r) => r.stats.concealmentEvents],
  ['ins/rem smp', (r) => `${r.stats.insertedSamplesForDeceleration}/${r.stats.removedSamplesForAcceleration}`],
  ['ins+rem', (r) => r.stats.stretchedSamples],
  ['discard', (r) => r.stats.packetsDiscarded],
  ['jb ms', (r) => r.stats.jitterBufferMs?.toFixed(1) ?? '-'],
  ['target ms', (r) => r.stats.targetMs?.toFixed(1) ?? '-'],
  ['late/with probe/max ms', (r) => `${r.late.late}/${r.late.afterBurst}/${r.late.maxMs}`],
  ['late out/max ms', (r) => `${r.lateOut.late}/${r.lateOut.maxMs}`],
  ['probes', (r) => r.late.bursts.filter((b) => b.at >= range.from).length],
  ['relay behind ms', (r) => r.relayed.overdueMs.toFixed(1)],
  ['link drops', (r) => `${r.relayed.queueDrops}(${r.relayed.audioQueueDrops})`],
  ['cut/recover s', (r) => (r.link ? `${r.link.cutS ?? 'never'}/${r.link.recoverS ?? 'never'}` : '-')],
  ['lowest Mb/s', (r) => (r.link?.lowestBps == null ? '-' : (r.link.lowestBps / 1e6).toFixed(2))],
  ['valid', (r) => (r.invalid.length ? `INVALID: ${r.invalid.join('; ')}` : 'yes')],
];
// Past this the list says no more than the counts do.
const LISTED = 10;
const concealments = ({ trace, arm }) => {
  const rows = trace.filter((r) => r.concealmentEvents && r.to > range.from && r.from < range.to);
  for (const r of rows.slice(0, LISTED)) {
    console.log(`  concealed ${r.concealedSamples} samples in ${r.concealmentEvents} at ${r.from}-${r.to} s: buffer ${r.bufferMs} ms ` +
      `(target ${r.targetMs}), longest wait for a packet ${r.gapMs} ms at ${r.gapAt} s (${arm.frameMs} ms frames)`);
  }
  if (rows.length > LISTED) console.log(`  ... and in ${rows.length - LISTED} more seconds`);
};
const stretched = ({ stretches }) => {
  for (const s of stretches.slice(0, LISTED)) console.log(`  slowed down by ${s.inserted} samples, sped up by ${s.removed} at ${s.from}-${s.to} s`);
  if (stretches.length > LISTED) console.log(`  ... and in ${stretches.length - LISTED} more seconds`);
};
const returned = ({ browser }) => {
  if (!browser.returns.length) return;
  console.log(`  after pauses (s: change of delay, ms until undamaged): ${browser.returns.map((p) => `${p.pauseS}: ${signed(p.byMs)}, ${p.cleanMs ?? 'over 200'}`).join('; ')}`);
};
const row = (cells) => console.log(`| ${cells.join(' | ')} |`);

await mkdir(dirname(resolve(opts.out)), { recursive: true });
console.log(`${groups.flat().length} arms, ${opts.runs} runs of ${seconds} s each; bandwidth ceiling ${ceilingBps || 'left to the sender'}` +
  `${ceilingBps ? ' b/s' : ''}${stillS ? `; still picture until ${stillS} s` : ''}${pauses.length ? `; ${pauses.length} pauses` : ''}; every number: ${resolve(opts.out)}\n`);
row(COLUMNS.map(([name]) => name));
row(COLUMNS.map(() => '---'));
for (let run = 1; run <= Number(opts.runs); run++) {
  // None of a group always goes first, in case what ran before matters.
  const turned = (arms, by) => [...arms.slice(by % arms.length), ...arms.slice(0, by % arms.length)];
  for (const arm of groups.flatMap((arms, i) => turned(arms, run - 1 + i))) {
    const at = new Date().toISOString();
    let result;
    try {
      result = { at, run, arm, seconds, bufferMs: arm.bufferMs, stillS, ...(await measure(arm, run)) };
      row(COLUMNS.map(([, cell]) => cell(result)));
      if (result.invalid.length) process.exitCode = 1;
      concealments(result);
      stretched(result);
      returned(result);
    } catch (e) {
      result = { at, run, arm, error: e.message };
      row([run, arm.path, `${arm.kbps}/${arm.frameMs}`, arm.loss, arm.video, `FAILED ${e.message.split('\n')[0]}`]);
      process.exitCode = 1;
    }
    await appendFile(opts.out, `${JSON.stringify(result)}\n`);
  }
}
