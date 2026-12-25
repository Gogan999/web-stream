// What "healthy" means for the stream, in one place.

export const LIMITS = Object.freeze({
  // Packet loss, percent of packets.
  lossWarnPct: 1,
  lossBadPct: 5,
  // Round trip, ms.
  rttWarnMs: 80,
  rttBadMs: 150,
  decodeShare: 0.6,
  encodeShare: 1,
  bandwidthShare: 0.85,
  movingShare: 0.8,
  // The host leaves out raises of the encoder's target under 10%, so it can stay this far below.
  reachedShare: 0.9,
  // An encoder sending less than this share of its target has a picture that needs no more.
  usedShare: 0.8,
  reducedBitrateShare: 0.6,
  severeBitrateShare: 0.25,
  // What a slower encoder setting may take: this much more per frame than the one before, ms, and
  // this share of a frame's time in all.
  encodeExtraMs: 3,
  encodeShortShare: 0.5,
  // Keyframe requests tolerated in one auto-tune window.
  keyframesTolerated: 1,
});

export const frameMs = (fps) => (fps > 0 ? 1000 / fps : null);

// null, 'warn' or 'bad'.
export function lossLevel(pct) {
  if (pct == null || pct < LIMITS.lossWarnPct) return null;
  return pct >= LIMITS.lossBadPct ? 'bad' : 'warn';
}

export function rttLevel(ms) {
  if (ms == null || ms < LIMITS.rttWarnMs) return null;
  return ms >= LIMITS.rttBadMs ? 'bad' : 'warn';
}

// The slowest decode or encode that is still healthy at this frame rate, in ms (null: unknown
// rate).
export function decodeLimitMs(fps) {
  const f = frameMs(fps);
  return f == null ? null : f * LIMITS.decodeShare;
}
export function encodeLimitMs(fps) {
  const f = frameMs(fps);
  return f == null ? null : f * LIMITS.encodeShare;
}
export const decodeSlow = (ms, fps) => ms != null && decodeLimitMs(fps) != null && ms > decodeLimitMs(fps);
export const encodeSlow = (ms, fps) => ms != null && encodeLimitMs(fps) != null && ms > encodeLimitMs(fps);

// Whether encoding stays short enough for a slower setting to be worth its delay, when it took
// `beforeMs` at the setting before. Unknown counts as no.
export const encodeStaysShort = (ms, beforeMs, fps) => ms != null && beforeMs != null && fps > 0
  && ms <= beforeMs + LIMITS.encodeExtraMs && ms <= frameMs(fps) * LIMITS.encodeShortShare;

// Whether the picture is moving, from the host's actual frame rate.
export const moving = (hostFps, fps) => hostFps != null && hostFps >= fps * LIMITS.movingShare;

// The estimate only climbs as far as what is sent.
export const bandwidthShort = (bweKbps, targetKbps, isMoving) =>
  isMoving && bweKbps != null && bweKbps < targetKbps * LIMITS.bandwidthShare;

// Whether the encoder is set to the bitrate asked for. Unknown counts as yes, here and below.
export const bitrateReached = (encoderKbps, askedKbps) =>
  encoderKbps == null || encoderKbps >= askedKbps * LIMITS.reachedShare;

// Whether the picture fills the bitrate it is given.
export const bitrateUsed = (sentKbps, targetKbps) =>
  sentKbps == null || targetKbps == null || sentKbps >= targetKbps * LIMITS.usedShare;

// The encoder's target sits well under its ceiling and the encoder uses what it is given.
export function bitrateReduced(host) {
  if (host?.encoderKbps == null || !(host.maxKbps > 0)) return null;
  if (!bitrateUsed(host.sentKbps, host.encoderKbps) || host.encoderKbps >= LIMITS.reducedBitrateShare * host.maxKbps) return null;
  return host.encoderKbps < LIMITS.severeBitrateShare * host.maxKbps ? 'bad' : 'warn';
}
