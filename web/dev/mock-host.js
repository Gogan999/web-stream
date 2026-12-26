// Stand-in for the real host agent.

import { decode } from '../js/protocol.js';

const DISPLAYS = [
  { id: 0, name: 'Mock 720p', x: 0, y: 0, width: 1280, height: 720, refreshMhz: 60000, primary: true, color: '#246' },
  { id: 1, name: 'Mock 1080p', x: 1280, y: 0, width: 1920, height: 1080, refreshMhz: 59940, primary: false, color: '#642' },
];

const canvas = document.getElementById('screen');
const ctx = canvas.getContext('2d');
const logEl = document.getElementById('log');
const log = (window.mockLog = []);
let active = DISPLAYS[0];
let frame = 0;

function write(entry) {
  log.push(entry);
  logEl.textContent = (JSON.stringify(entry) + '\n' + logEl.textContent).slice(0, 20000);
}

function draw() {
  frame++;
  ctx.fillStyle = active.color;
  ctx.fillRect(0, 0, canvas.width, canvas.height);
  ctx.fillStyle = '#fff';
  ctx.font = '48px monospace';
  ctx.fillText(`${active.name}  frame ${frame}`, 40, 80);
  ctx.fillText(new Date().toISOString().slice(11, 23), 40, 150);
  const x = (frame * 8) % canvas.width;
  ctx.fillRect(x, canvas.height - 100, 60, 60);
  requestAnimationFrame(draw);
}
requestAnimationFrame(draw);

function setDisplay(id) {
  const d = DISPLAYS.find((x) => x.id === id);
  if (!d) return;
  active = d;
  canvas.width = d.width;
  canvas.height = d.height;
}

const videoTrack = canvas.captureStream(60).getVideoTracks()[0];

// The second video track, like the real host's: always offered, with frames while a second monitor
// is chosen.
let second = null; // id of the display on the second track
const canvas2 = document.createElement('canvas');
const ctx2 = canvas2.getContext('2d');
canvas2.width = 640;
canvas2.height = 360;
const videoTrack2 = canvas2.captureStream(30).getVideoTracks()[0];
let frame2 = 0;
setInterval(() => {
  const d = DISPLAYS.find((x) => x.id === second);
  if (!d) return;
  if (canvas2.width !== d.width) { canvas2.width = d.width; canvas2.height = d.height; }
  frame2++;
  ctx2.fillStyle = d.color;
  ctx2.fillRect(0, 0, canvas2.width, canvas2.height);
  ctx2.fillStyle = '#fff';
  ctx2.font = '48px monospace';
  ctx2.fillText(`${d.name}  frame ${frame2}`, 40, 80);
}, 33);
const audioCtx = new AudioContext();
const osc = audioCtx.createOscillator();
const gain = audioCtx.createGain();
gain.gain.value = 0.02;
const dest = audioCtx.createMediaStreamDestination();
osc.connect(gain).connect(dest);
osc.start();
const audioTrack = dest.stream.getAudioTracks()[0];

const ws = new WebSocket(`${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/ws?role=host`);
let pc = null;
let handedOff = false;
// The client asked for neither picture nor sound (/ws?media=none). With `mockOldHost` set this one is
// from before that, and sends both.
let noMedia = false;
const send = (m) => ws.send(JSON.stringify(m));
ws.onopen = () => write({ ev: 'signaling-open' });

ws.onmessage = async (e) => {
  const msg = JSON.parse(e.data);
  switch (msg.type) {
    case 'dev-pairing-code':
      window.mockPairingCode = msg.code;
      write({ ev: 'pairing-code', code: msg.code });
      break;
    case 'dev-client-connected':
      noMedia = msg.media === 'none' && !window.mockOldHost;
      write({ ev: 'client-connected', media: msg.media });
      if (handedOff && window.__control?.readyState === 'open') window.__control.send(JSON.stringify({ type: 'bye', reason: 'replaced' }));
      handedOff = false;
      send({ type: 'welcome', ice_servers: [], host_id: msg.hostId, ...(window.mockOldHost ? {} : { features: ['no-media'] }) });
      await offer();
      break;
    case 'restart':
      write({ ev: 'restart' });
      await offer();
      break;
    case 'answer':
      write({ ev: 'answer' });
      await pc.setRemoteDescription({ type: 'answer', sdp: msg.sdp });
      break;
    case 'handoff':
      handedOff = true;
      write({ ev: 'handoff' });
      break;
    case 'candidate':
      if (pc) await pc.addIceCandidate({ candidate: msg.candidate, sdpMid: msg.sdpMid, sdpMLineIndex: msg.sdpMLineIndex }).catch(() => {});
      break;
    case 'dev-client-disconnected':
      if (handedOff) break;
      pc?.close();
      pc = null;
      break;
  }
};

// Mirrors the real host: host offers video sendonly + audio sendrecv and opens the channels.
async function offer() {
  pc?.close();
  pc = new RTCPeerConnection();
  pc.onconnectionstatechange = () => write({ ev: 'pc', state: pc.connectionState });
  // Without media the offer is the same, and its sections stay silent.
  pc.addTransceiver(noMedia ? 'video' : videoTrack, { direction: 'sendonly' });
  pc.addTransceiver(noMedia ? 'video' : videoTrack2, { direction: 'sendonly' });
  pc.addTransceiver(noMedia ? 'audio' : audioTrack, { direction: 'sendrecv' });
  window.__hostPc = pc;
  for (const s of pc.getSenders()) {
    if (s.track?.kind !== 'video') continue;
    const p = s.getParameters();
    p.degradationPreference = 'maintain-resolution';
    await s.setParameters(p).catch(() => {});
  }
  const channels = [
    pc.createDataChannel('control'),
    pc.createDataChannel('input'),
    pc.createDataChannel('input-motion', { ordered: false, maxRetransmits: 0 }),
    pc.createDataChannel('file'),
  ];
  for (const channel of channels) {
    channel.binaryType = 'arraybuffer';
    if (channel.label === 'control') window.__control = channel;
    if (channel.label === 'file') window.__file = channel;
    channel.onopen = () => {
      write({ ev: 'channel', label: channel.label, ordered: channel.ordered, maxRetransmits: channel.maxRetransmits });
      if (channel.label === 'control') channel.send(JSON.stringify({ type: 'capabilities', clipboard: !window.mockNoClipboard, sas: false, hostName: 'MOCK-PC', version: '0.0.0' }));
    };
    channel.onmessage = (m) => {
      if (channel.label === 'control') {
        const c = JSON.parse(m.data);
        write({ ev: 'control', ...c });
        // Like the real host: the stream keeps its configured size whatever the display.
        if (c.type === 'listDisplays') {
          sendDisplays(channel);
          sendConfig(channel);
        }
        if (c.type === 'selectDisplay') {
          setDisplay(c.id);
          sendConfig(channel);
        }
        if (c.type === 'selectSecondDisplay') {
          // Like the real host refusing the choice: an error and no secondDisplay.
          if (window.mockRefuseSecond && c.id != null) {
            channel.send(JSON.stringify({ type: 'error', message: 'the second monitor must be a different display' }));
            return;
          }
          second = c.id === active.id ? null : c.id;
          channel.send(JSON.stringify({ type: 'secondDisplay', id: second }));
          // Like the real host when the stream can't start: it has accepted the choice by then,
          // so an error and the choice taken back follow.
          if (window.mockNoSecond && second != null) {
            second = null;
            channel.send(JSON.stringify({ type: 'error', message: 'could not stream the second monitor: mock' }));
            channel.send(JSON.stringify({ type: 'secondDisplay', id: null }));
          }
        }
        if (c.type === 'setVideoConfig') {
          config = { ...config, ...c.config, codec: autoCodec ? config.codec : c.config.codec };
          sendConfig(channel);
        }
        // Like the real host with an encoder for every codec: Auto picks hardware, then smooth, then fewest bits.
        if (c.type === 'decoders') {
          const rank = (d) => (d.powerEfficient ? 4 : 0) + (d.smooth ? 2 : 0) + ['h264', 'h265', 'av1'].indexOf(d.codec) / 4;
          const best = c.auto ? [...c.decoders].sort((a, b) => rank(b) - rank(a))[0] : null;
          if (best) config = { ...config, codec: best.codec };
          autoCodec = !!best;
          sendConfig(channel);
        }
        if (c.type === 'setMicEnabled' && c.enabled && window.mockNoMic) {
          channel.send(JSON.stringify({ type: 'micUnavailable', message: 'the host has the mic turned off (--no-mic)' }));
        }
        if (c.type === 'setClipboard') {
          window.mockClipboard = c.text;
          channel.send(JSON.stringify({ type: 'clipboardSet', ok: true }));
        }
        if (c.type === 'requestFile') sendFile(c.id);
        if (c.type === 'uploadFile') receiving.set(c.id, { name: c.name, size: c.size, parts: [], received: 0 }), channel.send(JSON.stringify({ type: 'uploadAccepted', id: c.id }));
        if (c.type === 'setHostResolution') {
          channel.send(JSON.stringify({ type: 'error', message: "the host doesn't allow changing its resolution; start it with --allow-resolution-change" }));
        }
      } else {
        if (channel.label === 'file') { receive(m.data); return; }
        write({ ev: 'input', ch: channel.label, ...decode(m.data) });
      }
    };
  }
  await pc.setLocalDescription(await pc.createOffer());
  await new Promise((r) => {
    pc.addEventListener('icegatheringstatechange', () => pc.iceGatheringState === 'complete' && r());
    setTimeout(r, 500);
  });
  send({ type: 'offer', sdp: pc.localDescription.sdp });
}

window.mockMicPackets = async () => {
  let n = 0;
  for (const s of (await window.__hostPc?.getStats())?.values() ?? []) {
    if (s.type === 'inbound-rtp' && s.kind === 'audio') n += s.packetsReceived;
  }
  return n;
};

let config = { codec: 'h264', width: 1920, height: 1080, fps: 60, bitrateKbps: 20000, quality: 'balanced' };
let autoCodec = false;

function sendConfig(channel) {
  channel.send(JSON.stringify({ type: 'displayChanged', id: active.id, config, autoCodec }));
}

setInterval(() => {
  const ch = window.__control;
  if (ch?.readyState !== 'open' || noMedia) return;
  ch.send(JSON.stringify({
    type: 'videoStats', encoderKbps: config.bitrateKbps, maxKbps: config.bitrateKbps, bweKbps: config.bitrateKbps,
    fps: 60, sentKbps: config.bitrateKbps, encodeMs: 2, keyframeRequests: 0, loss: 0,
  }));
}, 1000);

function sendDisplays(channel) {
  channel.send(JSON.stringify({
    type: 'displays',
    displays: DISPLAYS.map(({ color, ...d }) => d),
    active: active.id,
    second,
  }));
}

// Shared files, like the real host's: offered by id, sent in 16 KiB chunks with an id and offset
// header when asked for.
const shared = new Map();
window.mockShareFile = (id, name, text) => {
  const data = new TextEncoder().encode(text);
  shared.set(id, data);
  window.__control.send(JSON.stringify({ type: 'fileOffer', id, name, size: data.byteLength }));
};

function sendFile(id) {
  const data = shared.get(id);
  if (!data) {
    window.__control.send(JSON.stringify({ type: 'fileFailed', id, message: 'that file is not shared' }));
    return;
  }
  for (let offset = 0; offset < data.byteLength; offset += 16384) {
    const part = data.subarray(offset, offset + 16384);
    const msg = new Uint8Array(16 + part.byteLength);
    const v = new DataView(msg.buffer);
    v.setBigUint64(0, BigInt(id));
    v.setBigUint64(8, BigInt(offset));
    msg.set(part, 16);
    window.__file.send(msg.buffer);
  }
}

// Files from the client, when a test turns uploads on: { name: text } once complete.
const receiving = new Map();
window.mockUploaded = {};
function receive(buf) {
  const v = new DataView(buf);
  const id = Number(v.getBigUint64(0));
  const offset = Number(v.getBigUint64(8));
  const up = receiving.get(id);
  if (!up || offset !== up.received) return;
  up.parts.push(new Uint8Array(buf, 16));
  up.received += buf.byteLength - 16;
  if (up.received === up.size) {
    receiving.delete(id);
    window.mockUploaded[up.name] = new TextDecoder().decode(new Uint8Array(up.parts.flatMap((p) => [...p])));
    window.__control.send(JSON.stringify({ type: 'uploadAck', id, received: up.size }));
    window.__control.send(JSON.stringify({ type: 'uploadSaved', id, name: up.name }));
  }
}
