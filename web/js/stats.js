// Stream stats for the overlay, computed from successive RTCStatsReport snapshots plus per-frame
// timing from requestVideoFrameCallback.
import { lossLevel, rttLevel, bitrateReduced, decodeSlow, encodeSlow, decodeLimitMs, encodeLimitMs } from './health.js';

// The main monitor's video. The host always offers a second monitor's too, after it.
function mainVideoTransceiver(pc) {
  return pc.getTransceivers().find((t) => t.receiver.track?.kind === 'video') ?? null;
}

export function mainVideoReceiver(pc) {
  return mainVideoTransceiver(pc)?.receiver ?? null;
}

// A snapshot of a connection now, with the main monitor's video.
export async function takeSnapshot(pc) {
  const main = mainVideoTransceiver(pc);
  return snapshot(await pc.getStats(), performance.now(), main?.receiver.track.id, main?.mid);
}

// The entry of the track `trackId`, or else of the media section `mid`. In a browser that names
// neither it is the last one listed. One that names another is the second monitor's: better none.
function pickVideo(videos, trackId, mid) {
  const named = (key, value) => (value == null ? undefined : videos.find((s) => s[key] === value));
  const unnamed = (s) => (trackId == null || s.trackIdentifier == null) && (mid == null || s.mid == null);
  return named('trackIdentifier', trackId) ?? named('mid', mid) ?? videos.filter(unnamed).at(-1) ?? null;
}

// `trackId` and `mid` say which video to take, see pickVideo().
export function snapshot(report, now, trackId = null, mid = null) {
  const snap = { t: now, video: null, pair: null, codec: null, audio: null };
  const videos = [];
  for (const s of report.values()) {
    if (s.type === 'inbound-rtp' && s.kind === 'video') videos.push(s);
    else if (s.type === 'inbound-rtp' && s.kind === 'audio') snap.audio = s;
    else if (s.type === 'candidate-pair' && s.nominated && s.state === 'succeeded') snap.pair = s;
  }
  snap.video = pickVideo(videos, trackId, mid);
  if (snap.video?.codecId) snap.codec = report.get(snap.video.codecId) ?? null;
  if (snap.pair) {
    const local = report.get(snap.pair.localCandidateId);
    const remote = report.get(snap.pair.remoteCandidateId);
    snap.relayed = local?.candidateType === 'relay' || remote?.candidateType === 'relay';
    snap.tcp = local?.protocol === 'tcp' || remote?.protocol === 'tcp';
    snap.route = `${local?.candidateType ?? '?'}/${local?.protocol ?? '?'} -> ${remote?.candidateType ?? '?'}/${remote?.protocol ?? '?'}`;
  }
  return snap;
}

const d = (a, b, k) => (a?.[k] ?? 0) - (b?.[k] ?? 0);

export function compute(prev, cur) {
  const v = cur.video;
  // Another stream's counters say nothing about this one's.
  const other = v?.id != null && prev?.video?.id != null && v.id !== prev.video.id;
  const pv = other ? null : prev?.video;
  const dt = prev ? (cur.t - prev.t) / 1000 : 0;
  const out = {
    rttMs: cur.pair?.currentRoundTripTime != null ? cur.pair.currentRoundTripTime * 1000 : null,
    relayed: !!cur.relayed,
    tcp: !!cur.tcp,
    route: cur.route ?? null,
    codec: cur.codec?.mimeType?.split('/')[1] ?? null,
    width: v?.frameWidth ?? null,
    height: v?.frameHeight ?? null,
    fps: null, bitrateMbps: null, decodeMs: null, jitterMs: null,
    dropped: v?.framesDropped ?? 0, droppedDelta: 0,
    lost: v?.packetsLost ?? 0, lostDelta: 0,
    lossPct: null,
    freezes: v?.freezeCount ?? 0, freezesDelta: 0,
    nackDelta: 0, rtxDelta: 0, pliDelta: 0,
    decoder: v?.decoderImplementation ?? null,
    // Running totals, for the debug level.
    totals: {
      packets: v?.packetsReceived ?? 0, frames: v?.framesDecoded ?? 0, keyframes: v?.keyFramesDecoded ?? 0,
      nacks: v?.nackCount ?? 0, plis: (v?.pliCount ?? 0) + (v?.firCount ?? 0), freezeSec: v?.totalFreezesDuration ?? 0,
    },
  };
  if (!v || !pv || dt <= 0) return out;
  const frames = d(v, pv, 'framesDecoded');
  out.fps = frames / dt;
  out.bitrateMbps = (d(v, pv, 'bytesReceived') * 8) / dt / 1e6;
  if (frames > 0) out.decodeMs = (d(v, pv, 'totalDecodeTime') / frames) * 1000;
  const emitted = d(v, pv, 'jitterBufferEmittedCount');
  if (emitted > 0) out.jitterMs = (d(v, pv, 'jitterBufferDelay') / emitted) * 1000;
  out.droppedDelta = d(v, pv, 'framesDropped');
  out.lostDelta = d(v, pv, 'packetsLost');
  const expected = out.lostDelta + d(v, pv, 'packetsReceived');
  if (expected > 0) out.lossPct = (Math.max(0, out.lostDelta) / expected) * 100;
  out.freezesDelta = d(v, pv, 'freezeCount');
  out.nackDelta = d(v, pv, 'nackCount');
  out.rtxDelta = d(v, pv, 'retransmittedPacketsReceived');
  out.pliDelta = d(v, pv, 'pliCount') + d(v, pv, 'firCount');
  return out;
}

// The rates a browser's audio receiver works at.
const AUDIO_RATES = [8000, 16000, 32000, 48000];

// No counter names the rate, but these two totals give it. They are not read at quite the same
// moment, hence the nearest real rate.
function audioRate(a) {
  const hz = a.totalSamplesReceived / a.totalSamplesDuration;
  return AUDIO_RATES.find((r) => Math.abs(hz - r) < 0.02 * r) ?? 48000;
}

// How sound played between two snapshots. A counter the browser doesn't have is left out, so that it
// can't pass for 0. Null if there is nothing to compare.
export function audioDelta(prev, cur) {
  const a = cur?.audio;
  const p = prev?.audio;
  if (!a || !p || a.id !== p.id || !(cur.t > prev.t)) return null;
  let restarted = false;
  const delta = (k) => {
    if (!Number.isFinite(a[k]) || !Number.isFinite(p[k])) return undefined;
    if (a[k] < p[k]) restarted = true;
    return a[k] - p[k];
  };
  const rate = audioRate(a);
  const ms = (k) => {
    const samples = delta(k);
    return samples === undefined ? undefined : (samples * 1000) / rate;
  };
  const delay = delta('jitterBufferDelay');
  const emitted = delta('jitterBufferEmittedCount');
  const out = {
    intervalMs: cur.t - prev.t,
    // All the sound made up for missing packets, and how much of it was silence.
    concealedMs: ms('concealedSamples'),
    silentMs: ms('silentConcealedSamples'),
    events: delta('concealmentEvents'),
    discarded: delta('packetsDiscarded'),
    // May go down: a late packet is no longer lost.
    lost: Number.isFinite(a.packetsLost) && Number.isFinite(p.packetsLost) ? Math.max(0, a.packetsLost - p.packetsLost) : undefined,
    insertedMs: ms('insertedSamplesForDeceleration'),
    removedMs: ms('removedSamplesForAcceleration'),
    bufferMs: delay !== undefined && emitted > 0 ? (delay * 1000) / emitted : undefined,
  };
  if (restarted) return null;
  return Object.fromEntries(Object.entries(out).filter(([, v]) => v !== undefined));
}

// Average time from the last packet of a frame arriving to that frame being shown.
export class FrameTimer {
  constructor(video) {
    this.video = video;
    this.samples = [];
    this.running = false;
  }

  start() {
    if (!this.video.requestVideoFrameCallback || this.running) return;
    this.running = true;
    const cb = (now, meta) => {
      if (!this.running) return;
      if (meta.receiveTime) {
        const ms = meta.expectedDisplayTime - meta.receiveTime;
        if (ms >= 0 && ms < 1000) this.samples.push(ms);
        if (this.samples.length > 120) this.samples.shift();
      }
      this.handle = this.video.requestVideoFrameCallback(cb);
    };
    this.handle = this.video.requestVideoFrameCallback(cb);
  }

  stop() {
    this.running = false;
    if (this.handle) this.video.cancelVideoFrameCallback(this.handle);
    this.samples = [];
  }

  get avgMs() {
    if (!this.samples.length) return null;
    return this.samples.reduce((a, b) => a + b, 0) / this.samples.length;
  }
}

const f = (n, digits = 0) => (n == null || !Number.isFinite(n) ? '–' : n.toFixed(digits));

export function format(s, recvToDisplayMs) {
  const est = s.rttMs != null && recvToDisplayMs != null ? s.rttMs / 2 + recvToDisplayMs : null;
  return [
    `${s.width ?? '–'}x${s.height ?? '–'} ${s.codec ?? ''} ${s.decoder ? `(${s.decoder})` : ''}`.trim(),
    `fps ${f(s.fps)}  bitrate ${f(s.bitrateMbps, 1)} Mb/s`,
    `rtt ${f(s.rttMs)} ms${s.relayed ? ' (TURN relay)' : ''}`,
    `decode ${f(s.decodeMs, 1)} ms  jitter buf ${f(s.jitterMs, 1)} ms`,
    `recv→display ${f(recvToDisplayMs, 1)} ms`,
    `latency est ${f(est, 1)} ms (rtt/2 + client; excludes host)`,
    `dropped ${s.dropped} (+${s.droppedDelta})  lost ${s.lost} (+${s.lostDelta})  freezes ${s.freezes}`,
    `resends asked +${s.nackDelta} got +${s.rtxDelta}  keyframes asked +${s.pliDelta}`,
  ].join('\n');
}

// The host's side, from its videoStats message.
export function formatHost(h) {
  if (!h) return 'host –';
  const mb = (k) => (k == null ? '–' : (k / 1000).toFixed(1));
  return [
    `host enc ${mb(h.encoderKbps)}/${mb(h.maxKbps)} Mb/s  bwe ${mb(h.bweKbps)}  sent ${mb(h.sentKbps)}`,
    `host fps ${f(h.fps)}  encode ${f(h.encodeMs, 1)} ms  keyframes ${h.keyframeRequests ?? '–'}  loss ${h.loss == null ? '–' : (h.loss * 100).toFixed(1) + '%'}`,
    `host keyframes: browser ${h.browserKeyframeRequests ?? '–'}  late ${h.lateFrames ?? '–'}  dropped ${h.lostFrames ?? '–'}  repaired ${h.recoveredFrames ?? '–'}  send drops ${h.sendDrops ?? '–'}`,
  ].join('\n');
}

// Reporting levels for the overlay.
export const LEVELS = Object.freeze(['essential', 'detailed', 'debug']);

const LIMITERS = Object.freeze({ network: 'the network', hostEncode: 'the host encoder', clientDecode: 'this device (decode)' });

// What is wrong with the stream right now, worst first.
export function assess(s, host, config, bottleneck = null) {
  const out = [];
  const add = (key, sev, text) => out.push({ key, sev, text });
  const mb = (k) => (k / 1000).toFixed(1);
  // What the host found limiting the stream, and what it did.
  if (bottleneck && bottleneck.limiter !== 'none') {
    const who = LIMITERS[bottleneck.limiter] ?? bottleneck.limiter;
    const act = bottleneck.relieving ? `, picture at ${bottleneck.scalePercent}% to keep up` : '';
    add('limiter', 'warn', `Limited by ${who}: ${bottleneck.detail}${act}`);
  }
  if (s.width && s.height && config?.width && config?.height && s.width * s.height < 0.9 * config.width * config.height) {
    // Names the end that limits the picture: the network, the host's encoder or this decoder.
    const cause = bottleneck?.relieving ? LIMITERS[bottleneck.relievingFor] : null;
    add('resolution', 'warn', `Reduced resolution ${s.width}x${s.height} (asked ${config.width}x${config.height}): host scaled down for ${cause ?? 'the network'}`);
  }
  const reduced = bitrateReduced(host);
  if (reduced) {
    const bwe = host.bweKbps != null ? `, network carries ~${mb(host.bweKbps)}` : '';
    add('bitrate', reduced, `Reduced bitrate ${mb(host.encoderKbps)} of ${mb(host.maxKbps)} Mb/s${bwe}`);
  }
  const rtt = rttLevel(s.rttMs);
  if (rtt) add('rtt', rtt, `Slow connection: round trip ${s.rttMs.toFixed(0)} ms`);
  const loss = s.lossPct ?? (host?.loss != null ? host.loss * 100 : null);
  const lossSev = lossLevel(loss);
  if (lossSev) add('loss', lossSev, `Lossy connection: ${loss.toFixed(1)}% packets lost`);
  if (s.tcp) add('tcp', 'warn', 'TCP fallback in use: a lost packet stalls the stream until resent');
  if (s.relayed) add('relay', 'warn', 'Relayed through TURN: extra hop adds delay');
  if (s.freezesDelta > 0) add('freeze', 'bad', 'Picture froze');
  if (s.droppedDelta > 0) add('dropped', 'warn', `Browser dropped ${s.droppedDelta} frame${s.droppedDelta > 1 ? 's' : ''}`);
  const hostDropped = (host?.lateFrames ?? 0) + (host?.lostFrames ?? 0);
  if (hostDropped > 0) add('host-dropped', 'warn', `Host dropped ${hostDropped} frame${hostDropped > 1 ? 's' : ''} (network fell behind)`);
  if (s.pliDelta > 0 || host?.keyframeRequests > 0) add('keyframe', 'warn', 'Keyframe needed to repair the picture (brief stutter)');
  if (host?.sendDrops > 0) add('send-drops', 'warn', `Host socket full: ${host.sendDrops} packets refused`);
  // A low frame rate counts only when the host sends more than is shown.
  if (s.fps != null && host?.fps > 10 && s.fps < 0.8 * host.fps) {
    add('fps', 'warn', `Showing ${s.fps.toFixed(0)} of ${host.fps.toFixed(0)} fps the host sends`);
  }
  if (decodeSlow(s.decodeMs, config?.fps)) add('decode', 'warn', `Slow decode: ${s.decodeMs.toFixed(1)} ms per frame (limit ${decodeLimitMs(config.fps).toFixed(1)})`);
  if (encodeSlow(host?.encodeMs, config?.fps)) add('encode', 'warn', `Slow host encode: ${host.encodeMs.toFixed(1)} ms from capture to encoded (limit ${encodeLimitMs(config.fps).toFixed(1)})`);
  return out.sort((a, b) => (a.sev === b.sev ? 0 : a.sev === 'bad' ? -1 : 1));
}

// Keeps each warning on screen for `holdMs` after it was last seen.
export class Alerts {
  constructor(holdMs = 4000) {
    this.holdMs = holdMs;
    this.seen = new Map();
  }

  update(list, now) {
    for (const a of list) this.seen.set(a.key, { ...a, at: now });
    for (const [k, a] of this.seen) if (now - a.at > this.holdMs) this.seen.delete(k);
    return [...this.seen.values()].sort((a, b) => (a.sev === b.sev ? 0 : a.sev === 'bad' ? -1 : 1));
  }

  clear() {
    this.seen.clear();
  }
}

function route(s) {
  if (s.relayed) return 'TURN relay';
  return s.tcp ? 'TCP fallback' : 'direct UDP';
}

// The overlay's lines for a level, as { text, sev }.
export function render(level, s, recvToDisplayMs, host, config, alerts) {
  const lines = alerts.length ? alerts.map((a) => ({ text: `! ${a.text}`, sev: a.sev })) : [{ text: 'OK', sev: 'ok' }];
  const est = s.rttMs != null && recvToDisplayMs != null ? s.rttMs / 2 + recvToDisplayMs : null;
  if (level === 'essential') {
    const want = config?.fps ? ` / ${config.fps}` : '';
    lines.push(
      { text: `${s.width ?? '–'}x${s.height ?? '–'}  fps ${f(s.fps)}${want}  bitrate ${f(s.bitrateMbps, 1)} Mb/s` },
      { text: `rtt ${f(s.rttMs)} ms  ${route(s)}  latency est ${f(est, 0)} ms` },
    );
    return lines;
  }
  for (const text of `${format(s, recvToDisplayMs)}\n${formatHost(host)}`.split('\n')) lines.push({ text });
  lines.push({ text: `connection ${route(s)}  loss ${s.lossPct == null ? '–' : s.lossPct.toFixed(1) + '%'}` });
  if (level === 'debug') {
    const t = s.totals;
    lines.push(
      { text: `route ${s.route ?? '–'}` },
      { text: `asked ${config ? `${config.width}x${config.height}@${config.fps} ${config.codec} ${(config.bitrateKbps / 1000).toFixed(1)} Mb/s ${config.quality ?? ''}` : '–'}` },
      { text: `totals packets ${t.packets}  frames ${t.frames}  keyframes ${t.keyframes}  nacks ${t.nacks}  plis ${t.plis}  frozen ${t.freezeSec.toFixed(1)} s` },
      { text: `host raw ${host ? JSON.stringify({ ...host, type: undefined }) : '–'}` },
    );
  }
  return lines;
}
