// One streaming session: signaling + RTCPeerConnection + data channels.

import { Signaling } from './signaling.js';

export const CHANNELS = Object.freeze({
  INPUT_RT: 'input-motion',
  INPUT: 'input',
  CONTROL: 'control',
  FILE: 'file',
});

// Queued motion beyond this is stale; hold it back and send the sum later instead.
export const INPUT_RT_MAX_BUFFERED = 1024;

const BYE_TEXT = {
  replaced: 'Disconnected: another browser took over the session',
  host_shutdown: 'Disconnected: host shut down',
  hostShutdown: 'Disconnected: host shut down',
  revoked: 'Disconnected: this browser was unpaired',
};

// How much game audio the browser tries to have in hand, in ms. By itself it wants 20 on a good link,
// and lets that run down to a single packet as the two clocks drift apart; then the next packet to be
// a moment late is heard. On a worse link it wants more than this anyway.
export const AUDIO_BUFFER_MS = 25;

// Play video frames as soon as they decode instead of smoothing with a jitter buffer. Safari has the
// setting from version 27 on.
export function setPlayoutBuffer(receiver) {
  const ms = { video: 0, audio: AUDIO_BUFFER_MS }[receiver.track?.kind];
  if (ms === undefined) return;
  try { receiver.jitterBufferTarget = ms; } catch { /* unsupported */ }
}

// Marks the answer's Opus as stereo.
export function withStereoOpus(sdp) {
  const pts = [...sdp.matchAll(/^a=rtpmap:(\d+) opus\/48000\/2\r?$/gim)].map((m) => m[1]);
  let out = sdp;
  for (const pt of pts) {
    out = out.replace(new RegExp(`^(a=fmtp:${pt} )(.*?)(\r?)$`, 'm'), (line, head, params, cr) =>
      /(^|;)\s*stereo=/.test(params) ? line : `${head}${params};stereo=1;sprop-stereo=1${cr}`);
  }
  return out;
}

// Ends the session `current()` returns when its page is closed or left for good. Without this the
// host only finds out when ICE stops answering, 13-15 s later, and sends video until then.
//
// Only a `pagehide` with `persisted` false says that: the page is being destroyed and can't come
// back. Switching apps or tabs or locking the phone fires `visibilitychange` alone, and a page
// put in the back/forward cache has `persisted` true; both keep their session, as before. A page
// that somehow survives connects again when it is next shown (main.js, `resumed`), since this is
// not the user's Disconnect.
export function endOnPageClose(page, current) {
  page.addEventListener('pagehide', (e) => {
    if (!e.persisted) current()?.close();
  });
}

// What a session without picture and sound asks of the host (docs/dev/signaling.md).
export const NO_MEDIA = 'no-media';
export const withoutMedia = (url) => `${url}${url.includes('?') ? '&' : '?'}media=none`;
// Messages about the picture, the sound and the microphone, which it never sends.
const MEDIA_CONTROL = new Set([
  'requestKeyframe', 'setVideoConfig', 'setAudioConfig', 'setHostResolution', 'restoreHostResolution', 'decoders',
  'listDisplays', 'selectDisplay', 'selectSecondDisplay', 'setCursorPositions', 'setMicEnabled',
]);

export class Session extends EventTarget {
  // `video2` shows the host's second video track, the second monitor, when it has one. `media`
  // false: neither picture nor sound, for a phone used as a trackpad.
  constructor({ signalUrl, token = null, video, video2 = null, media = true }) {
    super();
    this.signalUrl = media ? signalUrl : withoutMedia(signalUrl);
    this.media = media;
    this.token = token;
    this.signal = null;
    this.handedOff = false;
    this.video = video;
    this.video2 = video2;
    this.pc = null;
    this.iceServers = [];
    this.channels = {};
    this.closed = false;
    this.restarts = 0;
    this.micTrack = null;
  }

  // `code` tells the page which failure or retry this is, for wording of its own.
  status(text, state, code = null) {
    this.dispatchEvent(new CustomEvent('status', { detail: { text, state, code } }));
  }

  async start() {
    this.status('Connecting to host…', 'connecting');
    await this.openSignal();
  }

  // A fresh WebSocket; the host answers it with welcome and a new offer.
  async openSignal() {
    const signal = new Signaling(this.signalUrl, this.token);
    this.signal = signal;
    signal.addEventListener('close', (e) => {
      if (this.closed || signal !== this.signal || this.handedOff) return;
      if (this.pc?.connectionState === 'connected') return;
      const refused = e.detail?.code === 1006 && !this.pc;
      this.fail(refused ? 'Could not reach host' : 'Signaling closed', refused ? 'unreachable' : 'signaling');
    });
    signal.addEventListener('message', (e) => {
      if (signal === this.signal) this.onSignal(e.detail).catch((err) => this.fail(err.message, 'error'));
    });
    await signal.open();
    this.handedOff = false;
  }

  // Once the connection is up and `control` is open, the WebSocket isn't needed: tell the host and
  // let it close the socket.
  maybeHandOff() {
    if (this.handedOff || this.pc?.connectionState !== 'connected') return;
    if (this.channels[CHANNELS.CONTROL]?.readyState !== 'open' || !this.signal?.isOpen) return;
    this.handedOff = true;
    this.signal.send({ type: 'handoff' });
  }

  async onSignal(msg) {
    switch (msg.type) {
      case 'welcome': {
        this.iceServers = Array.isArray(msg.ice_servers) ? msg.ice_servers : [];
        // Hosts from before these fields leave them out.
        const features = Array.isArray(msg.features) ? msg.features : [];
        this.dispatchEvent(new CustomEvent('welcome', { detail: { hostId: msg.host_id ?? null, features } }));
        // Before the offer is answered: a host that doesn't know the query would send its picture.
        if (!this.media && !features.includes(NO_MEDIA)) this.fail("Can't be used as a trackpad yet", 'pad-unsupported');
        break;
      }
      case 'offer':
        await this.answer(msg.sdp);
        break;
      case 'error':
        this.status(`Host error: ${msg.message || msg.code}`, 'failed', 'host-error');
        break;
      case 'bye':
        this.fail(BYE_TEXT[msg.reason] || `Disconnected: ${msg.reason}`, `bye:${msg.reason}`);
        break;
    }
  }

  // A restart brings a fresh offer; answer it on a fresh peer connection.
  async answer(sdp) {
    if (this.closed) return;
    this.closePeer();
    const pc = new RTCPeerConnection({ iceServers: this.iceServers, bundlePolicy: 'max-bundle', rtcpMuxPolicy: 'require' });
    this.pc = pc;

    // One stream and video element per video track.
    const stream = new MediaStream();
    const stream2 = new MediaStream();
    pc.ontrack = (e) => {
      if (!this.media) return;
      setPlayoutBuffer(e.receiver);
      const lane = e.track.kind === 'video'
        ? pc.getTransceivers().filter((t) => t.receiver.track.kind === 'video').indexOf(e.transceiver)
        : 0;
      const [s, video] = lane === 1 && this.video2 ? [stream2, this.video2] : [stream, this.video];
      if (lane > 1) return;
      s.addTrack(e.track);
      if (video.srcObject !== s) video.srcObject = s;
      video.play().catch(() => {
        video.muted = true;
        video.play().catch(() => {});
        this.dispatchEvent(new Event('muted'));
      });
    };
    pc.ondatachannel = ({ channel }) => this.onChannel(channel);
    pc.onicecandidate = (e) => {
      if (e.candidate) {
        this.signal.send({ type: 'candidate', candidate: e.candidate.candidate, sdpMid: e.candidate.sdpMid, sdpMLineIndex: e.candidate.sdpMLineIndex });
      }
    };
    pc.onconnectionstatechange = () => {
      if (pc !== this.pc) return;
      const s = pc.connectionState;
      if (s === 'connected') {
        this.restarts = 0;
        this.maybeHandOff();
        this.isRelayed().then((r) => {
          // The route check must not overwrite a drop that happened while it ran.
          if (pc !== this.pc || pc.connectionState !== 'connected') return;
          this.status(r ? 'Connected (TCP fallback, degraded)' : 'Connected', 'connected');
        });
      } else if (s === 'failed') this.restart();
      else if (s === 'disconnected') this.status('Connection interrupted…', 'connecting', 'interrupted');
    };

    await pc.setRemoteDescription({ type: 'offer', sdp });
    for (const t of pc.getTransceivers()) {
      setPlayoutBuffer(t.receiver);
      // Audio is always answered sendrecv, for the mic.
      if (t.receiver.track.kind === 'audio' && this.media) {
        t.direction = 'sendrecv';
        await t.sender.replaceTrack(this.micTrack);
      }
    }
    const answer = await pc.createAnswer();
    await pc.setLocalDescription({ type: 'answer', sdp: withStereoOpus(answer.sdp) });
    this.signal.send({ type: 'answer', sdp: pc.localDescription.sdp });
  }

  // Sends `track` as the mic, now and on any later peer connection.
  async setMicTrack(track) {
    this.micTrack = track;
    const t = this.pc?.getTransceivers().find((x) => x.receiver.track.kind === 'audio');
    if (t) await t.sender.replaceTrack(track).catch(() => {});
  }

  restart() {
    if (this.closed) return;
    if (this.restarts >= 3 || (!this.handedOff && !this.signal?.isOpen)) {
      this.fail('Connection failed', 'lost');
      return;
    }
    this.restarts++;
    this.status('Connection lost, retrying…', 'connecting', 'reconnecting');
    if (!this.handedOff) {
      this.signal.send({ type: 'restart' });
      return;
    }
    this.closePeer();
    this.openSignal().catch(() => setTimeout(() => this.restart(), 1000));
  }

  onChannel(ch) {
    ch.binaryType = 'arraybuffer';
    this.channels[ch.label] = ch;
    if (ch.label === CHANNELS.CONTROL) {
      ch.onmessage = (e) => {
        if (typeof e.data !== 'string') return;
        let msg;
        try { msg = JSON.parse(e.data); } catch { return; }
        if (!msg || typeof msg.type !== 'string') return;
        if (msg.type === 'bye') this.fail(BYE_TEXT[msg.reason] || `Disconnected: ${msg.reason}`, `bye:${msg.reason}`);
        else this.dispatchEvent(new CustomEvent('control', { detail: msg }));
      };
      const opened = () => {
        this.dispatchEvent(new Event('control-open'));
        this.maybeHandOff();
      };
      if (ch.readyState === 'open') opened();
      else ch.onopen = opened;
    } else if (ch.label === CHANNELS.FILE) {
      ch.onmessage = (e) => {
        if (e.data instanceof ArrayBuffer) this.dispatchEvent(new CustomEvent('file-chunk', { detail: e.data }));
      };
    }
  }

  // True when a message on this channel would be sent now.
  canSend(label) {
    const ch = this.channels[label];
    if (!ch || ch.readyState !== 'open') return false;
    return label !== CHANNELS.INPUT_RT || ch.bufferedAmount <= INPUT_RT_MAX_BUFFERED;
  }

  // True when motion has to wait because too much of it is still queued, and not because there is no
  // open channel.
  motionFull() {
    const ch = this.channels[CHANNELS.INPUT_RT];
    return ch?.readyState === 'open' && ch.bufferedAmount > INPUT_RT_MAX_BUFFERED;
  }

  sendInput(label, buf) {
    if (!this.canSend(label)) return false;
    this.channels[label].send(buf);
    return true;
  }

  // Bytes waiting on the file channel, or null when it isn't open.
  fileBuffered() {
    const ch = this.channels[CHANNELS.FILE];
    return ch?.readyState === 'open' ? ch.bufferedAmount : null;
  }

  sendFile(buf) {
    const ch = this.channels[CHANNELS.FILE];
    if (ch?.readyState !== 'open') return false;
    ch.send(buf);
    return true;
  }

  sendControl(msg) {
    if (!this.media && MEDIA_CONTROL.has(msg.type)) return;
    const ch = this.channels[CHANNELS.CONTROL];
    if (ch && ch.readyState === 'open') ch.send(JSON.stringify(msg));
  }

  async isRelayed() {
    try {
      const stats = await this.pc.getStats();
      for (const s of stats.values()) {
        if (s.type === 'candidate-pair' && s.nominated && s.state === 'succeeded') {
          const local = stats.get(s.localCandidateId);
          const remote = stats.get(s.remoteCandidateId);
          return [local, remote].some((c) => c?.candidateType === 'relay' || c?.protocol === 'tcp');
        }
      }
    } catch { /* ignore */ }
    return false;
  }

  fail(text, code = 'error') {
    if (this.closed) return;
    this.close();
    this.status(text, 'failed', code);
  }

  closePeer() {
    if (this.pc) this.pc.close();
    this.pc = null;
    this.channels = {};
    for (const video of [this.video, this.video2]) {
      if (video?.srcObject) {
        for (const t of video.srcObject.getTracks()) t.stop();
        video.srcObject = null;
      }
    }
  }

  close() {
    if (this.closed) return;
    this.closed = true;
    this.signal?.close();
    this.closePeer();
    this.dispatchEvent(new Event('closed'));
  }
}
