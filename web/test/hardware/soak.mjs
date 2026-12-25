// The impaired-link soak through the real host: DXGI capture, NVENC and str0m, as a user gets them,
// with the network between the host and the browser made slow or lossy on purpose (lib/impair.js).
// It replaces the old headroom harness (a synthetic clip, its own encoder loop and a one-way relay,
// GOAL-50 0b) as the source of the impaired-link baselines: jitter buffers, concealment, freezes,
// keyframe requests, late drops and backpressure holds, per link profile, and per arm when two host
// builds or settings are compared.
//
//   cargo build --release -p ws-host --example test-host
//   cd web && npm ci
//   node test/hardware/soak.mjs --out ../soak-base --runs 6
//   node test/hardware/soak.mjs --summarize ../soak-base
//
// The pure parts are exported and unit-tested in test/unit/soak.test.js.
//
// Each run is a fresh host with its own diagnostic log (WS_DIAG), the stamped source page full
// screen on every display, and a headless Chrome as the client with its media going through the
// impairment proxy. The link is clean for --lead seconds (start-up, the first keyframe and the
// bandwidth estimate's ramp are not counted), then the profile is applied and exactly --seconds
// are measured from that moment, so the window includes the adaptation to the new link, as a user
// whose network gets worse sees it. Then everything is closed and the next run starts after --gap.
//
// With --capacity the link's rate then follows a script through the window, so a run can hold a drop
// and a recovery. What it measures is C7: the host's size steps down and up, the ones it took back
// (reversals and flaps, diaglog.mjs sizeSteps), and how long after each rise of the link the first
// step up came. A drop to a size and a return after the link recovered are both right, so one
// reversal per recovery is not a fault; a flap is.
//
// With --swell the link's delay rises and falls again and again, as a mobile link's does, without any
// loss of rate. str0m can take that for congestion and cut its estimate to a fraction; host.target
// (diaglog.mjs encoderTarget) says how long the encoder was then asked for next to nothing, and how
// long it took to come back. --motion and --sound noise make the stream what it is for someone who
// shakes a window in a game: a picture that moves and stops, beside sound at its full rate. The motion
// and the swells both start with the window, so the arms of a repetition meet the same ones.
// host.target.starved counts only the time in which the picture moved and the link carried more than the
// target (wantedTargets below): a low target is no fault while nothing happens or on a link that is that slow.
//
// With --drift the link's rate wanders, as a phone's does while it moves. With a deep queue (the profile's
// fourth figure, e.g. 2000 ms) nothing is lost then and a rate too high shows as delay, which is how a base
// station mostly treats a phone. run.json has the rates (linkRates).
//
// Order: for each repetition, for each profile, every arm in turn (A B A B ...), so slow drift of
// the machine (clocks, temperature, background work) spreads over the arms instead of landing on
// one. The proxy's random generator is seeded seedBase + rep * 100 + profileIndex: the same for
// every arm of one repetition and profile, so the arms see the same loss pattern (a paired
// comparison); a different one for each repetition, so the repetitions are independent.
//
// Written to --out: plan.json (options and run order), soak.jsonl (one line per run, appended as
// runs finish), and a folder per run, <rep>-<profile>-<arm>/, holding run.json (everything below,
// plus per-second samples), conditions.json and gpu.csv (common.mjs), ws-diag.log and host.log.
// Per run: the window [from, to] (wall-clock ms); the client's getStats deltas over it (video:
// frames decoded and dropped, freezes, PLI/FIR/NACK, packets, bytes, keyframes, jitter buffer, and the
// gaps between pictures (interFrame);
// audio: concealed, silent concealed, time-stretch, packets lost, and the jitter buffer's delay and
// NetEq's target for it: the mean over the window, and the p95 of the per-second means (ajbP95,
// ajbTargetP95), which a short spell of high delay moves and the mean hides); each second's frame
// size, video rate and audio figures, so resolution steps show; the stamp figures (lib/metrics.js);
// the proxy's counts, and the queue of its bottleneck (proxy.queueMs, the R6 guardrail "relay qP95": how
// long each packet to the browser waited and took on the link, 0 on an unlimited one; one the full queue
// dropped is in the counts only); and the host's own counts from its diag log inside the window
// (diaglog.mjs), plus the pacer's queue age over the connection's first 15 s (pacerAgeOpeningMs) apart
// from the window's.
// A run that measured nothing (video under 100 kb/s, no stamped frame, an error, no media through
// the proxy) is kept and marked valid: false with its reasons, never dropped. So is a run whose
// capture broke in the window (the host's diag log has a dxgi_lost or capture_error line in it, a resize
// that lost the capture or a capture that only came back then (diaglog.mjs captureBreaks), or the host
// exited): a display that powers off (a panel's own power saving, which keepDisplaysAwake
// can't stop, or one that was already off), a desktop switch or UAC prompt, or an encoder rebuild
// stalls the stream for a while but usually still leaves 100 kb/s and some stamps. Its freezes,
// PLIs and recovery IDRs would then be pooled as if the link profile had caused them, and those
// rare-event counts are what the R5 tests run on. With HEVC, whose stamps can all be unreadable, frames
// decoded are enough: such a run is valid, without stamp figures, and has a warning.
//
// It steals the displays for the whole soak (every run opens full-screen windows) and keeps them
// from blanking (common.mjs keepDisplaysAwake), so leave the machine alone. The page on the captured
// display stays in front of every other window while a run goes on (keepOnTop): a terminal over it would hide
// the stamps. run.json says how often one had got in front (sourceRaised). Windows Firewall may
// ask about test-host.exe the first time: Cancel is fine, everything runs on this machine.
//
// Options:
//   --out DIR           where the results go (required; must not already hold a soak.jsonl)
//   --profiles LIST     link profiles, comma separated, each rateKbps:lossPct:rttMs[:queueMs]. rate 0
//                       is unlimited; the loss is random, both ways; the RTT is added as half each way;
//                       queueMs is the bottleneck's buffer (default 300). Default
//                       "4000:3:20,2000:0:20,8000:0:20,4000:1:20,0:3:20"
//   --capacity LIST     change every profile's rate during the window: "kbps@seconds,...", the rate from
//                       that many seconds into the window on (0 is unlimited). The profile's own rate
//                       holds until the first entry; its loss, RTT and queue stay. For the picture to
//                       step up again the default minScale must be lowered, the window must be long
//                       enough (a step up waits 10 s or more, scale.rs, after the estimate has grown),
//                       and the last rate high enough: 1080p60 needs an estimate of about 10 Mb/s. e.g.
//                       --profiles 20000:0:20 --capacity 2000@20,20000@50 --seconds 140
//                       --settings '{"minScale":0}'
//   --swell H/R/I       in the window, make the delay to the browser swell again and again: by about H ms,
//                       rising in about R ms and falling as fast, one about every I s (impair.js createSwell:
//                       the seed varies all three). Nothing is lost by it. e.g. 50/400/12
//   --drift L/H/E       in the window, a rate that wanders between L and H kb/s, on to another about every
//                       E s (impair.js createDrift, seeded), in place of the profile's; not with --capacity.
//                       e.g. --profiles 0:0:60:2000 --drift 2000/24000/4
//   --calm-lead         the lead has the link's round trip, rate and queue already, but no loss, swells or
//                       drift yet. Without it the round trip jumps from nothing to the profile's as the
//                       window starts: the estimate is cut for that, and a host that compares the round trip
//                       with its smallest of the last minutes finds it too long for the whole window
//   --exact-link        send each packet of the link on within a fraction of a ms of when it is due, as
//                       --swell and --drift do by themselves, in place of timers that are up to 16 ms late.
//                       It keeps a core busy. So that links with and without a swell can be compared
//   --link-name NAME    what the folders and the summary call the link, in place of the name made of its
//                       figures, which a long --capacity makes too long for a path. One profile only
//   --arms LIST         "name=<host args>[|ENV=V ...[|<query>]];name2=..." host args separated by
//                       spaces, then optional environment for that host after a |, then what to add
//                       to the client page's address after another. Default one arm, "base=".
//                       e.g. "base=;rt=|WS_GPU_PRIORITY=realtime;page=||WS_G50_WATCHDOG=old"
//   --query Q           added to the client page's address in every run, after the arm's own, which
//                       counts where both set the same thing. With diag in either, the page's log is
//                       saved as client-diag.log in the run's folder
//   --runs N            repetitions of the whole profile x arm set (default 1)
//   --seconds S         the impaired window measured (default 50)
//   --lead S            clean link before the impairment, not measured (default 15)
//   --shaped-lead       the lead runs on the profile too, from before the browser connects, so the
//                       window measures the steady state on that link; without it, the window
//                       starts with a step from a clean link (where the estimate has grown to
//                       20+ Mb/s) down to the profile, which measures recovery from a capacity drop
//   --gap S             pause between runs, for the GPU to settle (default 10)
//   --seed-base N       first proxy seed (default 0); see Order
//   --beep-every N      seconds between the source's 100 ms beeps (default 1). Opus DTX starts 2.2 s
//                       into digital silence, so 1 never reaches it and 6 does
//   --motion ON/OFF     the picture moves for ON seconds and holds still for OFF, over and over, starting
//                       with the window (default on: it always moves; off: it never does)
//   --sound noise       quiet noise under the beeps, without a pause: Opus then sends near its set bitrate,
//                       which --settings '{"audioKbps":"510","audioFrame":"20"}' sets (default beeps)
//   --sound-device NAME play the source's sound on this output device (its whole name) and capture it there,
//                       instead of the default one. With a virtual one nothing is heard, e.g. "Speakers
//                       (Steam Streaming Speakers)"
//   --display N         the host display captured, as the host numbers them, from 1 (default 2)
//   --size WxH --fps N --kbps N   what the client asks for, and the host starts at (default 1920x1080 60 20000)
//   --settings JSON     client settings merged over the defaults: {"codec":"h264","minScale":100}, plus
//                       the size, fps and bitrate above. h264, because Auto switches headless Chrome to
//                       HEVC mid-session and no stamp is readable after; minScale 100, because the
//                       client-decode bottleneck would otherwise shrink the stream on a busy PC.
//   --host-bin FILE     the host (default target/release/examples/test-host[.exe]). Every run also
//                       gets --codec h264 --display N before the arm's own arguments.
//   --web-root DIR      the web client that host serves (default this checkout's web/). A --host-bin of
//                       another version needs the page it came with
//   --chrome FILE       a Chrome to use instead of the installed Google Chrome
//   --displays "x,y;..." top-left corner of each display to cover with a source page (default: every
//                       display displays.ps1 lists)
//   --no-keep-awake     don't hold the displays on
//   --summarize DIR     print the aggregate of DIR/soak.jsonl and exit: per profile x arm, the valid
//                       runs, median and range of the per-run figures, and pooled event counts with
//                       their exposure (frames, seconds) for a Poisson or negative-binomial test later
import { appendFileSync, existsSync, readFileSync } from 'node:fs';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { parseCapacity, parseDrift, parseSwell, playCapacity, startImpairment } from '../lib/impair.js';
import { percentile, pictureSign, summarize } from '../lib/metrics.js';
import { hostCounters, LOW_KBPS, parseLog } from './diaglog.mjs';

const DEFAULT_PROFILES = '4000:3:20,2000:0:20,8000:0:20,4000:1:20,0:3:20';

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
// What lib/host.js and common.mjs export. Both import Playwright, so main() loads them for a soak
// only: the unit tests and --summarize work without it.
let harness;

// Whether the host scaled the stream below the size the client asked for at any point in the
// window (the stamps can't be read then, and a misread gives nonsense latencies).
function scaledDown(r) {
  const hs = r.heights ?? [];
  return hs.length > 0 && Math.min(...hs) < Math.max(...hs, Number(String(r.settings?.resolution ?? 0)) || 0);
}
// A run counts in the summary if it is valid, or (soak.jsonl written before scaled-down runs were
// kept) its only reason was the unreadable stamps of a scaled-down stream.
function inSummary(r) {
  return r.valid || (scaledDown(r) && r.reasons.length === 1 && r.reasons[0] === 'no stamped frames in the window');
}

export function parseArgs(argv) {
  const o = { profiles: DEFAULT_PROFILES, arms: 'base=', runs: 1, seconds: 50, lead: 15, gap: 10, seedBase: 0, display: 2, beepEvery: 1, motion: 'on', sound: 'beeps',
    size: '1920x1080', fps: 60, kbps: 20000, settings: {}, keepAwake: true };
  for (let i = 0; i < argv.length; i++) {
    const [flag, inline] = argv[i].split(/=(.*)/s);
    const val = () => {
      const v = inline ?? argv[++i];
      if (v == null) throw new Error(`${flag} needs a value`);
      return v;
    };
    const number = () => {
      const v = Number(val());
      if (!Number.isFinite(v)) throw new Error(`${flag} is a number`);
      return v;
    };
    switch (flag) {
      case '--out': o.out = val(); break;
      case '--profiles': o.profiles = val(); break;
      case '--capacity': o.capacity = val(); break;
      case '--swell': o.swell = val(); break;
      case '--drift': o.drift = val(); break;
      case '--calm-lead': o.calmLead = true; break;
      case '--exact-link': o.exactLink = true; break;
      case '--link-name': o.linkName = val(); break;
      case '--arms': o.arms = val(); break;
      case '--query': o.query = val(); break;
      case '--runs': o.runs = number(); break;
      case '--seconds': o.seconds = number(); break;
      case '--lead': o.lead = number(); break;
      case '--shaped-lead': o.shapedLead = true; break;
      case '--gap': o.gap = number(); break;
      case '--seed-base': o.seedBase = number(); break;
      case '--display': o.display = number(); break;
      case '--beep-every': o.beepEvery = number(); break;
      case '--motion': o.motion = val(); break;
      case '--sound': o.sound = val(); break;
      case '--sound-device': o.soundDevice = val(); break;
      case '--size': o.size = val(); break;
      case '--fps': o.fps = number(); break;
      case '--kbps': o.kbps = number(); break;
      case '--settings': o.settings = JSON.parse(val()); break;
      case '--host-bin': o.hostBin = val(); break;
      case '--web-root': o.webRoot = val(); break;
      case '--chrome': o.chrome = val(); break;
      case '--displays': o.displays = val(); break;
      case '--no-keep-awake': o.keepAwake = false; break;
      case '--summarize': o.summarize = val(); break;
      default: throw new Error(`unknown option ${argv[i]}`);
    }
  }
  if (o.summarize) return o;
  if (!o.out) throw new Error('--out DIR is required');
  const [w, h] = o.size.split('x').map(Number);
  if (!w || !h) throw new Error('--size is WxH');
  o.height = h;
  if (!(o.runs >= 1) || !(o.seconds > 0) || !(o.lead >= 0) || !(o.gap >= 0)) throw new Error('--runs >= 1, --seconds > 0, --lead and --gap >= 0');
  o.profileList = parseProfiles(o.profiles);
  if (o.capacity != null) {
    const capacity = parseCapacity(o.capacity);
    const late = capacity.find((s) => s.atS >= o.seconds);
    if (late) throw new Error(`--capacity: ${late.rateKbps}@${late.atS} is not inside the ${o.seconds} s window`);
    // In the label, so the runs' folders and the summary's groups say which script they ran.
    const label = capacity.map((s) => `${s.rateKbps}@${s.atS}`).join('-');
    o.profileList = o.profileList.map((p) => ({ ...p, label: `${p.label}-cap${label}`, capacity }));
  }
  if (o.swell != null) {
    const swell = parseSwell(o.swell);
    o.profileList = o.profileList.map((p) => ({ ...p, label: `${p.label}-swell${o.swell.trim().replaceAll('/', 'x')}`, swell }));
  }
  if (o.drift != null) {
    if (o.capacity != null) throw new Error('--drift and --capacity both set the rate: use one');
    const drift = parseDrift(o.drift);
    o.profileList = o.profileList.map((p) => ({ ...p, label: `${p.label}-drift${o.drift.trim().replaceAll('/', 'x')}`, drift }));
  }
  if (o.linkName != null) {
    if (o.profileList.length > 1) throw new Error('--link-name is for a single profile');
    if (!/^\w[\w.-]*$/.test(o.linkName)) throw new Error(`--link-name: "${o.linkName}" must be letters, digits, _, . or - (it names folders)`);
    o.profileList[0].label = o.linkName;
  }
  o.sourceQuery = sourceQuery(o);
  o.armList = parseArms(o.arms);
  if (o.displays) {
    o.positions = o.displays.split(';').map((p) => p.split(',').map(Number));
    if (o.positions.some((p) => p.length !== 2 || p.some(Number.isNaN))) throw new Error('--displays is "x,y;x,y"');
  }
  return o;
}

// What the source page's address gets besides its display (source.html), by default only the beeps.
export function sourceQuery({ beepEvery, motion, sound, soundDevice }) {
  if (motion !== 'on' && motion !== 'off' && !/^[1-9]\d*\/[1-9]\d*$/.test(motion)) throw new Error(`--motion: "${motion}" is not on, off or ON/OFF in whole seconds`);
  if (sound !== 'beeps' && sound !== 'noise') throw new Error(`--sound: "${sound}" is not beeps or noise`);
  return `&beep=${beepEvery}${motion === 'on' ? '' : `&motion=${motion === 'off' ? '0/1' : motion}`}${sound === 'noise' ? '&sound=noise' : ''}`
    + (soundDevice ? `&sink=${encodeURIComponent(soundDevice)}` : '');
}

// From when on which target of the encoder is too low, for diaglog.mjs starvedTarget: { t (Unix ms), lowKbps },
// where 0 is when nothing more is wanted. That is while the source holds still (`motion` as given to --motion,
// counted from `motionAt`). While it moves, the target is too low under LOW_KBPS, or, on a link that carries
// little, under two thirds of what the sound leaves of it: at 1.5 Mb/s with 510 kb/s of sound a good host
// is under 1 Mb/s all the time. quarterKbps is a quarter of what there is, by the link and the `kbps` set. `link` is its rate over time, { t, rateKbps }, 0 for unlimited.
const FAIR_SHARE = 2 / 3;
export function wantedTargets({ from, to, link, motion, motionAt, audioKbps = 0, kbps = Infinity }) {
  const [on, off] = motion === 'on' ? [1, 0] : motion === 'off' ? [0, 1] : motion.split('/').map((s) => 1000 * s);
  const moves = (t) => on && (!off || (((t - motionAt) % (on + off)) + on + off) % (on + off) < on);
  const turns = [];
  if (on && off) for (let t = motionAt; t < to; t += on + off) turns.push(t, t + on);
  return [...new Set([from, ...link.map((l) => l.t), ...turns])].filter((t) => t >= from && t < to).sort((a, b) => a - b).map((t) => {
    const rate = (link.findLast((l) => l.t <= t) ?? link[0])?.rateKbps || Infinity;
    const left = moves(t) ? Math.max(0, rate - audioKbps) : 0;
    return { t, lowKbps: Math.round(Math.min(LOW_KBPS, FAIR_SHARE * left)), quarterKbps: Math.round(Math.min(kbps, left) / 4) };
  });
}

// What the link is during the lead: clean, or the profile's (--shaped-lead), or that at rest (--calm-lead).
export function leadShape(shape, { shapedLead, calmLead }) {
  if (shapedLead) return shape;
  if (!calmLead) return {};
  const { delayMs, rateKbps, queueMs, exact } = shape;
  return { delayMs, rateKbps, queueMs, ...(exact ? { exact } : {}) };
}

// "4000:3:20[:300]" -> { label: '4000-3-20', rateKbps: 4000, lossPct: 3, rttMs: 20, queueMs: 300 }.
function parseProfiles(s) {
  const list = s.split(',').map((p) => p.trim()).filter(Boolean).map((p) => {
    const parts = p.split(':').map(Number);
    if (parts.length < 3 || parts.length > 4 || parts.some((v) => !Number.isFinite(v) || v < 0)) {
      throw new Error(`--profiles: "${p}" is not rateKbps:lossPct:rttMs[:queueMs]`);
    }
    const [rateKbps, lossPct, rttMs, queueMs = 300] = parts;
    return { label: parts.length === 4 ? `${rateKbps}-${lossPct}-${rttMs}-q${queueMs}` : `${rateKbps}-${lossPct}-${rttMs}`, spec: p, rateKbps, lossPct, rttMs, queueMs };
  });
  if (!list.length) throw new Error('--profiles is empty');
  if (new Set(list.map((p) => p.label)).size !== list.length) throw new Error('--profiles lists a profile twice');
  return list;
}

// "base=;p3=--preset p3|WS_X=1 WS_Y=2" -> [{ name: 'base', args: [], env: {} }, { name: 'p3', args: [...], env: {...} }].
// `query` is there only for an arm that has one. run.mjs and connects.mjs take the same list.
export function parseArms(s) {
  const list = s.split(';').map((a) => a.trim()).filter(Boolean).map((a) => {
    const eq = a.indexOf('=');
    if (eq <= 0) throw new Error(`--arms: "${a}" is not name=<host args>[|ENV=V ...[|<query>]]`);
    const name = a.slice(0, eq).trim();
    if (!/^[\w.]+$/.test(name)) throw new Error(`--arms: the name "${name}" must be letters, digits, _ or . (it names folders)`);
    const [args = '', envs = '', query = '', ...more] = a.slice(eq + 1).split('|');
    if (more.length) throw new Error(`--arms: arm ${name} has more than three parts between |`);
    const env = {};
    for (const kv of envs.split(/\s+/).filter(Boolean)) {
      const i = kv.indexOf('=');
      if (i <= 0) throw new Error(`--arms: "${kv}" in arm ${name} is not ENV=V`);
      env[kv.slice(0, i)] = kv.slice(i + 1);
    }
    return { name, args: args.split(/\s+/).filter(Boolean), env, ...(query.trim() ? { query: query.trim() } : {}) };
  });
  if (!list.length) throw new Error('--arms is empty');
  if (new Set(list.map((a) => a.name)).size !== list.length) throw new Error('--arms names an arm twice');
  return list;
}

// What the client page's address gets in a run of `arm`: its own, then `common` (--query). In that
// order because the page takes the first of a repeated parameter, and an arm must be able to differ.
export const queryFor = (common, arm) => [arm.query, common].filter(Boolean).join('&');

// `runs` repetitions of `arms` for the harnesses without link profiles, each starting one arm
// further on (A B C, B C A, C A B, ...), so that no arm always goes first.
export function armOrder(arms, runs) {
  const order = [];
  for (let rep = 1; rep <= runs; rep++) {
    for (let i = 0; i < arms.length; i++) order.push({ rep, arm: arms[(rep - 1 + i) % arms.length] });
  }
  return order;
}

// Every run in the order it happens (see Order in the header).
function runOrder(o) {
  const order = [];
  for (let rep = 1; rep <= o.runs; rep++) {
    o.profileList.forEach((profile, pi) => {
      for (const arm of o.armList) order.push({ rep, profile, arm, seed: o.seedBase + rep * 100 + pi, dir: `${rep}-${profile.label}-${arm.name}` });
    });
  }
  return order;
}

// In the client page: the busiest inbound stream of each kind (an idle lane can sit beside the
// live one; the same rule as probe.js), with every field this harness reads, its codec, the
// selected pair's RTT, and the moment the figures were taken. probe.js's stats() has no FIR,
// silent concealment, time-stretch or jitter-buffer target, so this reads getStats itself, from
// the peer connections probe.js keeps.
async function pageStats() {
  const KEEP = ['packetsReceived', 'packetsLost', 'bytesReceived', 'framesReceived', 'framesDecoded', 'framesDropped', 'keyFramesDecoded',
    'freezeCount', 'totalFreezesDuration', 'pauseCount', 'totalPausesDuration', 'pliCount', 'firCount', 'nackCount',
    'jitterBufferDelay', 'jitterBufferEmittedCount', 'jitterBufferTargetDelay', 'jitterBufferMinimumDelay', 'totalDecodeTime',
    'totalInterFrameDelay', 'totalSquaredInterFrameDelay', 'framesRendered', 'concealedSamples', 'silentConcealedSamples', 'concealmentEvents', 'insertedSamplesForDeceleration',
    'removedSamplesForAcceleration', 'totalSamplesReceived', 'totalSamplesDuration', 'retransmittedPacketsReceived',
    'frameWidth', 'frameHeight', 'decoderImplementation', 'codecId'];
  const t = performance.timeOrigin + performance.now();
  const P = window.__probe;
  const pc = P && (P.pcs.findLast((p) => p.connectionState === 'connected') || P.pcs.at(-1));
  if (!pc) return { t, video: null, audio: null, rttMs: null };
  const report = await pc.getStats();
  const out = { t, video: null, audio: null, rttMs: null };
  report.forEach((r) => {
    if (r.type === 'inbound-rtp' && (r.kind === 'video' || r.kind === 'audio') && (r.bytesReceived ?? 0) >= (out[r.kind]?.bytesReceived ?? -1)) {
      const o = {};
      for (const k of KEEP) if (r[k] !== undefined) o[k] = r[k];
      out[r.kind] = o;
    } else if (r.type === 'candidate-pair' && r.nominated && r.state === 'succeeded') {
      out.rttMs = r.currentRoundTripTime != null ? r.currentRoundTripTime * 1000 : null;
    }
  });
  for (const kind of ['video', 'audio']) {
    const c = out[kind]?.codecId && report.get(out[kind].codecId);
    if (c) Object.assign(out[kind], { mimeType: c.mimeType, clockRate: c.clockRate });
  }
  return out;
}

const round = (v, d = 1) => (v == null || !Number.isFinite(v) ? null : Math.round(v * 10 ** d) / 10 ** d);
const delta = (a, b, k) => (typeof a?.[k] === 'number' && typeof b?.[k] === 'number' ? b[k] - a[k] : null);
const ratioMs = (num, den) => (num != null && den ? (num / den) * 1000 : null);
const perSec = (n, secs) => (n != null && secs > 0 ? n / secs : null);

// How evenly the pictures followed each other between two readings of the video (B13), from the
// browser's running sum of the gaps between them: that sum, the mean gap, and where the browser also
// sums the squares, the gaps' standard deviation (0 is perfectly even). The gaps are counted by the frames
// rendered, or by the frames decoded in a browser that doesn't count those; `interFrameCount` says
// which. Empty without the sum.
export function interFrame(v0, v1) {
  const sum = delta(v0, v1, 'totalInterFrameDelay');
  if (sum == null) return {};
  const count = delta(v0, v1, 'framesRendered') == null ? 'framesDecoded' : 'framesRendered';
  const n = delta(v0, v1, count);
  const squares = delta(v0, v1, 'totalSquaredInterFrameDelay');
  const variance = squares != null && n > 0 ? Math.max(0, squares / n - (sum / n) ** 2) : null;
  return {
    interFrameMs: round(sum * 1000), interFrameSquaredMs2: squares == null ? null : round(squares * 1e6),
    interFrameCount: count, interFrames: n,
    interFrameMeanMs: round(ratioMs(sum, n), 2), interFrameSdMs: variance == null ? null : round(Math.sqrt(variance) * 1000, 2),
  };
}

// The strip at the top that has the stamps, as the client shows it at this moment, to see why they can't be read:
// mostly a window in front of the source page. Only the strip, since the rest may show what is nobody's business.
async function saveStrip(page, file) {
  const jpeg = await page.evaluate(() => {
    const video = document.getElementById('video');
    const c = document.createElement('canvas');
    [c.width, c.height] = [video.videoWidth, Math.ceil(video.videoWidth / 16)]; // the two rows of 32 cells
    c.getContext('2d').drawImage(video, 0, 0);
    return c.toDataURL('image/jpeg', 0.8).split(',')[1];
  });
  await writeFile(file, Buffer.from(jpeg, 'base64'));
}

// The client figures over [s0, s1]: counter deltas and the means a jitter buffer reports.
function clientDeltas(s0, s1) {
  const secs = (s1.t - s0.t) / 1000;
  const v0 = s0.video, v1 = s1.video, a0 = s0.audio, a1 = s1.audio;
  const dv = (k) => delta(v0, v1, k);
  const da = (k) => delta(a0, a1, k);
  // Audio counters are in samples at the codec's clock (48 kHz for Opus).
  const rate = a1?.clockRate || 48000;
  const samplesMs = (k) => (da(k) == null ? null : round((da(k) / rate) * 1000));
  const video = v1 && v0 ? {
    framesDecoded: dv('framesDecoded'), framesDropped: dv('framesDropped'), framesReceived: dv('framesReceived'),
    freezeCount: dv('freezeCount'), freezeMs: dv('totalFreezesDuration') == null ? null : round(dv('totalFreezesDuration') * 1000),
    pauseCount: dv('pauseCount'),
    pliCount: dv('pliCount'), firCount: dv('firCount'), nackCount: dv('nackCount'),
    packetsLost: dv('packetsLost'), packetsReceived: dv('packetsReceived'), bytesReceived: dv('bytesReceived'),
    retransmittedPacketsReceived: dv('retransmittedPacketsReceived'),
    keyFramesDecoded: dv('keyFramesDecoded'),
    vjbMs: round(ratioMs(dv('jitterBufferDelay'), dv('jitterBufferEmittedCount')), 2),
    vjbTargetMs: round(ratioMs(dv('jitterBufferTargetDelay'), dv('jitterBufferEmittedCount')), 2),
    decodeMsPerFrame: round(ratioMs(dv('totalDecodeTime'), dv('framesDecoded')), 2),
    fps: round(perSec(dv('framesDecoded'), secs)),
    ...interFrame(v0, v1),
    decoder: v1.decoderImplementation ?? null,
    codec: v1.mimeType ?? null,
    codecAtStart: v0.mimeType ?? null,
    size: v1.frameWidth ? `${v1.frameWidth}x${v1.frameHeight}` : null,
  } : null;
  const audio = a1 && a0 ? {
    concealedMs: samplesMs('concealedSamples'), silentConcealedMs: samplesMs('silentConcealedSamples'),
    concealmentEvents: da('concealmentEvents'),
    insertedForDecelerationMs: samplesMs('insertedSamplesForDeceleration'), removedForAccelerationMs: samplesMs('removedSamplesForAcceleration'),
    receivedMs: samplesMs('totalSamplesReceived'),
    packetsLost: da('packetsLost'), packetsReceived: da('packetsReceived'), bytesReceived: da('bytesReceived'),
    ajbMs: round(ratioMs(da('jitterBufferDelay'), da('jitterBufferEmittedCount')), 2),
    ajbTargetMs: round(ratioMs(da('jitterBufferTargetDelay'), da('jitterBufferEmittedCount')), 2),
    ajbMinimumMs: round(ratioMs(da('jitterBufferMinimumDelay'), da('jitterBufferEmittedCount')), 2),
    codec: a1.mimeType ?? null,
  } : null;
  return {
    seconds: round(secs, 3),
    video,
    audio,
    videoKbps: video?.bytesReceived != null ? round((video.bytesReceived * 8) / secs / 1000) : null,
    audioKbps: audio?.bytesReceived != null ? round((audio.bytesReceived * 8) / secs / 1000) : null,
    rttMs: s1.rttMs != null ? round(s1.rttMs) : null,
  };
}

// Exactly `seconds` of the stream, with a sample every second: the edges give the deltas, the rest
// show resolution steps and the rate as they happen. The schedule is kept against the window's
// start so a slow getStats doesn't stretch the window.
async function measure(client, seconds) {
  const samples = [await client.evaluate(pageStats)];
  const start = Date.now();
  for (let i = 1; i <= seconds; i++) {
    await sleep(Math.max(0, start + i * 1000 - Date.now()));
    samples.push(await client.evaluate(pageStats));
  }
  const perSecond = samples.slice(1).map((s, i) => {
    const p = samples[i];
    const secs = (s.t - p.t) / 1000;
    const bytes = delta(p.video, s.video, 'bytesReceived');
    return {
      t: Math.round(s.t),
      w: s.video?.frameWidth ?? null,
      h: s.video?.frameHeight ?? null,
      kbps: bytes == null ? null : round((bytes * 8) / secs / 1000),
      fps: round(perSec(delta(p.video, s.video, 'framesDecoded'), secs)),
      freezes: delta(p.video, s.video, 'freezeCount'),
      audio: audioSecond(p.audio, s.audio),
    };
  });
  return { from: samples[0].t, to: samples.at(-1).t, first: samples[0], last: samples.at(-1), perSecond };
}

// One second of the audio stream, between two pageStats readings. The jitter-buffer figures are the
// means over that second (getStats keeps running sums over every sample played), and null when
// nothing was played in it or the busiest stream changed, which starts its sums again.
export function audioSecond(a0, a1) {
  if (!a0 || !a1) return null;
  const emitted = delta(a0, a1, 'jitterBufferEmittedCount');
  const meanMs = (k) => (emitted > 0 ? round(ratioMs(delta(a0, a1, k), emitted), 2) : null);
  const concealed = delta(a0, a1, 'concealedSamples');
  return {
    ajbMs: meanMs('jitterBufferDelay'),
    ajbTargetMs: meanMs('jitterBufferTargetDelay'),
    ajbMinimumMs: meanMs('jitterBufferMinimumDelay'),
    concealedMs: concealed == null ? null : round((concealed / (a1.clockRate || 48000)) * 1000),
    packetsLost: delta(a0, a1, 'packetsLost'),
  };
}

// The p95 over a window's seconds of what audioSecond gives for each: every second counts the same.
export function audioP95(perSecond) {
  const p95 = (k) => percentile(perSecond.map((s) => s.audio?.[k]).filter((v) => v != null), 95);
  return { ajbP95: p95('ajbMs'), ajbTargetP95: p95('ajbTargetMs') };
}

// For each rise of the link's capacity in the window, how long until the host's first step up in
// size, before the capacity changed again or the window ended; null when there was none (also right
// when the picture was never shrunk). `capacity` is what playCapacity applied, `steps` the size
// steps from the host's log. A rate of 0 is unlimited, so going to it is a rise.
export function upStepDelays(capacity, steps, to) {
  const rate = (c) => c.rateKbps || Infinity;
  return capacity.flatMap((c, i) => {
    if (i === 0 || rate(c) <= rate(capacity[i - 1])) return [];
    const end = capacity[i + 1]?.t ?? to;
    const first = steps.find((s) => s.to > s.from && s.t >= c.t && s.t < end);
    return [{ atS: c.atS, rateKbps: c.rateKbps, seconds: first ? round((first.t - c.t) / 1000) : null }];
  });
}

// Percentiles of what recordQueue (lib/impair.js) noted in a window.
export function queueFigures(waits) {
  const p = (q) => round(percentile(waits, q), 2);
  return { n: waits.length, p50: p(50), p95: p(95), p99: p(99), max: p(100) };
}

// Why a run measured nothing, or measured something other than the link: `reasons` make it invalid,
// `warnings` don't. `rec` is the run's record, complete but for these.
export function judge(rec) {
  const reasons = [];
  const warnings = [];
  if (rec.error) reasons.push(`error: ${rec.error.split('\n')[0]}`);
  if (rec.client?.videoKbps == null || rec.client.videoKbps < 100) reasons.push(`videoKbps ${rec.client?.videoKbps ?? 'none'} < 100`);
  // The stamp blocks are only readable at full height: a stream the host has scaled down (the
  // default minScale lets it) measures everything else, so it stays valid, without stamp latency.
  const video = rec.client?.video;
  const { frames = 0, unreadable = 0 } = rec.stamps ?? {};
  // Where most can't be read, the few that can may be chance (the check is 8 bits).
  if (frames <= unreadable) {
    const seen = scaledDown(rec) || pictureSign({ stamped: 0, decoded: video?.framesDecoded, codec: video?.codec });
    (seen ? warnings : reasons).push(frames ? `only ${frames} of ${frames + unreadable} stamps readable in the window` : 'no stamped frames in the window');
  }
  if (rec.proxy && !rec.proxy.window.down.sent) reasons.push('no media went through the proxy in the window (the impairment did not apply)');
  // Capture broke in the window: the stalls it causes are not the link's (see the header).
  if (rec.hostExit != null) reasons.push(`host exited (${rec.hostExit}) during the run`);
  if (rec.host?.dxgiLost) reasons.push(`capture lost ${rec.host.dxgiLost}x in the window (display off or desktop switch)`);
  if (rec.host?.captureErrors) reasons.push(`encoder rebuilt ${rec.host.captureErrors}x in the window`);
  const { inResize = 0, recoveries = [] } = rec.host?.captureBreaks ?? {};
  if (inResize) reasons.push(`capture lost in a resize ${inResize}x in the window`);
  // Its beginning is not in the window, or was never logged.
  if (recoveries.length && !rec.host.dxgiLost && !rec.host.captureErrors && !inResize) {
    reasons.push(`capture was out for ${recoveries.map((r) => `${r.ms ?? '?'} ms (${r.why})`).join(', ')} until it recovered in the window`);
  }
  return { reasons, warnings };
}

const proxyDelta = (a, b) => Object.fromEntries(['down', 'up'].map((dir) => [dir, Object.fromEntries(Object.keys(b[dir]).map((k) => [k, b[dir][k] - a[dir][k]]))]));

// One run, start to finish. Never throws: a failure is recorded in the run and the soak goes on.
async function oneRun(o, item, ctx) {
  const { browsers, collect, connect, keepOnTop, saveDiag, startConditions, startHost, wantsDiag } = harness;
  const dir = join(o.out, item.dir);
  await mkdir(dir, { recursive: true });
  const { profile, arm, rep, seed } = item;
  const settings = { resolution: String(o.height), fps: o.fps, bitrate: String(o.kbps), mouseMode: 'absolute', mic: false, codec: 'h264', minScale: 100, ...o.settings };
  const hostArgs = ['--size', o.size, '--fps', String(o.fps), '--kbps', String(o.kbps), '--codec', 'h264', '--display', String(o.display),
    ...(o.soundDevice ? ['--audio-device', o.soundDevice] : []), ...arm.args];
  const diagFile = join(dir, 'ws-diag.log');
  const env = { WS_DIAG: diagFile, ...arm.env };
  const query = queryFor(o.query, arm);
  const shape = { delayMs: profile.rttMs / 2, loss: profile.lossPct / 100, rateKbps: profile.rateKbps, queueMs: profile.queueMs, ...(profile.swell ? { swell: profile.swell } : {}), ...(profile.drift ? { drift: profile.drift } : {}), ...(o.exactLink ? { exact: true } : {}) };
  const source = { motion: o.motion, sound: o.sound, ...(o.soundDevice ? { device: o.soundDevice } : {}) };
  const rec = {
    rep, profile: profile.label, profileSpec: profile, arm: arm.name, seed, dir: item.dir, valid: false, reasons: [], warnings: [],
    window: null, shape, source, hostArgs, env: arm.env, settings, ...(o.webRoot ? { webRoot: o.webRoot } : {}), ...(query ? { query } : {}),
  };
  const chrome = browsers({ chrome: o.chrome, onProblem: (m) => rec.warnings.push(m) });
  const cleanups = [];
  const t = { after: (fn) => cleanups.push(fn) }; // the shape lib/host.js wants
  // Conditions first, so the GPU sampler covers the whole run, start-up included.
  const cond = await startConditions(dir, { harness: 'soak', hostBin: o.hostBin, hostArgs, env: arm.env, diagFile, rep, arm: arm.name, profile, seed, shape, source,
    settings, ...(o.webRoot ? { webRoot: o.webRoot } : {}), ...(query ? { query } : {}), quality: settings.priority ?? 'balanced (client default)', leadSeconds: o.lead, shapedLead: !!o.shapedLead, calmLead: !!o.calmLead, windowSeconds: o.seconds, keepAwake: ctx.awake?.active ?? false,
  }).catch((e) => {
    rec.warnings.push(`no conditions.json: ${e.message}`);
    return null;
  });
  // For the Ctrl+C handler in main(): process.exit there never reaches the finally below, and the
  // sampler (a windowless nvidia-smi, not on this console) would otherwise outlive the soak.
  ctx.cond = cond;
  let host = null;
  let onTop = null;
  let done = false;
  const teardown = async () => {
    if (done) return;
    done = true;
    await onTop?.stop();
    await chrome.closeAll();
    if (host && host.proc.exitCode == null) {
      const exited = new Promise((r) => host.proc.once('exit', r));
      host.proc.kill();
      await Promise.race([exited, sleep(5000)]);
    }
    for (const fn of cleanups.reverse()) await Promise.resolve().then(fn).catch(() => {});
  };
  ctx.teardown = teardown;
  let errors = [];
  let wanted = null;
  try {
    // 1. Something to capture: the stamped source on every display, and its beep for game audio.
    const sources = [];
    for (const [i, [x, y]] of ctx.positions.entries()) sources.push(await chrome.openOn(x, y, 'source.html', `?display=${i}${o.sourceQuery}`));
    // The host numbers its displays from 1, in the order of the positions.
    const captured = Math.max(0, o.display - 1);
    onTop = await keepOnTop(sources[captured] ?? sources[0]);
    if (onTop.error) rec.warnings.push(`the source page is not kept in front of other windows: ${onTop.error}`);
    // Only for the names of the output devices: nothing listens to a microphone.
    if (o.soundDevice) await sources[0].context().grantPermissions(['microphone']);
    await sources[0].evaluate(() => window.__startAudio());
    await sleep(1000);

    // 2. The host on loopback without ICE-TCP, so the only way to it is the proxy's UDP port
    // (probe.js rewrites the host's UDP candidate to it): no path around the impairment.
    host = await startHost(t, hostArgs, { bin: o.hostBin, env, webRoot: o.webRoot });
    const net = await startImpairment({ port: host.port, seed });
    t.after(() => net.close());
    // The host listens on 127.0.0.1 only, so every packet goes through the proxy; Chrome gathers no
    // loopback candidates on a PC with a LAN unless told to, and then ICE never connects.
    const client = await chrome.launch(['--use-fake-device-for-media-stream', '--allow-loopback-in-peer-connection'], { headless: true });
    rec.chrome = client.version();
    const lead = leadShape(shape, o);
    net.set(lead);
    const session = await connect(client, host, { proxyPort: net.port, settings, query, ready: 'decoded' });
    errors = session.errors;
    rec.streamingConfig = (host.out.match(/streaming display=\d+ config=(.*)/) ?? [])[1] ?? null;

    // 3. Clean link (unless --shaped-lead or --calm-lead), then the profile from the first measured moment.
    net.set(lead);
    await sleep(o.lead * 1000);
    const p0 = net.stats();
    const queued = net.recordQueue();
    const motionAt = Math.max(...await Promise.all(sources.map((p) => p.evaluate(() => window.__startMotion()))));
    if (profile.capacity) {
      rec.capacity = [];
      t.after(playCapacity(net, shape, profile.capacity, (step) => rec.capacity.push(step)));
    } else {
      net.set(shape);
    }
    if (profile.drift) {
      rec.linkRates = [];
      const note = () => rec.linkRates.push({ t: Date.now(), rateKbps: Math.round(net.linkKbps()) });
      note();
      const timer = setInterval(note, 200);
      t.after(() => clearInterval(timer));
    }
    const m = await measure(session.page, o.seconds);
    const p1 = net.stats();
    const queueMs = queueFigures(queued());
    rec.window = [Math.round(m.from), Math.round(m.to)];
    wanted = wantedTargets({
      from: rec.window[0], to: rec.window[1], motion: o.motion, motionAt, audioKbps: Number(settings.audioKbps) || 0, kbps: Number(settings.bitrate) || o.kbps,
      link: rec.capacity ?? rec.linkRates ?? [{ t: rec.window[0], rateKbps: profile.rateKbps }],
    });
    rec.client = clientDeltas(m.first, m.last);
    if (rec.client.audio) Object.assign(rec.client.audio, audioP95(m.perSecond));
    rec.perSecond = m.perSecond;
    rec.heights = [...new Set(m.perSecond.map((s) => s.h).filter((h) => h != null))];
    rec.resolutionSteps = m.perSecond.reduce((n, s, i) => n + (i > 0 && s.h != null && m.perSecond[i - 1].h != null && s.h !== m.perSecond[i - 1].h ? 1 : 0), 0);
    rec.stamps = summarize(await collect(session.page), m.from, m.to);
    rec.sourceRaised = onTop.raised;
    if (rec.stamps.frames > rec.stamps.unreadable && rec.stamps.displays.some((d) => d !== captured)) rec.warnings.push(`display ${rec.stamps.displays.join(', ')} was streamed, not ${captured}, the one kept in front`);
    if (rec.stamps.frames < rec.stamps.unreadable) await saveStrip(session.page, join(dir, 'unreadable.jpg')).catch((e) => rec.warnings.push(`no picture: ${e.message}`));
    rec.proxy = { window: proxyDelta(p0, p1), total: p1, queueMs };
    if (wantsDiag(query)) await saveDiag(session.page, join(dir, 'client-diag.log')).catch((e) => rec.warnings.push(`no client diag log: ${e.message}`));
    // Still running here unless it died on its own (the teardown below is what stops it).
    if (host.proc.exitCode != null) rec.hostExit = host.proc.exitCode;
    if (rec.client.video && rec.client.video.codecAtStart !== rec.client.video.codec) rec.warnings.push(`video codec changed in the window: ${rec.client.video.codecAtStart} -> ${rec.client.video.codec}`);
  } catch (e) {
    rec.error = String(e.stack ?? e).split('\n').slice(0, 6).join('\n');
  } finally {
    if (errors.length) rec.warnings.push(`client page errors: ${errors.slice(0, 5).join('; ')}`);
    await teardown();
    ctx.teardown = null;
    if (host) await writeFile(join(dir, 'host.log'), host.out).catch(() => {});
    await cond?.finish({ chrome: rec.chrome ?? null, window: rec.window }).catch((e) => rec.warnings.push(`conditions.json not finished: ${e.message}`));
    ctx.cond = null;
  }

  // The host's side of the same window, from its diag log (read once the host is gone).
  if (rec.window) {
    try {
      rec.host = hostCounters(parseLog(await readFile(diagFile, 'utf8')), rec.window[0], rec.window[1], wanted);
      if (rec.host.diagDropped) rec.warnings.push(`the diag log dropped ${rec.host.diagDropped} lines in the window: host counts may be short`);
      if (!rec.host.lines) rec.warnings.push('no diag lines in the window');
      if (rec.capacity) rec.upStepDelays = upStepDelays(rec.capacity, rec.host.sizeSteps.steps, rec.window[1]);
    } catch (e) {
      rec.host = null;
      rec.warnings.push(`no diag log: ${e.message}`);
    }
  }

  // Validity: kept either way, but a run that measured nothing must not pass for a clean one.
  const { reasons, warnings } = judge(rec);
  rec.reasons.push(...reasons);
  rec.warnings.push(...warnings);
  rec.valid = rec.reasons.length === 0;

  await writeFile(join(dir, 'run.json'), JSON.stringify(rec, null, 2));
  // The jsonl line leaves out what has an entry a second or more (run.json has it) to stay one short line.
  appendFileSync(join(o.out, 'soak.jsonl'), JSON.stringify({ ...rec, perSecond: undefined, linkRates: undefined }) + '\n');
  return rec;
}

const pliFir = (r) => (r.client?.video ? (r.client.video.pliCount ?? 0) + (r.client.video.firCount ?? 0) : null);
const per1000 = (n, frames) => (n != null && frames ? (n / frames) * 1000 : null);

// One line a person can scan while the soak runs.
function runLine(r, k, n) {
  const v = r.client?.video, a = r.client?.audio, h = r.host;
  const head = `[${k}/${n}] rep ${r.rep} ${r.profile} ${r.arm}: ${r.valid ? 'ok' : `INVALID (${r.reasons.join('; ')})`}`;
  if (!v) return head;
  return `${head} | ${v.fps} fps ${r.client.videoKbps} kb/s h ${r.heights?.join('/') || '?'} | vjb ${v.vjbMs} ajb ${a?.ajbMs ?? '?'} (p95 ${a?.ajbP95 ?? '?'}) concealed ${a?.concealedMs ?? '?'} ms`
    + ` | freezes ${v.freezeCount} pli+fir ${pliFir(r)} dropped ${v.framesDropped}`
    + (h ? ` | late ${h.lateDrops} idr ${h.frames.idrRecovery}+${h.frames.idrRestart} holds ${h.holds.starts} bwe p50 ${h.bweKbps.p50} relay queue p95 ${r.proxy?.queueMs?.p95 ?? '?'} size steps -${h.sizeSteps.down}+${h.sizeSteps.up} flaps ${h.sizeSteps.flaps} dxgi lost ${h.dxgiLost}` : ' | no host counts')
    + (h?.target ? ` | target ${h.target.meanKbps} kb/s, under ${LOW_KBPS} for ${h.target.lowSeconds} s in ${h.target.lowSpells} (longest ${h.target.longestLowSeconds}), restarts ${h.target.restarts}` : '')
    + (h?.target?.starved ? `, too low for ${h.target.starved.seconds} of ${h.target.starved.wantedSeconds} s that wanted more (longest ${h.target.starved.longestSeconds})` : '')
    + ` | stamp p50 ${r.stamps?.latencyMs?.p50 ?? '?'} ms${r.warnings.length ? ` | ${r.warnings.length} warning(s)` : ''}`;
}

// --summarize: per profile x arm, the median and range of each per-run figure over the valid runs,
// and the pooled event counts with their exposure. The per-run variance/mean of each count says
// which test fits later (GOAL-50 R5: Poisson, or negative binomial above 1.5).
function summarizeDir(dir) {
  const file = join(dir, 'soak.jsonl');
  if (!existsSync(file)) throw new Error(`no soak.jsonl in ${dir}`);
  const rows = readFileSync(file, 'utf8').split(/\r?\n/).filter(Boolean).map((l) => JSON.parse(l));
  console.log(`${rows.length} runs in ${file}`);
  for (const line of summaryLines(rows)) console.log(line);
}

// The summary's lines for the records of a soak.jsonl. Records from before a figure was added don't
// have it: every figure is read as possibly missing, and one no run has prints n/a.
export function summaryLines(rows) {
  const out = [];
  const groups = new Map();
  for (const r of rows) {
    const key = `${r.profile} x ${r.arm}`;
    if (!groups.has(key)) groups.set(key, []);
    groups.get(key).push(r);
  }
  const fmt = (xs) => {
    const ys = xs.filter((x) => x != null && Number.isFinite(x));
    if (!ys.length) return 'n/a';
    return `${round(median(ys), 2)} [${round(Math.min(...ys), 2)}-${round(Math.max(...ys), 2)}]`;
  };
  const sum = (xs) => xs.reduce((a, b) => a + (b ?? 0), 0);
  const dispersion = (xs) => {
    const ys = xs.filter((x) => x != null);
    if (ys.length < 2) return null;
    const mean = sum(ys) / ys.length;
    const variance = sum(ys.map((y) => (y - mean) ** 2)) / (ys.length - 1);
    return mean > 0 ? round(variance / mean, 2) : null;
  };
  for (const [key, all] of groups) {
    const rs = all.filter(inSummary);
    const seconds = sum(rs.map((r) => r.client?.seconds));
    const hostFrames = sum(rs.map((r) => r.host?.frames.encoded));
    const decoded = sum(rs.map((r) => r.client?.video?.framesDecoded));
    out.push(`\n${key}: ${rs.length}/${all.length} valid, ${round(seconds, 0)} s, ${hostFrames} host frames encoded, ${decoded} decoded`);
    for (const r of all.filter((x) => !inSummary(x))) out.push(`  invalid ${r.dir}: ${r.reasons.join('; ')}`);
    if (!rs.length) continue;
    const col = (f) => rs.map(f);
    const lines = [
      ['vjb ms', col((r) => r.client?.video?.vjbMs)],
      ['ajb ms', col((r) => r.client?.audio?.ajbMs)],
      ['ajb p95 ms', col((r) => r.client?.audio?.ajbP95)],
      ['ajb target ms', col((r) => r.client?.audio?.ajbTargetMs)],
      ['ajb target p95 ms', col((r) => r.client?.audio?.ajbTargetP95)],
      ['concealed ms', col((r) => r.client?.audio?.concealedMs)],
      ['freezes/run', col((r) => r.client?.video?.freezeCount)],
      ['PLI+FIR/run', col(pliFir)],
      ['framesDropped/run', col((r) => r.client?.video?.framesDropped)],
      ['late drops/1000 frames', col((r) => per1000(r.host?.lateDrops, r.host?.frames.encoded))],
      ['recovery IDRs/1000 frames', col((r) => per1000(r.host?.frames.idrRecovery, r.host?.frames.encoded))],
      ['videoKbps', col((r) => r.client?.videoKbps)],
      ['fps', col((r) => r.client?.video?.fps)],
      // Only where a run has them, so a soak from before they were kept prints as it did.
      ...[['picture gap mean ms', 'interFrameMeanMs'], ['picture gap sd ms', 'interFrameSdMs']]
        .map(([name, k]) => [name, col((r) => r.client?.video?.[k])]).concat([
          ['relay queue p95 ms', col((r) => r.proxy?.queueMs?.p95)],
          ['audioKbps', col((r) => (r.source?.sound === 'noise' ? r.client?.audioKbps : null))],
          ['target mean kb/s', col((r) => r.host?.target?.meanKbps)],
          [`target < ${LOW_KBPS} kb/s, s`, col((r) => r.host?.target?.lowSeconds)],
          ['such spells/run', col((r) => r.host?.target?.lowSpells)],
          ['longest such spell s', col((r) => r.host?.target?.longestLowSeconds)],
          ['too low while wanted, s', col((r) => r.host?.target?.starved?.seconds)],
          ['longest too low s', col((r) => r.host?.target?.starved?.longestSeconds)],
          ['estimator restarts/run', col((r) => r.host?.target?.restarts)],
        ])
        .filter(([, xs]) => xs.some((x) => x != null)),
      ['stamp latency p50 ms', col((r) => (scaledDown(r) ? null : r.stamps?.latencyMs?.p50))],
      ['holds/run', col((r) => r.host?.holds.starts)],
      ['bwe p50 kb/s', col((r) => r.host?.bweKbps.p50)],
      ['pacer p99 ms, window', col((r) => r.host?.pacerAgeMs?.p99)],
      ['pacer p99 ms, opening', col((r) => r.host?.pacerAgeOpeningMs?.p99)],
      ['size steps down/run', col((r) => r.host?.sizeSteps?.down)],
      ['size steps up/run', col((r) => r.host?.sizeSteps?.up)],
    ];
    for (const [name, xs] of lines) out.push(`  ${name.padEnd(26)} ${fmt(xs)}`);
    // Pooled counts: total over the valid runs, with the exposure, and the per-run var/mean.
    const counts = [
      ['freezes', col((r) => r.client?.video?.freezeCount), 'frames decoded', decoded],
      ['PLI+FIR', col(pliFir), 'seconds', seconds],
      ['framesDropped', col((r) => r.client?.video?.framesDropped), 'frames decoded', decoded],
      ['late drops', col((r) => r.host?.lateDrops), 'host frames', hostFrames],
      ['recovery IDRs', col((r) => r.host?.frames.idrRecovery), 'host frames', hostFrames],
      ['holds', col((r) => r.host?.holds.starts), 'seconds', seconds],
      ['host PLIs (video_egress)', col((r) => r.host?.egress.plis), 'seconds', seconds],
      ['host NACKs (video_egress)', col((r) => r.host?.egress.nacks), 'seconds', seconds],
    ];
    // Which IDRs these were (diaglog.mjs): "requested" is a browser or transport keyframe request,
    // "start_or_handoff_drop" a new encoder or a frame lost before the transport. Recovery IDRs
    // leave out the ones that only start a new size after a resolution step (restart).
    const why = {};
    for (const r of rs) for (const [k, v] of Object.entries(r.host?.frames.idrByWhy ?? {})) why[k] = (why[k] ?? 0) + v;
    const resizes = sum(rs.map((r) => r.host?.captureResizes.length));
    // Only the runs of a recovering link have rises; a rise without a step up counts in the total.
    const rises = rs.flatMap((r) => r.upStepDelays ?? []);
    if (rises.length) out.push(`  first size step up after a rise in capacity: ${fmt(rises.map((x) => x.seconds))} s, in ${rises.filter((x) => x.seconds != null).length} of ${rises.length} rises`);
    // Falls as diaglog.mjs encoderTarget has them. Only those that came back have a time.
    const falls = rs.flatMap((r) => r.host?.target?.falls ?? []);
    if (falls.length) out.push(`  target back to 80% after a fall below ${LOW_KBPS} kb/s: ${fmt(falls.map((f) => f.backSeconds))} s, in ${falls.filter((f) => f.backSeconds != null).length} of ${falls.length} falls`);
    const stepped = sum(rs.map((r) => (r.host?.sizeSteps ? r.client?.seconds : 0)));
    counts.push(
      ['size reversals in 60 s', col((r) => r.host?.sizeSteps?.reversals), 'seconds', stepped],
      ['size flaps in 60 s', col((r) => r.host?.sizeSteps?.flaps), 'seconds', stepped],
    );
    const restarts = sum(rs.map((r) => r.host?.frames.idrRestart));
    out.push(`  IDRs by cause: ${Object.entries(why).map(([k, v]) => `${k} ${v}`).join(', ') || 'none'}; of them after a size change ${restarts}; capture resizes ${resizes}`);
    out.push('  pooled (count; exposure; per-run var/mean):');
    for (const [name, xs, unit, exposure] of counts) {
      const have = xs.filter((x) => x != null);
      out.push(`    ${name.padEnd(26)} ${sum(have)} in ${round(exposure, 0)} ${unit} over ${have.length} runs; var/mean ${dispersion(have) ?? 'n/a'}`);
    }
  }
  return out;
}

function median(xs) {
  const s = [...xs].sort((a, b) => a - b);
  const mid = s.length >> 1;
  return s.length % 2 ? s[mid] : (s[mid - 1] + s[mid]) / 2;
}

async function main() {
  const o = parseArgs(process.argv.slice(2));
  if (o.summarize) return summarizeDir(o.summarize);
  harness = { ...await import('../lib/host.js'), ...await import('./common.mjs') };
  const { defaultHostBin, keepDisplaysAwake, listDisplays } = harness;
  o.out = resolve(o.out);
  o.hostBin = resolve(o.hostBin ?? defaultHostBin());
  if (!existsSync(o.hostBin)) throw new Error(`host not found at ${o.hostBin}: build it (cargo build --release -p ws-host --example test-host) or pass --host-bin`);
  if (o.webRoot) {
    o.webRoot = resolve(o.webRoot);
    if (!existsSync(join(o.webRoot, 'index.html'))) throw new Error(`--web-root: no web client in ${o.webRoot}`);
  }
  if (existsSync(join(o.out, 'soak.jsonl'))) throw new Error(`${join(o.out, 'soak.jsonl')} exists: pick a new --out so runs from two soaks don't mix`);
  await mkdir(o.out, { recursive: true });

  const ctx = { positions: o.positions, teardown: null, cond: null, awake: null };
  if (!ctx.positions) {
    const { displays, error } = await listDisplays();
    ctx.positions = displays.filter((d) => d.x != null).map((d) => [d.x, d.y]);
    if (!ctx.positions.length) throw new Error(`could not list the displays (${error ?? 'displays.ps1 printed nothing'}): pass --displays "x,y;..."`);
  }
  if (o.capacity != null && Number(o.settings.minScale ?? 100) >= 100) {
    console.log('note: minScale is 100, so the host keeps the picture at full size: no size step or flap can happen (--settings {"minScale":0} lets it)');
  }
  const order = runOrder(o);
  const perRun = o.lead + o.seconds + o.gap + 20; // + start-up and teardown, about 20 s
  await writeFile(join(o.out, 'plan.json'), JSON.stringify({ startedAt: new Date().toISOString(), options: o, positions: ctx.positions, order: order.map((r) => ({ dir: r.dir, seed: r.seed })) }, null, 2));
  console.log(`${order.length} runs (${o.runs} x ${o.profileList.length} profiles x ${o.armList.length} arms), about ${Math.round((order.length * perRun) / 60)} min; source pages at ${ctx.positions.map((p) => p.join(',')).join(' ')}`);

  if (o.keepAwake) {
    ctx.awake = keepDisplaysAwake();
    await sleep(1500);
    if (!ctx.awake.active) console.log(`warning: could not hold the displays on (${ctx.awake.error}); a display that blanks will stall capture`);
  }
  // Ctrl+C, Ctrl+Break, a console window closing (SIGHUP) or a SIGTERM from node: close the run's
  // windows, proxy and host, stop its GPU sampler and the keep-awake child, then exit. process.exit
  // skips oneRun's finally, so the sampler is stopped here; common.mjs also kills every child it
  // started when this process exits, as a backstop. Windows ends the process about 10 s after its
  // console closes, hence the deadline; a second signal exits at once (the backstop still runs).
  let stopping = false;
  const interrupt = async (signal) => {
    if (stopping) process.exit(130);
    stopping = true;
    console.log(`\ninterrupted (${signal}): closing the windows, the proxy and the host`);
    setTimeout(() => process.exit(130), 8000);
    await ctx.teardown?.().catch(() => {});
    await ctx.cond?.finish().catch(() => {});
    await ctx.awake?.stop();
    process.exit(130);
  };
  for (const signal of ['SIGINT', 'SIGTERM', 'SIGBREAK', 'SIGHUP']) process.on(signal, interrupt);

  let valid = 0;
  try {
    for (const [i, item] of order.entries()) {
      const r = await oneRun(o, item, ctx);
      if (r.valid) valid++;
      console.log(runLine(r, i + 1, order.length));
      if (i < order.length - 1) await sleep(o.gap * 1000);
    }
  } finally {
    await ctx.awake?.stop();
  }
  console.log(`\n${valid}/${order.length} valid runs; results in ${o.out}\n`);
  summarizeDir(o.out);
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  try {
    await main();
    process.exit(0);
  } catch (e) {
    console.error(e.stack ?? e);
    process.exit(1);
  }
}
