// An opt-in log (`?diag`) for chasing freezes and unexpected keyframes.

const SAMPLE_MS = 250;
const FREEZE_MS = 50;
// About an hour of samples; the oldest go first.
const MAX_LINES = 50000;

// Cumulative inbound video counters worth logging; deltas are worked out when reading the log.
const VIDEO_FIELDS = [
  'framesReceived', 'framesDecoded', 'framesDropped', 'keyFramesDecoded', 'freezeCount',
  'totalFreezesDuration', 'pauseCount', 'packetsReceived', 'packetsLost', 'nackCount', 'pliCount',
  'firCount', 'retransmittedPacketsReceived', 'bytesReceived', 'totalDecodeTime',
  'jitterBufferDelay', 'jitterBufferEmittedCount', 'frameWidth', 'frameHeight',
];

// The same for sound: what the host is told once a second (see audioDelta), and the two totals that
// give the sample rate.
const AUDIO_FIELDS = [
  'concealedSamples', 'silentConcealedSamples', 'concealmentEvents', 'packetsReceived',
  'packetsDiscarded', 'packetsLost', 'insertedSamplesForDeceleration', 'removedSamplesForAcceleration',
  'jitterBufferDelay', 'jitterBufferEmittedCount', 'totalSamplesReceived', 'totalSamplesDuration',
];

export function diagEnabled(params, storage) {
  if (params.has('diag')) return params.get('diag') !== '0';
  try { return storage?.getItem('ws-diag') === '1'; } catch { return false; }
}

function sample(s, fields) {
  const out = {};
  for (const k of fields) if (s[k] != null) out[k] = typeof s[k] === 'number' ? +s[k].toFixed(4) : s[k];
  return out;
}

// The fields above from an inbound-rtp stats object.
export const videoSample = (s) => sample(s, VIDEO_FIELDS);
export const audioSample = (s) => sample(s, AUDIO_FIELDS);

export class DiagLog {
  constructor() {
    this.lines = [];
    this.timer = 0;
    this.decoder = null;
    this.lastFrame = null;
    this.frameHandle = 0;
    this.heldMotion = null;
    this.heldLast = '';
  }

  add(kind, data) {
    this.lines.push(`${Date.now()} ${performance.now().toFixed(1)} ${kind} ${JSON.stringify(data)}`);
    if (this.lines.length > MAX_LINES) this.lines.splice(0, this.lines.length - MAX_LINES);
  }

  // `heldMotion()` gives the input's hold counts (InputCapture.heldMotion), or null without input.
  start(pc, video, heldMotion = null) {
    this.stop();
    this.heldMotion = heldMotion;
    this.add('start', { userAgent: navigator.userAgent });
    this.timer = setInterval(async () => {
      this.addHeldMotion();
      let report;
      try { report = await pc.getStats(); } catch { return; }
      for (const s of report.values()) {
        if (s.type === 'inbound-rtp' && s.kind === 'video') {
          this.add('video', videoSample(s));
          if (s.decoderImplementation && s.decoderImplementation !== this.decoder) {
            this.decoder = s.decoderImplementation;
            this.add('decoder', { decoder: this.decoder, powerEfficient: s.powerEfficientDecoder ?? null });
          }
        } else if (s.type === 'inbound-rtp' && s.kind === 'audio') {
          this.add('audio', audioSample(s));
        } else if (s.type === 'candidate-pair' && s.nominated && s.state === 'succeeded') {
          this.add('pair', { rttMs: s.currentRoundTripTime != null ? +(s.currentRoundTripTime * 1000).toFixed(1) : null, bytesReceived: s.bytesReceived });
        }
      }
    }, SAMPLE_MS);
    if (video.requestVideoFrameCallback) {
      const cb = (now, meta) => {
        if (this.lastFrame && now - this.lastFrame.now > FREEZE_MS) {
          this.add('frame_gap', {
            gapMs: +(now - this.lastFrame.now).toFixed(1),
            framesBetween: meta.presentedFrames - this.lastFrame.presented - 1,
            rtpTimestamp: meta.rtpTimestamp ?? null,
            recvToShowMs: meta.receiveTime ? +(meta.expectedDisplayTime - meta.receiveTime).toFixed(1) : null,
          });
        }
        this.lastFrame = { now, presented: meta.presentedFrames };
        this.frameHandle = video.requestVideoFrameCallback(cb);
      };
      this.frameHandle = video.requestVideoFrameCallback(cb);
      this.video = video;
    }
  }

  // Logs the hold counts when they changed, and once at the start, so that a log without holds says
  // so.
  addHeldMotion() {
    const held = this.heldMotion?.();
    if (!held) return;
    const text = JSON.stringify(held);
    if (text === this.heldLast) return;
    this.heldLast = text;
    this.add('input_held', held);
  }

  stop() {
    this.addHeldMotion();
    this.heldMotion = null;
    this.heldLast = '';
    clearInterval(this.timer);
    this.timer = 0;
    if (this.frameHandle) this.video?.cancelVideoFrameCallback(this.frameHandle);
    this.frameHandle = 0;
    this.lastFrame = null;
    this.decoder = null;
  }

  save() {
    const blob = new Blob([this.lines.join('\n') + '\n'], { type: 'text/plain' });
    const a = document.createElement('a');
    a.href = URL.createObjectURL(blob);
    a.download = `ws-diag-browser-${Math.floor(Date.now() / 1000)}.log`;
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 1000);
  }
}
