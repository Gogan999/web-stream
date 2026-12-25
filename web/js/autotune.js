// Auto-tune (test): steps the stream through bitrates, then encoder qualities, and uses the best
// that streams cleanly. It never leaves the stream worse than it found it: a step counts only while
// the picture moves and fills the bitrate, an unclear run puts the old settings back, and a slower
// encoder setting than the old one is used only where it adds next to no delay.

import {
  LIMITS, lossLevel, bandwidthShort, bitrateReached, bitrateUsed, decodeSlow, encodeSlow, encodeStaysShort,
  moving as isMoving,
} from './health.js';
import { CODEC_MAX_KBPS, QUALITY_PRIORITY } from './settings.js';

export const LADDER_KBPS = Object.freeze([10000, 20000, 30000, 50000, 80000, 120000, 150000]);
// Keep this much below the highest bitrate that passed.
export const HEADROOM = 0.85;
const SETTLE_MS = 3000;
// The longest wait for the encoder to get to a step. The host's estimate climbs in steps of about
// two, a second or more apart, after a probe that can take 5 s to come, or 15 s under a busy stream
// (crates/transport/src/probe.rs), and what the encoder follows is its average over 3 s.
export const RAMP_MS = 20000;
const POLL_MS = 1000;
// Encoder qualities from the fastest to the slowest.
const QUALITIES = ['speed', 'balanced', 'clarity'];
const MEASURE_MS = 4000;

export class Cancelled extends Error {
  constructor() { super('auto-tune cancelled'); }
}

const mbps = (kbps) => `${(kbps / 1000).toFixed(kbps % 1000 ? 1 : 0)} Mb/s`;
const about = (kbps) => `${(kbps / 1000).toFixed(kbps < 10000 ? 1 : 0)} Mb/s`;
// Encoder qualities go by the names of the Priority setting.
const priority = (quality) => QUALITY_PRIORITY[quality] ?? quality;
const described = (config) => `${mbps(config.bitrateKbps)}, ${priority(config.quality)}`;

// Packets or frames that got lost on the way, or null.
function lost(m) {
  if (m.keyframeRequests > LIMITS.keyframesTolerated) return 'frames were dropped on the way';
  if (m.loss != null && lossLevel(m.loss * 100)) return `${(m.loss * 100).toFixed(1)}% packet loss`;
  return null;
}

// How the network keeps the picture under the bitrate, or null. An estimate under a picture that
// needs little says nothing: it only climbs as far as what is sent.
function short(m, config) {
  if (!bitrateUsed(m.sentKbps, m.encoderKbps)) return null;
  if (!bitrateReached(m.encoderKbps, config.bitrateKbps)) return `the network had room for only ${about(m.encoderKbps)}`;
  if (bandwidthShort(m.bweKbps, config.bitrateKbps, true)) return `the network only carries about ${about(m.bweKbps)}`;
  return null;
}

// Why a measurement window is not good enough, or null if it is.
export function problem(m, config, { encode = true, hz = null } = {}) {
  if (m.freezes > 0) return 'the picture froze';
  const network = lost(m) ?? (moving(m, config, hz) ? short(m, config) : null);
  if (network) return network;
  if (encode && encodeSlow(m.encodeMs, config.fps)) return `host encode too slow (${m.encodeMs.toFixed(1)} ms)`;
  if (decodeSlow(m.decodeMs, config.fps)) return `browser decode too slow (${m.decodeMs.toFixed(1)} ms)`;
  return null;
}

// The frame rate a moving picture would have.
const fullFps = (config, hz) => Math.min(config.fps, hz ?? Infinity);

// Whether the picture was moving.
export function moving(m, config, hz = null) {
  return isMoving(m.hostFps, fullFps(config, hz));
}

// The bitrates to try: the ladder and the one set now, up to what the codec takes.
export function steps(config) {
  const max = CODEC_MAX_KBPS[config.codec] ?? LADDER_KBPS.at(-1);
  const all = [...LADDER_KBPS, max, config.bitrateKbps].map((kbps) => Math.min(kbps, max));
  return [...new Set(all)].sort((a, b) => a - b);
}

export class AutoTune {
  // `stats` gives the host's latest videoStats, `hz` the display's refresh rate if known.
  constructor({ base, apply, measure, stats = () => null, wait, hz = null, onProgress = () => {} }) {
    this.base = base;
    this.apply = apply;
    this.measure = measure;
    this.stats = stats;
    this.wait = wait ?? ((ms) => new Promise((r) => setTimeout(r, ms)));
    this.hz = hz;
    this.onProgress = onProgress;
    this.cancelled = false;
    this.log = [];
  }

  cancel() { this.cancelled = true; }

  check() {
    if (this.cancelled) throw new Cancelled();
  }

  // Waits until the encoder is at the step's bitrate and the picture moves, or for RAMP_MS.
  async settle(config) {
    for (let waited = POLL_MS; waited <= RAMP_MS; waited += POLL_MS) {
      await this.wait(POLL_MS);
      this.check();
      const h = this.stats();
      if (waited >= SETTLE_MS && h && bitrateReached(h.encoderKbps, config.bitrateKbps)
        && moving({ hostFps: h.fps }, config, this.hz)) return;
    }
  }

  // Resolves to { label, result, why, metrics }. The result is 'pass', 'fail', 'still' (the picture
  // hardly moved, which tests nothing), 'weak' (few frames came, little was sent, and the network
  // shows trouble) or 'unused' (it moved but did not need the bitrate).
  async trial(config, label, opts) {
    this.onProgress(`Auto-tune: trying ${label}… Keep a window moving.`);
    this.apply(config);
    await this.settle(config);
    const m = await this.measure(MEASURE_MS);
    this.check();
    const trial = { label, metrics: m, ...this.judge(m, config, opts) };
    this.log.push(trial);
    return trial;
  }

  judge(m, config, opts) {
    if (!moving(m, config, this.hz)) {
      // The host also holds frames back and drops them when the network can't keep up. It did, if the
      // few that came used up what the network left them.
      const trouble = lost(m) ?? (m.droppedFrames > 0 ? 'the host had to drop frames' : null);
      const usedUp = m.sentKbps != null && bitrateUsed(m.sentKbps, m.encoderKbps);
      const network = usedUp ? short(m, config) ?? trouble : null;
      if (network) return { result: 'fail', why: network };
      const few = `only ${Math.round(m.hostFps ?? 0)} of ${Math.round(fullFps(config, this.hz))} frames a second came`;
      return trouble ? { result: 'weak', why: `${few}, and ${trouble}` } : { result: 'still', why: few };
    }
    const why = problem(m, config, { ...opts, hz: this.hz });
    if (why) return { result: 'fail', why };
    if (!bitrateUsed(m.sentKbps, config.bitrateKbps)) {
      return { result: 'unused', why: `the picture only needed ${about(m.sentKbps)}` };
    }
    return { result: 'pass', why: null };
  }

  // Puts the old settings back.
  unclear(why) {
    this.apply(this.base);
    return { config: this.base, changed: false, summary: `Auto-tune: nothing kept, still ${described(this.base)}. ${why}` };
  }

  // Why a trial that didn't pass settles nothing.
  untested({ label, result, why }) {
    if (result === 'still') return `Not enough movement to test ${label} (${why}). Move a window around and try again.`;
    if (result === 'weak') return `The network was too unsteady, or too little moved, to test ${label}: ${why}. Keep a window moving and try again.`;
    if (result === 'unused') return `${label} was not tested: ${why}. Fill the screen with something busier and try again.`;
    return `${label} failed: ${why}.`;
  }

  // Resolves to { config, changed, summary }. When it rejects, the old settings are back too.
  async run() {
    try {
      return await this.tune();
    } catch (err) {
      this.apply(this.base);
      throw err;
    }
  }

  async tune() {
    // Bitrate first, at the fastest encoder setting.
    const all = steps(this.base);
    const old = Math.min(this.base.bitrateKbps, all.at(-1));
    const step = (kbps) => this.trial({ ...this.base, bitrateKbps: kbps, quality: 'speed' }, mbps(kbps), { encode: false });
    let best = null;
    let fastest = null;
    let end = null;
    for (const kbps of all) {
      const t = await step(kbps);
      if (t.result === 'pass') {
        best = kbps;
        fastest = t;
        continue;
      }
      if (t.result === 'still' || t.result === 'weak' || best == null) return this.unclear(this.untested(t));
      end = t;
      if (kbps > old) break;
      // Stopping here would lower the bitrate, which takes a failure that happens twice.
      if (t.result === 'unused') return this.unclear(this.untested(t));
      const again = await step(kbps);
      if (again.result === 'pass') return this.unclear(`${t.label} failed (${t.why}), then passed: the connection keeps changing.`);
      if (again.result !== 'fail') return this.unclear(this.untested(again));
      break;
    }
    const roomy = Math.round((best * HEADROOM) / 500) * 500;
    const bitrateKbps = best >= old ? Math.max(old, roomy) : roomy;

    const quality = await this.pickQuality(bitrateKbps, fastest);
    if (quality.unclear) return this.unclear(this.untested(quality.unclear));

    const config = { ...this.base, bitrateKbps, quality: quality.best };
    this.apply(config);
    const changed = bitrateKbps !== this.base.bitrateKbps || config.quality !== this.base.quality;
    const notes = [quality.failed, end].filter(Boolean)
      .map((t) => `${t.label} ${{ fail: 'failed', slower: 'not used' }[t.result] ?? 'not tested'}: ${t.why}`);
    if (quality.slower) notes.push(quality.slower);
    const because = notes.length ? ` (${notes.join('; ')})` : '';
    const summary = changed
      ? `Auto-tune: now ${described(config)}, was ${described(this.base)}${because}`
      : `Auto-tune: nothing changed, ${described(config)} already fits${because}`;
    return { config, changed, summary };
  }

  // The encoder setting for this bitrate: { best, failed, slower } or { unclear }. That is the one set
  // now, or a faster one if it doesn't keep up, or a slower one if that hardly adds to the delay;
  // `slower` then says how much. `fastest` is the last trial that passed, at the fastest setting.
  async pickQuality(bitrateKbps, fastest) {
    // Source is about how text looks, and drops frames in motion by design: nothing to compare.
    if (this.base.quality === 'source') return { best: 'source' };
    const attempt = async (quality) => {
      const config = { ...this.base, bitrateKbps, quality };
      const t = await this.trial(config, `${priority(quality)} at ${mbps(bitrateKbps)}`);
      // How much of the bitrate the picture needs does not matter here.
      if (t.result === 'pass' || t.result === 'unused') return { ...t, result: 'pass' };
      const { encodeMs, hostFps } = t.metrics;
      // An encoder that takes longer than a frame lowers the frame rate itself.
      const busy = encodeSlow(encodeMs, config.fps) && isMoving(hostFps, Math.min(fullFps(config, this.hz), 1000 / encodeMs));
      // Anything else contradicts the bitrate steps, which this bitrate has passed.
      return busy ? { ...t, result: 'fail', why: `host encode too slow (${encodeMs.toFixed(1)} ms)` } : { ...t, result: 'unclear' };
    };
    const old = Math.max(QUALITIES.indexOf(this.base.quality), 0);
    let failed = null;
    let now = fastest;
    // The bitrate steps ran at the fastest setting, so that one is known already.
    for (let i = old; i > 0; i--) {
      const t = await attempt(QUALITIES[i]);
      if (t.result === 'unclear') return { unclear: this.log.at(-1) };
      if (t.result === 'pass') {
        // The old setting couldn't keep up, so a slower one can't either.
        if (failed) return { best: QUALITIES[i], failed };
        now = t;
        break;
      }
      failed ??= t;
      if (i === 1) return { best: QUALITIES[0], failed };
    }
    const before = now.metrics.encodeMs;
    for (let i = QUALITIES.length - 1; i > old; i--) {
      const t = await attempt(QUALITIES[i]);
      if (t.result === 'unclear') return { unclear: this.log.at(-1) };
      const { encodeMs } = t.metrics;
      if (t.result === 'pass' && encodeStaysShort(encodeMs, before, this.base.fps)) {
        const slower = `encoding a frame takes ${encodeMs.toFixed(1)} ms, was ${before.toFixed(1)}`;
        return { best: QUALITIES[i], failed, slower: encodeMs - before >= 0.5 ? slower : null };
      }
      if (t.result === 'pass') {
        t.result = 'slower';
        t.why = encodeMs == null || before == null ? 'its encoding time is not known'
          : `more delay (${encodeMs.toFixed(1)} ms to encode a frame, was ${before.toFixed(1)})`;
      }
      failed ??= t;
    }
    return { best: QUALITIES[old], failed };
  }
}
