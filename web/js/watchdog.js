// Notices a video stream that arrives but never decodes and says when to ask the host for a new
// keyframe.
//
// The absence of decoded frames says nothing by itself: on a still desktop the host repeats the
// picture only about once a second, while padding and resent packets keep the byte count growing.
// "Bytes but no frame for a second" is then the normal state. So a stall is timed from what came
// in and was not decoded:
//
// - Complete frames (`framesReceived`) keep coming and none is decoded: the decoder is stuck or
//   waits for a keyframe. Padding never completes a frame, and one frame a second is not "keeps
//   coming" (STEADY_GAP_MS), so a still desktop can't look like this and STALL_MS can be short.
// - One complete frame came and is still not decoded BROKEN_MS later. That is the still desktop
//   whose decoder is stuck; the limit leaves room for the next repeat to be decoded.
// - Packets are missing (`packetsLost`, `nackCount`) and nothing has decoded for BROKEN_MS since:
//   the stream is broken by loss. A resend that arrives ends it, and one that can still come does
//   so well within that time: the host forgets a packet as soon as it sends another one 250 ms or
//   more later (`max_resend_age`). At 200 ms of round trip only the first request of a stream in
//   motion is in time, so a packet lost twice in a row is gone for good, which at 3% loss happens
//   about once a second at 1000 packets/s. Then only a keyframe helps, and asking is right; the
//   host doesn't take such asks for one long stall, since frames decode between them. Losing the
//   last packet of a still picture starts nothing until the next repeat shows the gap, and by then
//   the host has forgotten it. It takes a second look to be sure of a loss that was counted
//   together with a decoded frame, since that frame may be the very one the resend completed:
//   either the count grows again (the browser repeats its NACKs) or original packets keep coming
//   with nothing decoded, which a still desktop's don't.
// - Only bytes keep coming, with nothing missing. That is padding, or a large keyframe still
//   crossing a slow link, where asking for another would start it over. Two whole repeats of a
//   still picture can also be lost before a third shows it, and until then nothing is known to be
//   missing. So this waits SLOW_STALL_MS, as does
//   loss before the first picture: that one is the large keyframe, and the browser asks for another
//   by itself (PLI) while it has none. Browsers without the counters above only have this way.
//
// So a picture in motion that stops is asked about within 2 s. On a still desktop, whose repeats
// come a second apart, the time counts from the repeat that shows something is wrong: nothing that
// arrives before it differs from a picture that merely didn't change.
//
// Measurement switch (GOAL-50): the page address with `?WS_G50_WATCHDOG=old` turns the second and
// third way off, as before them. The page reads it once; it is no environment variable because the
// host has no part in this.

// How often to look (main.js): often enough that finding a stall takes little longer than its
// limit.
export const POLL_MS = 250;
export const STALL_MS = 1000;
// A little under five polls, so that a poll that comes a few ms early doesn't cost one more.
export const BROKEN_MS = 1200;
// Room for a large keyframe to cross a slow link, and for a still desktop to lose two repeats in a
// row before the third shows the gap: over 3 s without a frame.
export const SLOW_STALL_MS = 3500;
export const RETRY_MS = 2000;

// Frames whose arrivals are seen further apart than this are too few for STALL_MS. Well under the
// 750 ms at which 250 ms polls can see a still desktop's once-a-second repeats.
const STEADY_GAP_MS = 600;
// Bytes further apart than this are not one stall: the link was down. Over the longest gap
// between repeats plus a poll.
const QUIET_MS = 1500;
// Asking helps only while something comes in. On a still desktop without padding that is once a
// second, and waiting for the poll that sees it would cost up to a second more.
const LIVE_MS = 1000;

// The watchdog's options for a page opened with `params` (see the switch above).
export function watchdogOptions(params) {
  return { broken: params.get('WS_G50_WATCHDOG')?.trim().toLowerCase() !== 'old' };
}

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
  constructor({ stallMs = STALL_MS, brokenMs = BROKEN_MS, slowMs = SLOW_STALL_MS, retryMs = RETRY_MS, broken = true } = {}) {
    this.stallMs = stallMs;
    this.brokenMs = broken ? brokenMs : Infinity;
    this.slowMs = slowMs;
    this.retryMs = retryMs;
    // What came in since a frame was last decoded.
    this.frames = new Arrivals(STEADY_GAP_MS);
    this.bytes = new Arrivals(QUIET_MS);
    // Original packets (not resends or padding) since a loss.
    this.media = new Arrivals(STEADY_GAP_MS);
    this.reset();
  }

  reset() {
    this.last = null;
    // When bytes last came. Kept when a frame is decoded, unlike the rest: an outage can begin right
    // after one.
    this.heardAt = null;
    this.clear();
  }

  clear() {
    this.frames.clear();
    this.bytes.clear();
    this.media.clear();
    // When a complete frame came, and when packets went missing, with nothing decoded since.
    this.undecodedAt = null;
    this.lostAt = null;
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
      lost: video.packetsLost ?? 0,
      nacks: video.nackCount ?? 0,
      // `packetsReceived` includes the resend stream, which carries the padding too. Without its
      // own count the two can't be told apart.
      originals: video.retransmittedPacketsReceived != null ? (video.packetsReceived ?? 0) - video.retransmittedPacketsReceived : 0,
    };
    const prev = this.last;
    this.last = cur;
    // Bytes after a silence this long follow an outage. A first look, or one at a new connection,
    // has nothing to compare with and counts as hearing something.
    const outage = this.heardAt != null && now - this.heardAt > QUIET_MS;
    if (!prev || cur.bytes !== prev.bytes) this.heardAt = now;
    if (!prev) return false;
    if (cur.bytes < prev.bytes) { // the counts are those of a new connection
      this.clear();
      return false;
    }
    const lost = cur.decoded > 0 && (cur.lost > prev.lost || cur.nacks > prev.nacks);
    if (cur.decoded !== prev.decoded) {
      this.clear();
      if (lost) this.media.add(now);
      return false;
    }
    let slow = false;
    let stuck = false;
    if (cur.bytes !== prev.bytes) {
      // What was missing before an outage may only be on its way.
      if (outage) {
        this.undecodedAt = null;
        this.lostAt = null;
      }
      slow = this.bytes.add(now) >= this.slowMs;
      if (cur.received > prev.received) {
        stuck = this.frames.add(now) >= this.stallMs;
        this.undecodedAt ??= now;
      }
    }
    if (lost) this.lostAt ??= now;
    if (cur.originals > prev.originals && (lost || this.media.latest != null)) this.media.add(now);
    if (!slow && !stuck && !this.isBroken(now)) return false;
    if (this.asked != null && now - this.asked < this.retryMs) return false;
    this.asked = now;
    return true;
  }

  // Whether a frame, or a missing packet, has been waited for too long on a link that is alive.
  isBroken(now) {
    if (now - this.heardAt > LIVE_MS) return false;
    const since = (at) => (at == null ? 0 : now - at);
    // The time original packets kept coming, not the time since the first: one repeat of a still
    // picture is not a stream that goes on without being decoded.
    const came = this.media.latest - this.media.first;
    return Math.max(since(this.undecodedAt), since(this.lostAt), came) >= this.brokenMs;
  }
}
