// Captures keyboard, mouse and gamepads and sends them to the host.

import * as P from './protocol.js';
import { hidUsage } from './keymap.js';
import { toXInput, sameState } from './gamepad.js';
import { CHANNELS } from './session.js';
import { TouchGestures, HOLD_MS, SECOND_FINGER_MS } from './touch.js';
import { pictureRect } from './picture.js';

export { pictureRect };

const GAMEPAD_KEEPALIVE_MS = 100;
const MAX_PADS = 4;
// What presses a focused button of the page.
const PRESSES = new Set(['Enter', 'NumpadEnter', 'Space']);
const PASTE_USAGE = hidUsage('KeyV');
const CTRL_L = hidUsage('ControlLeft');
const CTRL_R = hidUsage('ControlRight');
// Once the pointer has rested this long, its last absolute position is re-sent reliably.
export const ABS_SETTLE_MS = 100;
// Gamepad poll interval, Chrome's own read rate.
export const GAMEPAD_POLL_MS = 4;
// Mouse motion goes out at most this often.
export const MOTION_GAP_MS = 2;

// Chrome reports ~100 px per wheel notch; Windows expects 120 per notch.
export function wheelToDelta(e) {
  const scale = e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? 120 : 1.2;
  return { dx: Math.round(e.deltaX * scale), dy: Math.round(-e.deltaY * scale) };
}

// Picture pixels per CSS pixel of the letterboxed video.
export function pictureScale(rect, videoW, videoH) {
  if (!videoW || !videoH || !rect.width || !rect.height) return 1;
  return Math.max(videoW / rect.width, videoH / rect.height);
}

// Map a client point to 0..1 over the host display inside a letterboxed (object-fit: contain)
// video, leaving out both the page's bars and any the host drew into the frame (see pictureRect).
export function videoPoint(clientX, clientY, rect, videoW, videoH, clamp = false, display = null) {
  if (!videoW || !videoH) return null;
  const scale = Math.min(rect.width / videoW, rect.height / videoH);
  const pic = pictureRect(videoW, videoH, display);
  const w = pic.width * scale;
  const h = pic.height * scale;
  const left = rect.left + (rect.width - videoW * scale) / 2 + pic.x * scale;
  const top = rect.top + (rect.height - videoH * scale) / 2 + pic.y * scale;
  const x = (clientX - left) / w;
  const y = (clientY - top) / h;
  if (clamp) return { x: Math.min(1, Math.max(0, x)), y: Math.min(1, Math.max(0, y)) };
  if (x < 0 || x > 1 || y < 0 || y > 1) return null;
  return { x, y };
}

// Counts how often input had to wait for the motion channel to drain, and for how long.
export class HoldCounter {
  constructor() {
    this.count = 0;
    this.ms = 0;
    this.maxMs = 0;
    this.since = null;
  }

  // Notes at `now` whether something is waiting. One hold lasts until nothing does.
  note(waiting, now) {
    if (waiting) {
      if (this.since == null) {
        this.since = now;
        this.count++;
      }
    } else if (this.since != null) {
      const ms = now - this.since;
      this.ms += ms;
      this.maxMs = Math.max(this.maxMs, ms);
      this.since = null;
    }
  }

  // The totals at `now`, with a hold still going on counted up to then.
  totals(now) {
    const ms = this.since == null ? 0 : now - this.since;
    return { holds: this.count, heldMs: +(this.ms + ms).toFixed(1), maxMs: +Math.max(this.maxMs, ms).toFixed(1) };
  }
}

export class InputCapture {
  constructor({ session, video, video2 = null, stage, onHotkey, keyTarget = null, onKeySent = null, onReleaseAll = null, displaySize = null, displaySize2 = null, zoom = null, onBeforePaste = null, blocked = null, pageZoomed = null, pad = null }) {
    this.pad = pad; // no picture, only a trackpad: { speed(), button(b, down), holds() } (pad.js)
    this.blocked = blocked; // page UI is in use: nothing goes to the host
    this.pageZoomed = pageZoomed; // touches move the page back, not the host
    this.session = session;
    this.video = video;
    this.video2 = video2;
    this.stage = stage;
    this.onHotkey = onHotkey;
    this.keyTarget = keyTarget;
    this.onKeySent = onKeySent;
    this.onBeforePaste = onBeforePaste;
    this.keyGate = null; // pending key sends behind a paste's wait
    this.releaseEpoch = 0; // counts releaseAll()s
    this.onReleaseAll = onReleaseAll;
    this.displaySize = displaySize;
    this.displaySize2 = displaySize2;
    this.zoom = zoom;
    this.touchActive = false;
    this.touchRest = { x: 0, y: 0 };
    this.holdTimer = 0;
    this.slideTimer = 0;
    this.gestures = new TouchGestures({
      move: (dx, dy) => this.touchMove(dx, dy),
      moveTo: (x, y, reliable) => this.touchMoveTo(x, y, reliable),
      button: (b, down) => (this.pad ? this.pad.button(b, down) : this.touchButton(b, down)),
      holds: () => !!this.pad?.holds(),
      wheel: (dx, dy) => {
        const b = this.touchBatch;
        if (b) {
          b.wheel = { dx: (b.wheel?.dx ?? 0) + dx, dy: (b.wheel?.dy ?? 0) + dy };
          return;
        }
        this.rel(P.wheel(dx, dy));
        this.onKeySent?.(0, false);
      },
      haptic: () => navigator.vibrate?.(15),
      pinch: (ratio, x, y, dx, dy) => this.zoom?.pinch(ratio, x, y, dx, dy),
      pans: () => !!this.zoom?.pans,
    });
    this.mode = 'relative'; // 'relative' (pointer lock) or 'absolute'
    this.heldKeys = new Set();
    this.pageKey = null; // the last such key that went down for the page, not the host
    this.pads = new Array(MAX_PADS).fill(null); // last sent state per slot
    this.motion = { dx: 0, dy: 0, abs: null };
    this.padSentAt = new Array(MAX_PADS).fill(0);
    this.padSeq = new Array(MAX_PADS).fill(0);
    this.absSeq = 0;
    this.absLast = null;
    this.absSettleTimer = 0;
    this.abort = new AbortController();
    this.rafId = 0;
    this.padTimer = 0;
    this.motionTimer = 0;
    this.motionSentAt = -Infinity;
    this.mouseHolds = new HoldCounter();
    this.padHolds = new HoldCounter();
  }

  // How often and how long mouse (or touch) motion and gamepad sticks waited for the motion channel,
  // for the diagnostic log.
  heldMotion() {
    const now = performance.now();
    return { mouse: this.mouseHolds.totals(now), pads: this.padHolds.totals(now) };
  }

  get locked() {
    return document.pointerLockElement === this.video ||
      (!!this.video2 && this.video2.ownerDocument.pointerLockElement === this.video2);
  }

  // The video stream under a mouse event: 1 for the second monitor's, else 0.
  laneOf(e) {
    return this.video2 && e.target === this.video2 ? 1 : 0;
  }

  // Input reaches the host only while the user has clearly handed it to the stream.
  get active() {
    if (this.blocked?.()) return false;
    return this.locked || (this.mode === 'absolute' && this.stageFocused) || this.touchActive ||
      (!!this.keyTarget && document.activeElement === this.keyTarget);
  }

  // Pending motion goes first.
  rel(buf) {
    this.flushMotion();
    this.session.sendInput(CHANNELS.INPUT, buf);
  }

  start() {
    const opt = { signal: this.abort.signal };
    const v = this.video;

    // Mouse events are taken at the document; ours() keeps toolbar clicks out of the stream.
    const fromTouch = (e) => e.sourceCapabilities?.firesTouchEvents === true;
    const ours = (e) => (this.locked || e.target === v || (!!this.video2 && e.target === this.video2)) && !fromTouch(e) && !this.pageZoomed?.() && !this.blocked?.();
    // A pointer already on the video when capture starts gets no mouseenter. A locked pointer's
    // events say nothing about where it is.
    const onStage = (e) => {
      if (!ours(e)) return false;
      if (!this.locked) this.stageFocused = true;
      return true;
    };
    document.addEventListener('mousedown', (e) => { if (onStage(e)) this.onMouseDown(e); }, opt);
    document.addEventListener('mouseup', (e) => { if (ours(e)) this.onMouseUp(e); }, opt);
    // Motion uses pointerrawupdate where it exists.
    const raw = 'onpointerrawupdate' in window;
    if (raw) {
      document.addEventListener('pointerrawupdate', (e) => {
        if (e.pointerType !== 'touch' && onStage(e)) this.onMouseMove(e);
      }, opt);
    }
    document.addEventListener('mousemove', (e) => { if (onStage(e) && !raw) this.onMouseMove(e); }, opt);
    document.addEventListener('wheel', (e) => { if (ours(e)) this.onWheel(e); }, { ...opt, passive: false });
    v.addEventListener('contextmenu', (e) => e.preventDefault(), opt);
    this.stage.addEventListener('mouseenter', (e) => { if (!fromTouch(e)) this.stageFocused = true; }, opt);
    this.stage.addEventListener('mouseleave', (e) => {
      if (fromTouch(e)) return;
      if (this.mode === 'absolute' && !this.touchActive) this.releaseAll();
      this.stageFocused = false;
    }, opt);

    if ('ontouchstart' in window) {
      // Touch events where there are any.
      const each = (e, fn) => {
        if (this.pageZoomed?.()) return;
        e.preventDefault();
        const t = performance.now();
        this.batchTouch(() => { for (const c of e.changedTouches) fn(c, t); });
      };
      const active = { ...opt, passive: false };
      v.addEventListener('touchstart', (e) => each(e, (c, t) => this.onTouchDown(c.identifier, c.clientX, c.clientY, t)), active);
      v.addEventListener('touchmove', (e) => each(e, (c, t) => this.gestures.move(c.identifier, c.clientX, c.clientY, t)), active);
      v.addEventListener('touchend', (e) => each(e, (c, t) => this.onTouchUp(c.identifier, t)), active);
      v.addEventListener('touchcancel', () => this.gestures.cancel(), opt);
    } else {
      const touch = (e) => e.pointerType === 'touch' && !this.pageZoomed?.();
      v.addEventListener('pointerdown', (e) => {
        if (!touch(e)) return;
        e.preventDefault();
        this.video.setPointerCapture?.(e.pointerId);
        this.batchTouch(() => this.onTouchDown(e.pointerId, e.clientX, e.clientY, performance.now()));
      }, opt);
      v.addEventListener('pointermove', (e) => {
        if (!touch(e)) return;
        // Coalesced events keep a fast swipe's full path.
        const steps = e.getCoalescedEvents?.();
        const t = performance.now();
        this.batchTouch(() => {
          for (const c of steps?.length ? steps : [e]) this.gestures.move(e.pointerId, c.clientX, c.clientY, t);
        });
      }, opt);
      v.addEventListener('pointerup', (e) => {
        if (touch(e)) this.batchTouch(() => this.onTouchUp(e.pointerId, performance.now()));
      }, opt);
      v.addEventListener('pointercancel', (e) => { if (touch(e)) this.gestures.cancel(); }, opt);
    }
    document.addEventListener('pointerdown', (e) => {
      if (!this.stage.contains(e.target) && e.target !== this.keyTarget) this.touchActive = false;
    }, { ...opt, capture: true });

    window.addEventListener('keydown', (e) => this.onKey(e, true), { ...opt, capture: true });
    window.addEventListener('keyup', (e) => this.onKey(e, false), { ...opt, capture: true });
    window.addEventListener('blur', () => this.releaseAll(), opt);
    document.addEventListener('visibilitychange', () => {
      if (document.hidden) this.releaseAll();
      else this.watchGamepads();
    }, opt);
    document.addEventListener('pointerlockchange', () => { if (!this.locked) this.releaseAll(); }, opt);

    window.addEventListener('gamepadconnected', () => this.watchGamepads(), opt);
    window.addEventListener('gamepaddisconnected', (e) => {
      const i = e.gamepad.index;
      if (i < MAX_PADS && this.pads[i]) {
        this.pads[i] = null;
        this.rel(P.gamepadDisconnect(i));
      }
    }, opt);
    this.session.addEventListener('control', (e) => this.onControl(e.detail), opt);
    const poll = () => { this.flushMotion(); this.pollGamepads(); this.rafId = requestAnimationFrame(poll); };
    this.rafId = requestAnimationFrame(poll);
    this.watchGamepads();
  }

  stop() {
    this.releaseAll();
    this.abort.abort();
    cancelAnimationFrame(this.rafId);
    clearInterval(this.padTimer);
    clearTimeout(this.motionTimer);
    clearTimeout(this.absSettleTimer);
    clearTimeout(this.holdTimer);
    clearTimeout(this.slideTimer);
    if (this.locked) document.exitPointerLock();
  }

  setMode(mode) {
    this.mode = mode;
    this.gestures.setMode(mode === 'relative' ? 'trackpad' : 'direct');
    if (mode === 'absolute' && this.locked) document.exitPointerLock();
  }

  async lockPointer(video = this.video) {
    try {
      await video.requestPointerLock({ unadjustedMovement: true });
    } catch {
      try { await video.requestPointerLock(); } catch { /* user gesture missing */ }
    }
  }

  onMouseDown(e) {
    if (this.mode === 'relative' && !this.locked) {
      e.preventDefault();
      this.lockPointer(this.laneOf(e) ? this.video2 : this.video);
      return;
    }
    if (!this.active) return;
    e.preventDefault();
    if (this.mode === 'absolute') this.onMouseMove(e);
    this.rel(P.mouseButton(e.button, true));
  }

  onMouseUp(e) {
    if (!this.active) return;
    e.preventDefault();
    this.rel(P.mouseButton(e.button, false));
  }

  onMouseMove(e) {
    if (this.locked) {
      this.motion.dx += e.movementX;
      this.motion.dy += e.movementY;
    } else if (this.mode === 'absolute') {
      const lane = this.laneOf(e);
      const video = lane ? this.video2 : this.video;
      const p = videoPoint(e.clientX, e.clientY, video.getBoundingClientRect(),
        video.videoWidth, video.videoHeight, false, (lane ? this.displaySize2 : this.displaySize)?.());
      if (p) this.motion.abs = { ...p, lane };
    }
    const wait = this.motionSentAt + MOTION_GAP_MS - performance.now();
    if (wait <= 0) this.flushMotion();
    else if (!this.motionTimer) {
      this.motionTimer = setTimeout(() => { this.motionTimer = 0; this.flushMotion(); }, wait);
    }
  }

  // Sends pending motion if the channel has room.
  flushMotion() {
    const m = this.motion;
    if (!m.abs && !m.dx && !m.dy) {
      this.mouseHolds.note(false, performance.now()); // what waited was dropped, or came to nothing
      return;
    }
    this.motionSentAt = performance.now();
    if (m.abs) {
      const seq = this.absSeq = (this.absSeq + 1) & 0xffff;
      if (this.session.sendInput(CHANNELS.INPUT_RT, P.mouseAbs(m.abs.x, m.abs.y, seq, m.abs.lane ?? 0))) {
        this.absLast = m.abs;
        m.abs = null;
        this.settleAbs();
      }
    }
    while ((m.dx || m.dy) && this.session.canSend(CHANNELS.INPUT_RT)) {
      const dx = Math.max(-32768, Math.min(32767, m.dx));
      const dy = Math.max(-32768, Math.min(32767, m.dy));
      this.session.sendInput(CHANNELS.INPUT_RT, P.mouseRel(dx, dy));
      m.dx -= dx;
      m.dy -= dy;
    }
    const waiting = !!(m.abs || m.dx || m.dy) && this.session.motionFull();
    this.mouseHolds.note(waiting, performance.now());
  }

  // Re-sends the resting position on the reliable channel.
  settleAbs() {
    clearTimeout(this.absSettleTimer);
    this.absSettleTimer = setTimeout(() => {
      this.absSettleTimer = 0;
      const p = this.absLast;
      if (!p || this.motion.abs) return;
      this.absLast = null;
      this.absSeq = (this.absSeq + 1) & 0xffff;
      this.session.sendInput(CHANNELS.INPUT, P.mouseAbs(p.x, p.y, this.absSeq, p.lane ?? 0));
    }, ABS_SETTLE_MS);
  }

  touchButton(b, down) {
    this.rel(P.mouseButton(b, down));
    if (!down) this.onKeySent?.(0, false); // a click ends a sticky Ctrl/Alt/Shift/Win
  }

  onTouchDown(id, x, y, t) {
    this.touchActive = true;
    if (!this.pad && this.video.paused) this.video.play().catch(() => {});
    this.gestures.down(id, x, y, t);
    clearTimeout(this.holdTimer);
    clearTimeout(this.slideTimer);
    const tick = () => this.batchTouch(() => this.gestures.tick(performance.now()));
    this.slideTimer = setTimeout(tick, SECOND_FINGER_MS + 5);
    this.holdTimer = setTimeout(tick, HOLD_MS + 10);
  }

  onTouchUp(id, t) {
    if (!this.pad && this.video.paused) this.video.play().catch(() => {});
    this.gestures.up(id, t);
    if (!this.gestures.points.size) {
      clearTimeout(this.holdTimer);
      clearTimeout(this.slideTimer);
    }
  }

  // Coalesced touch steps go out as one motion message and one wheel message per event.
  batchTouch(fn) {
    this.touchBatch = { wheel: null };
    try {
      fn();
    } finally {
      const w = this.touchBatch.wheel;
      this.touchBatch = null;
      if (w) this.gestures.out.wheel(w.dx, w.dy);
      this.flushMotion();
    }
  }

  // Host display px for each CSS px of a finger's: by way of the video's where there is a picture.
  touchScale() {
    if (this.pad) return this.pad.speed();
    const vw = this.video.videoWidth;
    const d = this.displaySize?.();
    const pic = pictureRect(vw, this.video.videoHeight, d);
    const toDisplay = d?.width && pic.width ? d.width / pic.width : 1;
    return pictureScale(this.video.getBoundingClientRect(), vw, this.video.videoHeight) * toDisplay;
  }

  touchMove(dx, dy) {
    const scale = this.touchScale();
    const r = this.touchRest;
    r.x += dx * scale;
    r.y += dy * scale;
    const ix = Math.trunc(r.x);
    const iy = Math.trunc(r.y);
    r.x -= ix;
    r.y -= iy;
    this.motion.dx += ix;
    this.motion.dy += iy;
    if (!this.touchBatch) this.flushMotion();
  }

  // `reliable`: where a click is about to land, the position goes on the ordered reliable channel
  // ahead of the button.
  touchMoveTo(x, y, reliable) {
    const p = videoPoint(x, y, this.video.getBoundingClientRect(), this.video.videoWidth, this.video.videoHeight,
      true, this.displaySize?.());
    if (!p) return;
    if (reliable) {
      this.motion.abs = null;
      this.absLast = null;
      clearTimeout(this.absSettleTimer);
      this.absSettleTimer = 0;
      this.absSeq = (this.absSeq + 1) & 0xffff;
      this.rel(P.mouseAbs(p.x, p.y, this.absSeq));
      return;
    }
    this.motion.abs = p;
    if (!this.touchBatch) this.flushMotion();
  }

  onWheel(e) {
    if (!this.active) return;
    e.preventDefault();
    const { dx, dy } = wheelToDelta(e);
    if (dx || dy) this.rel(P.wheel(dx, dy));
  }

  onKey(e, down) {
    if (down && e.ctrlKey && e.altKey && e.shiftKey && this.onHotkey && this.onHotkey(e.code)) {
      e.preventDefault();
      e.stopPropagation();
      return;
    }
    const { active } = this;
    if (down && !e.repeat) this.pageKey = !active && PRESSES.has(e.code) ? e.code : null;
    if (!active) return;
    if (e.target === this.keyTarget &&
        (e.keyCode === 229 || (e.key.length === 1 && !e.ctrlKey && !e.altKey && !e.metaKey))) return;
    const usage = hidUsage(e.code);
    if (!usage) return;
    e.preventDefault();
    e.stopPropagation();
    // The auto-repeat of an Esc that closed a panel, or of the key that chose an entry of the list.
    if (down && e.repeat && (e.code === 'Escape' || e.code === this.pageKey) && !this.heldKeys.has(usage)) return;
    if (down) this.heldKeys.add(usage);
    else if (!this.heldKeys.delete(usage)) return;
    this.sendKey(usage, down);
  }

  // Sends a key.
  sendKey(usage, down) {
    const epoch = this.releaseEpoch;
    const send = () => {
      if (down && epoch !== this.releaseEpoch) return;
      this.rel(P.key(usage, down));
      this.onKeySent?.(usage, down);
    };
    const paste = down && usage === PASTE_USAGE && (this.heldKeys.has(CTRL_L) || this.heldKeys.has(CTRL_R));
    if (!this.keyGate && paste) {
      const wait = this.onBeforePaste?.();
      if (wait) {
        const gate = this.keyGate = Promise.resolve(wait).catch(() => {}).then(send);
        gate.then(() => { if (this.keyGate === gate) this.keyGate = null; });
        return;
      }
    }
    if (this.keyGate) {
      const gate = this.keyGate = this.keyGate.then(send);
      gate.then(() => { if (this.keyGate === gate) this.keyGate = null; });
    } else {
      send();
    }
  }

  // A full press and release of one key, for keys the browser keeps for itself.
  tapKey(usage) {
    const mods = [...this.heldKeys].filter((u) => u >= 0xe0 && u <= 0xe7);
    for (const u of mods) this.rel(P.key(u, false));
    this.rel(P.key(usage, true));
    this.rel(P.key(usage, false));
    for (const u of mods) this.rel(P.key(u, true));
  }

  releaseAll() {
    this.gestures.reset();
    clearTimeout(this.holdTimer);
    clearTimeout(this.slideTimer);
    this.heldKeys.clear();
    this.releaseEpoch++;
    this.onReleaseAll?.();
    this.motion = { dx: 0, dy: 0, abs: null };
    this.padHolds.note(false, performance.now()); // a hidden page stops polling them
    this.rel(P.releaseAll());
  }

  // Polls gamepads every GAMEPAD_POLL_MS while any is connected.
  watchGamepads() {
    if (this.padTimer || this.abort.signal.aborted) return;
    if (![...(navigator.getGamepads?.() ?? [])].some((p) => p?.connected)) return;
    this.padTimer = setInterval(() => {
      if (document.hidden || !this.pollGamepads()) {
        clearInterval(this.padTimer);
        this.padTimer = 0;
      }
    }, GAMEPAD_POLL_MS);
  }

  // Sends what changed; returns whether any gamepad is connected.
  pollGamepads() {
    if (!navigator.getGamepads) return false;
    const now = performance.now();
    let any = false;
    let waiting = false;
    for (const pad of navigator.getGamepads()) {
      if (!pad || !pad.connected || pad.index >= MAX_PADS) continue;
      any = true;
      const i = pad.index;
      const s = toXInput(pad);
      const last = this.pads[i];
      if (!sameState(s, last) || now - this.padSentAt[i] >= GAMEPAD_KEEPALIVE_MS) {
        const seq = (this.padSeq[i] + 1) & 0xffff;
        // Button changes go on the reliable channel; stick and trigger moves and keepalives on the
        // unordered one.
        const sent = !last || s.buttons !== last.buttons
          ? this.session.sendInput(CHANNELS.INPUT, P.gamepadButtons(i, s, seq))
          : this.session.sendInput(CHANNELS.INPUT_RT, P.gamepad(i, s, seq));
        if (sent) {
          this.pads[i] = s;
          this.padSentAt[i] = now;
          this.padSeq[i] = seq;
        } else if (last && s.buttons === last.buttons) {
          waiting ||= this.session.motionFull();
        }
      }
    }
    this.padHolds.note(waiting, now);
    return any;
  }

  onControl(msg) {
    if (msg.type !== 'rumble') return;
    const pad = navigator.getGamepads?.()[msg.index];
    const act = pad?.vibrationActuator;
    if (!act) return;
    const strong = Math.max(0, Math.min(1, +msg.strong || 0));
    const weak = Math.max(0, Math.min(1, +msg.weak || 0));
    if (!strong && !weak) act.reset?.();
    else act.playEffect('dual-rumble', { duration: 5000, strongMagnitude: strong, weakMagnitude: weak }).catch(() => {});
  }
}
