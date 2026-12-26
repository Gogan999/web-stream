// Runs the page itself (js/main.js, on index.html) in Node, against stand-ins for the browser, the
// PC's pairing API and its side of the stream.
//
// main.js is one script that runs once and keeps its state, so a test file opens one page and its
// tests take it from state to state, like a user. node:test gives every file a process of its own;
// nothing is put back afterwards. Only a file about how the page opens opens several, one after the
// other: each runs main.js anew, and the one before stops with its clock.

import { readFileSync } from 'node:fs';
import { decode } from '../../js/protocol.js';
import { FakeClock, replaceGlobals } from './fake-clock.js';
import { FakeImageData, FakeResizeObserver, FakeTarget, FakeWindow } from './fake-dom.js';
import { FakePeer, FakeSocket, FakeTrack, installRtc, offerSdp } from './fake-rtc.js';

// Where the page is served from.
export const HOME = 'https://pc.local:8443';
export const CODE = '123456';
export const LINK = 'abcdefghijklmnop1234';

export const DISPLAYS = [
  { id: 0, name: 'Main', width: 2560, height: 1440, refreshMhz: 143_998, primary: true, x: 0, y: 0 },
  { id: 1, name: 'Side', width: 1920, height: 1080, x: 2560, y: 0 },
];
// What the host streams before the page asks for anything.
export const HOST_CONFIG = {
  codec: 'h265', width: 2560, height: 1440, fps: 60, bitrateKbps: 30000, quality: 'balanced',
  keyframeScale: 2, recoverDrops: true, minScalePercent: 0,
};

class Page {
  constructor({ pcs, touch }) {
    // Each PC that answers, by origin: { paired, hostId, features }. A PC that is off is not in it, and
    // one from before host ids and features has none.
    this.pcs = pcs;
    this.requests = [];
    this.questions = []; // what confirm() asked
    this.answer = true; // and what the user says
    this.addresses = []; // what replaced the address in the bar
    this.clipboard = null; // null: the browser doesn't allow reading it
    this.micRefused = false;
    this.wakeLocks = [];
    this.storage = new Map();
    // The main pointer: a finger, or a mouse.
    this.pointer = Object.assign(new FakeTarget(), { matches: touch });
    this.clock = new FakeClock();
    this.window = new FakeWindow(readFileSync(new URL('../../index.html', import.meta.url), 'utf8'));
    this.document = this.window.document;
  }

  install(url, stored) {
    const { protocol, host, origin, pathname, search, hash } = new URL(url);
    for (const [key, value] of Object.entries(stored)) this.storage.set(key, JSON.stringify(value));
    installRtc();
    replaceGlobals({
      window: this.window,
      document: this.document,
      location: { protocol, host, origin, pathname, search, hash },
      history: { replaceState: (_state, _title, to) => { this.addresses.push(to); } },
      navigator: this.navigator(),
      screen: { width: 1920, height: 1080 },
      localStorage: {
        getItem: (key) => this.storage.get(key) ?? null,
        setItem: (key, value) => { this.storage.set(key, String(value)); },
        removeItem: (key) => { this.storage.delete(key); },
      },
      matchMedia: () => this.pointer,
      confirm: (question) => { this.questions.push(question); return this.answer; },
      fetch: (to, options) => this.fetch(to, options),
      ResizeObserver: FakeResizeObserver,
      ImageData: FakeImageData,
      RTCRtpReceiver: { getCapabilities: () => ({ codecs: [{ mimeType: 'video/H264' }, { mimeType: 'video/H265' }] }) },
    });
    this.clock.install();
  }

  navigator() {
    return {
      userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/140.0.0.0 Safari/537.36',
      getGamepads: () => [],
      clipboard: {
        readText: async () => {
          if (this.clipboard === null) throw new Error('NotAllowedError');
          return this.clipboard;
        },
        writeText: async (text) => { this.clipboard = text; },
      },
      mediaCapabilities: {
        decodingInfo: async ({ video }) => ({ supported: true, smooth: true, powerEfficient: /H265/.test(video.contentType) }),
      },
      mediaDevices: {
        getUserMedia: async () => {
          if (this.micRefused) throw new Error('Permission denied');
          this.mic = new FakeTrack('audio');
          return { getAudioTracks: () => [this.mic] };
        },
      },
      wakeLock: {
        request: async () => {
          const lock = Object.assign(new EventTarget(), { held: true, release: async () => { lock.held = false; } });
          this.wakeLocks.push(lock);
          return lock;
        },
      },
    };
  }

  // The pairing API of the PC asked (docs/dev/signaling.md).
  async fetch(to, { method, headers, body }) {
    const { origin, pathname: path } = new URL(to, HOME);
    const request = { origin, path, method, token: headers.Authorization ?? null, body: body ? JSON.parse(body) : null };
    this.requests.push(request);
    const pc = this.pcs[origin];
    if (!pc) throw new TypeError('Failed to fetch');
    const [status, data] = reply(pc, request);
    return { status, json: async () => data };
  }

  $(id) {
    const element = this.document.getElementById(id);
    if (!element) throw new Error(`no #${id} in index.html`);
    return element;
  }

  text(id) {
    return this.$(id).textContent;
  }

  has(className) {
    return this.document.body.classList.contains(className);
  }

  saved(key) {
    return JSON.parse(this.storage.get(key) ?? 'null');
  }

  settle() {
    return this.clock.advance(0);
  }

  async click(id) {
    this.$(id).click();
    await this.settle();
  }

  // Picks a menu's option, or ticks a box.
  async choose(id, value) {
    const element = this.$(id);
    if (typeof value === 'boolean') element.checked = value;
    else element.value = value;
    element.fire('change');
    await this.settle();
  }

  async type(id, value) {
    this.$(id).value = value;
    this.$(id).fire('input');
    await this.settle();
  }

  // Ctrl+Alt+Shift+<code>, pressed in this window or the second monitor's.
  async hotkey(code, window = this.window) {
    window.fire('keydown', { code, key: '', ctrlKey: true, altKey: true, shiftKey: true });
    await this.settle();
  }

  // The newest connection.
  get sockets() { return FakeSocket.all; }
  get socket() { return FakeSocket.all.at(-1); }
  get peer() { return FakePeer.all.at(-1); }

  // Control messages of a type sent on the newest connection, and the last of them.
  sent(type) {
    return this.peer.channels.control.messages.filter((m) => m.type === type);
  }

  last(type) {
    return this.sent(type).at(-1);
  }

  // Keys, buttons and text sent since the last call.
  takeInput() {
    return this.peer.channels.input.sent.splice(0).map(decode);
  }

  // The host says something on the control channel.
  async host(msg) {
    this.peer.channels.control.receive(msg);
    await this.settle();
  }

  // The host answers the socket and the connection comes up, short of a picture.
  async accept() {
    const { socket } = this;
    socket.accept();
    await this.settle();
    const pc = this.pcs[new URL(socket.url.replace(/^ws/, 'http')).origin];
    socket.receive({ type: 'welcome', ice_servers: [], host_id: pc?.hostId, features: pc?.features });
    socket.receive({ type: 'offer', sdp: offerSdp('video', 'audio', 'video') });
    await this.settle();
    const { peer } = this;
    for (const i of [0, 1, 2]) peer.deliver(i);
    for (const label of ['input', 'input-motion', 'file']) peer.channel(label).open();
    peer.setState('connected');
    peer.channel('control').open();
    await this.settle();
    // The host closes the socket once the page has moved to the control channel.
    socket.drop(1000);
  }

  async picture() {
    const video = this.$('video');
    Object.assign(video, { videoWidth: 1920, videoHeight: 1080, paused: false });
    video.fire('playing');
    await this.settle();
  }

  // Accepts, shows a picture and says what it streams, as every host does.
  async goLive(more = {}) {
    await this.accept();
    await this.picture();
    await this.host({ type: 'displays', displays: DISPLAYS, active: 0, second: null, ...more });
    await this.host({ type: 'displayChanged', id: 0, config: HOST_CONFIG, autoCodec: true });
  }
}

function reply(pc, { path, body }) {
  const paired = () => {
    pc.paired = true;
    return [200, body.want_token ? { token: 'token-1' } : {}];
  };
  switch (path) {
    case '/api/session': return pc.paired ? [200, { paired: true }] : [401, { paired: false }];
    case '/api/pair/start': return [200, { pairing_id: 'p1', expires_in: 60 }];
    case '/api/pair/confirm': return body.code === CODE ? paired() : [403, { error: 'bad_code', attempts_left: 2 }];
    case '/api/pair/link': return body.link === LINK ? paired() : [403, { error: 'pairing_closed' }];
    case '/api/unpair':
      pc.paired = false;
      return [200, { paired: false }];
    default: return [404, {}];
  }
}

let opened = 0;
// Opens the page at `url` and lets it finish starting. `stored` is what localStorage holds already.
export async function openPage({ url = `${HOME}/`, pcs = { [HOME]: { paired: true } }, stored = {}, touch = false } = {}) {
  const page = new Page({ pcs, touch });
  page.install(url, stored);
  await import(`../../js/main.js${opened ? `?${opened}` : ''}`);
  opened++;
  await page.settle();
  return page;
}
