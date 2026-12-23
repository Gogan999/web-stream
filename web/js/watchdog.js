// Notices a video stream that arrives but never decodes and says when to ask the host for a new
// keyframe.
//
// The absence of decoded frames says nothing by itself: on a still desktop the host repeats the
// picture only about once a second, while padding and resent packets keep the byte count growing.
// "Bytes but no frame for a second" is then the normal state. So a stall is timed from what came
// in and was not decoded, in two ways:
//
// - Complete frames (`framesReceived`) keep coming and none is decoded: the decoder is stuck or
//   waits for a keyframe. Padding never completes a frame, and one frame a second is not "keeps
//   coming" (STEADY_GAP_MS), so a still desktop can't look like this and STALL_MS can be short.
// - Only bytes keep coming. That may be padding, one lost packet of a still picture (missed only
//   when the next repeat shows the gap, up to a second later), or a large keyframe still crossing
//   a slow link, where asking for another would start it over. No counter tells these from a
//   stream broken by loss, so this waits SLOW_STALL_MS, about as long as a stall always took to
//   be noticed (3-5 s). Browsers without `framesReceived` only have this way.

// How often to look (main.js): often enough that finding a stall takes little longer than its
// limit.
export const POLL_MS = 250;
export const STALL_MS = 1000;
// Room for a still desktop to lose two repeats in a row and have them resent once the third shows
// the gap: over 3 s without a frame, and nothing wrong.
export const SLOW_STALL_MS = 3500;
export const RETRY_MS = 2000;

// Frames whose arrivals are seen further apart than this are too few for STALL_MS. Well under the
// 750 ms at which 250 ms polls can see a still desktop's once-a-second repeats.
const STEADY_GAP_MS = 600;
// Bytes further apart than this are not one stall: the link was down. Over the longest gap
// between repeats plus a poll.
const QUIET_MS = 1500;

// How long something has kept arriving: from its first arrival, starting over after a gap.
class Arrivals {
  constructor(maxGap) {
    this.maxGap = maxGap;
    this.clear();
  }

  clear() {
    this.first = null;
    this.latest = null;
  }

  // Notes an arrival at `now` and returns how long they have been coming.
  add(now) {
    if (this.latest == null || now - this.latest > this.maxGap) this.first = now;
    this.latest = now;
    return now - this.first;
  }
}

export class StallWatchdog {
  constructor({ stallMs = STALL_MS, slowMs = SLOW_STALL_MS, retryMs = RETRY_MS } = {}) {
    this.stallMs = stallMs;
    this.slowMs = slowMs;
    this.retryMs = retryMs;
    // What came in since a frame was last decoded.
    this.frames = new Arrivals(STEADY_GAP_MS);
    this.bytes = new Arrivals(QUIET_MS);
    this.reset();
  }

  reset() {
    this.last = null;
    this.clear();
  }

  clear() {
    this.frames.clear();
    this.bytes.clear();
    this.asked = null;
  }

  // `video` is the receiver's inbound-rtp stats (or null); `now` in ms; `hidden` is a background
  // tab. True when to ask for a keyframe.
  update(video, now, hidden = false) {
    if (!video || hidden) {
      this.reset();
      return false;
    }
    const cur = {
      bytes: video.bytesReceived ?? 0,
      received: video.framesReceived ?? 0,
      decoded: video.framesDecoded ?? 0,
    };
    const prev = this.last;
    this.last = cur;
    if (!prev) return false;
    // A frame was decoded, or the counts are those of a new connection.
    if (cur.decoded !== prev.decoded || cur.bytes < prev.bytes) {
      this.clear();
      return false;
    }
    // Asking helps only while something comes in: on a dead link the requests would queue up and
    // all reach the host when it returns.
    if (cur.bytes === prev.bytes) return false;
    const slow = this.bytes.add(now) >= this.slowMs;
    const stuck = cur.received > prev.received && this.frames.add(now) >= this.stallMs;
    if (!slow && !stuck) return false;
    if (this.asked != null && now - this.asked < this.retryMs) return false;
    this.asked = now;
    return true;
  }
}
