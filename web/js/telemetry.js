// Tells the host how this browser is coping, once a second.

import { snapshot, compute, audioDelta } from './stats.js';

export const INTERVAL_MS = 1000;
// Most an audio figure says: an hour in ms, for a phone that slept.
const AUDIO_MAX = 3_600_000;

// The host drops all the sound figures over one it can't read.
function wholeNumbers(figures) {
  const out = {};
  for (const [k, v] of Object.entries(figures)) {
    if (Number.isFinite(v)) out[k] = Math.min(AUDIO_MAX, Math.max(0, Math.round(v)));
  }
  return out;
}

// The message for one interval, from stats.compute() and stats.audioDelta().
export function clientStats(s, hidden, audio = null) {
  const num = (v) => (v != null && Number.isFinite(v) ? v : null);
  return {
    type: 'clientStats',
    fps: num(s.fps) ?? 0,
    decodeMs: num(s.decodeMs),
    dropped: Math.max(0, s.droppedDelta | 0),
    freezes: Math.max(0, s.freezesDelta | 0),
    hidden: !!hidden,
    ...(audio && { audio: wholeNumbers(audio) }),
  };
}

export class ClientReporter {
  constructor({ getPc, send, isHidden = () => document.hidden }) {
    this.getPc = getPc;
    this.send = send;
    this.isHidden = isHidden;
    this.timer = 0;
    this.prev = null;
  }

  start() {
    this.stop();
    this.timer = setInterval(() => this.tick(), INTERVAL_MS);
  }

  stop() {
    clearInterval(this.timer);
    this.timer = 0;
    this.prev = null;
  }

  async tick() {
    const pc = this.getPc();
    if (!pc) return;
    try {
      const snap = snapshot(await pc.getStats(), performance.now());
      const prev = this.prev;
      this.prev = snap;
      if (!prev || !snap.video) return;
      this.send(clientStats(compute(prev, snap), this.isHidden(), audioDelta(prev, snap)));
    } catch { /* the connection is closing */ }
  }
}
