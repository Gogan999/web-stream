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
//   --path LIST      direct (encoder and transport in one process) and split (two processes and the
//                    bridge between them, as in the Windows service); default split,direct
//   --audio LIST     kb/s and frame ms; default 192/10,510/20
//   --loss LIST      percent of audio packets the relay drops; default 0
//   --video LIST     kb/s of synthetic video beside the audio; default 0
//   --seconds N      how much audio is scored in each run; default 60
//   --runs N         default 3
//   --buffer MS      the browser's jitterBufferTarget; default what the client leaves it at
//   --bin-dir DIR    where the three examples are; default target/release/examples
//   --out FILE       default target/crackle/<time>.jsonl
import { execFile } from 'node:child_process';
import { appendFile, mkdir, mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs, promisify } from 'node:util';
import { playThroughBrowser } from '../lib/audio.js';
import { RATE, problems, score, scoreBlocks, scoreWire, statsDelta, testSignal, trace } from '../lib/crackle.js';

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
    seconds: { type: 'string', default: '60' },
    runs: { type: 'string', default: '3' },
    buffer: { type: 'string' },
    'bin-dir': { type: 'string', default: join(repo, 'target/release/examples') },
    out: { type: 'string', default: join(repo, 'target/crackle', `${new Date().toISOString().replace(/[:.]/g, '-')}.jsonl`) },
  },
});
const list = (s) => s.split(',').map((v) => v.trim());
const bin = (name) => join(opts['bin-dir'], name + exe);
const seconds = Number(opts.seconds);
const bufferMs = opts.buffer == null ? null : Number(opts.buffer);
const signal = testSignal(LEAD_S + seconds + TAIL_S);
// The lead's last packets are still playing when it ends.
const range = { from: LEAD_S + 0.1, to: LEAD_S + seconds };

// The paths of each arm side by side.
const groups = [];
for (const video of list(opts.video).map(Number)) {
  for (const loss of list(opts.loss).map(Number)) {
    for (const audio of list(opts.audio)) {
      const [kbps, frameMs] = audio.split('/').map(Number);
      groups.push(list(opts.path).map((path) => {
        if (!EXAMPLES[path] || !kbps || !frameMs) throw new Error(`no such arm: ${path} ${audio}`);
        return { path, kbps, frameMs, loss, video };
      }));
    }
  }
}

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
  const dir = await mkdtemp(join(tmpdir(), 'ws-crackle-'));
  try {
    const packetsFile = join(dir, 'packets');
    const samples = [];
    const r = await playThroughBrowser(bin(EXAMPLES[arm.path]), signal, {
      kbps: arm.kbps,
      frameMs: arm.frameMs,
      leadMs: LEAD_S * 1000,
      bufferMs,
      // The only one the split path has, and the host's own.
      mode: 'auto',
      // Each run loses other packets, both paths the same ones.
      loss: arm.loss ? { rate: arm.loss / 100, seed: run } : null,
      cleanRelay: true,
      videoKbps: arm.video,
      tailMs: TAIL_S * 1000,
      packetsFile,
      recorder: 'track',
      onSample: (s) => samples.push({ ...s, at: performance.now() }),
    });
    const last = r.log.match(/STATS .*/g)?.at(-1) ?? '';
    const result = {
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
      trace: trace(samples, r.wire, r.startedAt),
    };
    return { invalid: problems(result), ...result };
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

const sum = (gaps) => gaps.reduce((n, g) => n + g.ms, 0).toFixed(0);
const COLUMNS = [
  ['run', (r) => r.run],
  ['path', (r) => r.arm.path],
  ['audio', (r) => `${r.arm.kbps}/${r.arm.frameMs}`],
  ['loss%', (r) => r.arm.loss],
  ['video', (r) => r.videoKbps],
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
  ['discard', (r) => r.stats.packetsDiscarded],
  ['jb ms', (r) => r.stats.jitterBufferMs?.toFixed(0) ?? '-'],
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
const row = (cells) => console.log(`| ${cells.join(' | ')} |`);

await mkdir(dirname(resolve(opts.out)), { recursive: true });
console.log(`${groups.flat().length} arms, ${opts.runs} runs of ${seconds} s each; every number: ${resolve(opts.out)}\n`);
row(COLUMNS.map(([name]) => name));
row(COLUMNS.map(() => '---'));
for (let run = 1; run <= Number(opts.runs); run++) {
  // Neither path always goes first, in case what ran before matters.
  for (const arm of groups.flatMap((paths, i) => ((run + i) % 2 ? paths : paths.toReversed()))) {
    const at = new Date().toISOString();
    let result;
    try {
      result = { at, run, arm, seconds, bufferMs, ...(await measure(arm, run)) };
      row(COLUMNS.map(([, cell]) => cell(result)));
      if (result.invalid.length) process.exitCode = 1;
      concealments(result);
    } catch (e) {
      result = { at, run, arm, error: e.message };
      row([run, arm.path, `${arm.kbps}/${arm.frameMs}`, arm.loss, arm.video, `FAILED ${e.message.split('\n')[0]}`]);
      process.exitCode = 1;
    }
    await appendFile(opts.out, `${JSON.stringify(result)}\n`);
  }
}
