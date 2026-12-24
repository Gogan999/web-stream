import test from 'node:test';
import assert from 'node:assert/strict';
import { DiagLog, audioSample, diagEnabled, videoSample } from '../../js/diag.js';
import { replaceGlobals, useFakeClock } from '../lib/fake-clock.js';
import { FakeWindow } from '../lib/fake-dom.js';

const store = (v) => ({ getItem: () => v });

test('diag is on with ?diag or the stored flag', () => {
  assert.equal(diagEnabled(new URLSearchParams('diag'), store(null)), true);
  assert.equal(diagEnabled(new URLSearchParams('diag=0'), store('1')), false);
  assert.equal(diagEnabled(new URLSearchParams(''), store('1')), true);
  assert.equal(diagEnabled(new URLSearchParams(''), store(null)), false);
  assert.equal(diagEnabled(new URLSearchParams(''), { getItem: () => { throw new Error('blocked'); } }), false);
});

test('video samples keep only the counters, rounded', () => {
  const s = videoSample({ type: 'inbound-rtp', framesDecoded: 10, pliCount: 2, totalDecodeTime: 0.0123456, codecId: 'x' });
  assert.deepEqual(s, { framesDecoded: 10, pliCount: 2, totalDecodeTime: 0.0123 });
});

test('audio samples keep only the counters', () => {
  const s = audioSample({ type: 'inbound-rtp', concealmentEvents: 3, packetsLost: 0, audioLevel: 0.5 });
  assert.deepEqual(s, { concealmentEvents: 3, packetsLost: 0 });
});

test('held input is logged once at the start and then when it changes', () => {
  const log = new DiagLog();
  log.addHeldMotion();
  assert.equal(log.lines.length, 0, 'no input yet');
  let holds = 0;
  log.heldMotion = () => ({ mouse: { holds, heldMs: 0, maxMs: 0 } });
  log.addHeldMotion();
  log.addHeldMotion();
  holds = 1;
  log.addHeldMotion();
  log.stop();
  const held = log.lines.map((l) => l.split(' ').slice(2));
  assert.deepEqual(held.map(([kind]) => kind), ['input_held', 'input_held']);
  assert.deepEqual(held.map(([, json]) => JSON.parse(json).mouse.holds), [0, 1]);
});

// The log's lines as [kind, data], leaving out the times.
const entries = (log) => log.lines.map((line) => {
  const [, , kind, ...json] = line.split(' ');
  return [kind, JSON.parse(json.join(' '))];
});
const kinds = (log) => entries(log).map(([kind]) => kind);

const report = (...stats) => new Map(stats.map((s, i) => [`s${i}`, s]));
const inbound = (more) => ({ type: 'inbound-rtp', kind: 'video', ...more });

// A video whose frames a test presents one by one.
function fakeVideo() {
  return {
    cancelled: [],
    requestVideoFrameCallback(cb) {
      this.cb = cb;
      return 7;
    },
    cancelVideoFrameCallback(handle) {
      this.cancelled.push(handle);
    },
  };
}

test('samples the video, the sound and the route four times a second, and the decoder when it changes', async (t) => {
  const clock = useFakeClock(t);
  const log = new DiagLog();
  let decoder = 'D3D11';
  const pc = {
    getStats: async () => report(
      inbound({ framesDecoded: 30, decoderImplementation: decoder, powerEfficientDecoder: true }),
      { type: 'inbound-rtp', kind: 'audio', packetsLost: 3 },
      { type: 'candidate-pair', nominated: false, state: 'succeeded', currentRoundTripTime: 9 },
      { type: 'candidate-pair', nominated: true, state: 'succeeded', currentRoundTripTime: 0.01234, bytesReceived: 5 },
    ),
  };
  log.start(pc, {});
  await clock.advance(250);
  assert.deepEqual(entries(log).slice(1), [
    ['video', { framesDecoded: 30 }],
    ['decoder', { decoder: 'D3D11', powerEfficient: true }],
    ['audio', { packetsLost: 3 }],
    ['pair', { rttMs: 12.3, bytesReceived: 5 }],
  ]);
  assert.equal(kinds(log)[0], 'start');
  assert.match(log.lines[1], /^\d+ 250\.0 video /, 'wall clock, then page clock');
  await clock.advance(250);
  decoder = 'libvpx';
  await clock.advance(250);
  assert.deepEqual(kinds(log).slice(5), ['video', 'audio', 'pair', 'video', 'decoder', 'audio', 'pair']);
  log.stop();
  const { length } = log.lines;
  await clock.advance(1000);
  assert.equal(log.lines.length, length, 'stopped');
});

test('a connection that stops answering leaves a gap, not an error', async (t) => {
  const clock = useFakeClock(t);
  const log = new DiagLog();
  log.start({ getStats: async () => { throw new Error('closed'); } }, {});
  await clock.advance(1000);
  assert.deepEqual(kinds(log), ['start']);
});

test('frames shown more than 50 ms apart are logged with what was missed', (t) => {
  useFakeClock(t);
  const log = new DiagLog();
  const video = fakeVideo();
  log.start({}, video);
  video.cb(100, { presentedFrames: 1 });
  video.cb(116, { presentedFrames: 2 });
  assert.deepEqual(kinds(log), ['start']);
  video.cb(300, { presentedFrames: 5, rtpTimestamp: 90000, receiveTime: 280, expectedDisplayTime: 301.5 });
  // Safari gives neither time.
  video.cb(400, { presentedFrames: 6 });
  assert.deepEqual(entries(log).slice(1), [
    ['frame_gap', { gapMs: 184, framesBetween: 2, rtpTimestamp: 90000, recvToShowMs: 21.5 }],
    ['frame_gap', { gapMs: 100, framesBetween: 0, rtpTimestamp: null, recvToShowMs: null }],
  ]);
  log.stop();
  assert.deepEqual(video.cancelled, [7]);
  // The next connection's first frame is no gap from the last one's.
  log.start({}, video);
  video.cb(9000, { presentedFrames: 1 });
  assert.equal(kinds(log).at(-1), 'start');
});

test('the log stops growing at its limit by dropping the oldest lines', () => {
  const log = new DiagLog();
  log.lines = new Array(50000).fill('old');
  log.add('a', 1);
  log.add('b', 2);
  assert.equal(log.lines.length, 50000);
  assert.deepEqual(kinds({ lines: log.lines.slice(-2) }), ['a', 'b']);
});

test('saving downloads the lines and lets go of the file', async (t) => {
  const clock = useFakeClock(t);
  const { document } = new FakeWindow();
  t.after(replaceGlobals({ document }));
  let blob = null;
  t.mock.method(URL, 'createObjectURL', (b) => {
    blob = b;
    return 'blob:log';
  });
  const revoke = t.mock.method(URL, 'revokeObjectURL', () => {});
  const log = new DiagLog();
  log.lines = ['one', 'two'];
  log.save();
  assert.equal(document.downloads.length, 1);
  assert.equal(document.downloads[0].href, 'blob:log');
  assert.match(document.downloads[0].name, /^ws-diag-browser-\d+\.log$/);
  assert.equal(await blob.text(), 'one\ntwo\n');
  assert.equal(revoke.mock.callCount(), 0);
  await clock.advance(1000);
  assert.deepEqual(revoke.mock.calls[0].arguments, ['blob:log']);
});
