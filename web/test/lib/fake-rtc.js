// Stand-ins for WebSocket, RTCPeerConnection and data channels, with the host's side of each as
// methods, so a test plays the host message by message. They record what the page sent and do nothing
// by themselves. The e2e tests cover what real browsers do with it.

import { replaceGlobals } from './fake-clock.js';

export class FakeSocket {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;
  // Every socket opened, oldest first.
  static all = [];

  constructor(url, protocols) {
    this.url = url;
    this.protocols = protocols;
    this.readyState = FakeSocket.CONNECTING;
    this.sent = [];
    FakeSocket.all.push(this);
  }

  send(text) {
    this.sent.push(JSON.parse(text));
  }

  close() {
    if (this.readyState === FakeSocket.CLOSED) return;
    this.readyState = FakeSocket.CLOSED;
    queueMicrotask(() => this.onclose?.({ code: 1000 }));
  }

  // The host's side.
  accept() {
    this.readyState = FakeSocket.OPEN;
    this.onopen?.();
  }

  // Nobody answered: browsers report an error, then a close.
  refuse() {
    this.readyState = FakeSocket.CLOSED;
    this.onerror?.();
    this.onclose?.({ code: 1006 });
  }

  drop(code = 1006) {
    this.readyState = FakeSocket.CLOSED;
    this.onclose?.({ code });
  }

  // An object goes as JSON, a string as it is.
  receive(msg) {
    this.onmessage?.({ data: typeof msg === 'string' ? msg : JSON.stringify(msg) });
  }
}

export class FakeChannel {
  constructor(label) {
    this.label = label;
    this.readyState = 'connecting';
    this.bufferedAmount = 0;
    this.sent = [];
  }

  // What was sent as text, parsed.
  get messages() {
    return this.sent.filter((d) => typeof d === 'string').map((d) => JSON.parse(d));
  }

  send(data) {
    this.sent.push(data);
  }

  // The host's side.
  open() {
    this.readyState = 'open';
    this.onopen?.();
  }

  // An object goes as JSON, text and bytes as they are.
  receive(data) {
    const raw = typeof data === 'string' || data instanceof ArrayBuffer;
    this.onmessage?.({ data: raw ? data : JSON.stringify(data) });
  }
}

let trackCount = 0;

export class FakeTrack extends EventTarget {
  constructor(kind) {
    super();
    this.kind = kind;
    this.id = `track-${++trackCount}`;
    this.stopped = false;
    this.muted = false;
  }

  // Stopped by the page: no event.
  stop() {
    this.stopped = true;
  }

  // The browser or the system ends it.
  end() {
    this.stopped = true;
    this.dispatchEvent(new Event('ended'));
  }

  // The system silences it, or lets it go on.
  mute(muted) {
    this.muted = muted;
    this.dispatchEvent(new Event(muted ? 'mute' : 'unmute'));
  }
}

export class FakeMediaStream {
  constructor() {
    this.tracks = [];
  }

  addTrack(track) {
    this.tracks.push(track);
  }

  getTracks() {
    return this.tracks;
  }
}

// An offer with one media section per kind.
export const offerSdp = (...kinds) => ['v=0', ...kinds.map((k) => `m=${k} 9 UDP/TLS/RTP/SAVPF 96`), ''].join('\r\n');

const ANSWER = ['v=0', 'm=audio 9 UDP/TLS/RTP/SAVPF 111', 'a=rtpmap:111 opus/48000/2', 'a=fmtp:111 minptime=10', ''].join('\r\n');

export class FakePeer {
  // Every peer connection made, oldest first.
  static all = [];

  constructor(config) {
    this.config = config;
    this.connectionState = 'new';
    this.transceivers = [];
    this.channels = {};
    // What getStats() reports, by id. A receiver leaves out what names another track or mid.
    this.stats = new Map();
    FakePeer.all.push(this);
  }

  async setRemoteDescription(description) {
    this.remoteDescription = description;
    this.transceivers = [...description.sdp.matchAll(/^m=(\w+)/gm)].map(([, kind], index) => {
      const track = new FakeTrack(kind);
      const mid = String(index);
      const own = ([, s]) => (s.trackIdentifier ?? track.id) === track.id && (s.mid ?? mid) === mid;
      return {
        mid,
        direction: 'recvonly',
        receiver: { track, getStats: async () => new Map([...this.stats].filter(own)) },
        sender: {
          track: null,
          async replaceTrack(sent) { this.track = sent; },
        },
      };
    });
  }

  async createAnswer() {
    return { type: 'answer', sdp: ANSWER };
  }

  async setLocalDescription(description) {
    this.localDescription = description;
  }

  getTransceivers() {
    return this.transceivers;
  }

  async getStats() {
    return this.stats;
  }

  close() {
    this.connectionState = 'closed';
  }

  // The host's side.
  setState(state) {
    this.connectionState = state;
    this.onconnectionstatechange?.();
  }

  // The media of section `index` starts.
  deliver(index) {
    const transceiver = this.transceivers[index];
    this.ontrack({ transceiver, receiver: transceiver.receiver, track: transceiver.receiver.track });
  }

  channel(label) {
    const channel = this.channels[label] = new FakeChannel(label);
    this.ondatachannel({ channel });
    return channel;
  }
}

// Puts these in place of the browser's; returns a function that takes them away again.
export function installRtc() {
  FakeSocket.all = [];
  FakePeer.all = [];
  return replaceGlobals({ WebSocket: FakeSocket, RTCPeerConnection: FakePeer, MediaStream: FakeMediaStream });
}
