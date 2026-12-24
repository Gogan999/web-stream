import test from 'node:test';
import assert from 'node:assert/strict';
import { ClientReporter, clientStats } from '../../js/telemetry.js';
import { assess } from '../../js/stats.js';

test('clientStats maps one interval to the message', () => {
  const m = clientStats({ fps: 59.4, decodeMs: 4.2, droppedDelta: 2, freezesDelta: 0 }, false);
  assert.deepEqual(m, { type: 'clientStats', fps: 59.4, decodeMs: 4.2, dropped: 2, freezes: 0, hidden: false });
});

test('clientStats leaves out figures that are not numbers', () => {
  const m = clientStats({ fps: null, decodeMs: NaN, droppedDelta: -3, freezesDelta: 1 }, true);
  assert.equal(m.fps, 0);
  assert.equal(m.decodeMs, null);
  assert.equal(m.dropped, 0);
  assert.equal(m.hidden, true);
});

test('clientStats sends sound as whole numbers in range, and only what is known', () => {
  const s = { fps: 60, decodeMs: 4, droppedDelta: 0, freezesDelta: 0 };
  const m = clientStats(s, false, { intervalMs: 1000.4, concealedMs: 12.5, events: -1, lost: 1e12, bufferMs: NaN, discarded: Infinity });
  assert.deepEqual(m.audio, { intervalMs: 1000, concealedMs: 13, events: 0, lost: 3_600_000 });
  assert.equal('audio' in clientStats(s, false, null), false);
});

test('the host hears about the main monitor, wherever the second one is listed', async () => {
  for (const secondFps of [0, 30]) {
    for (const mainFirst of [true, false]) {
      let seconds = 0;
      const video = (track, fps) => [track, { type: 'inbound-rtp', kind: 'video', trackIdentifier: track, framesDecoded: 100 + seconds * fps, framesDropped: 0 }];
      const pc = {
        getTransceivers: () => [['audio', 'sound'], ['video', 'main'], ['video', 'second']].map(([kind, id]) => ({ receiver: { track: { kind, id } } })),
        getStats: async () => {
          const both = [video('main', 60), video('second', secondFps)];
          return new Map(mainFirst ? both : both.reverse());
        },
      };
      const sent = [];
      const reporter = new ClientReporter({ getPc: () => pc, send: (m) => sent.push(m), isHidden: () => false });
      await reporter.tick();
      seconds = 1;
      await reporter.tick();
      assert.equal(sent.length, 1);
      // The two ticks are almost no time apart, so the rate says only whose frames were counted.
      const { framesDecoded } = reporter.prev.video;
      assert.equal(framesDecoded, 160, `main first: ${mainFirst}, second at ${secondFps}`);
      assert.ok(sent[0].fps > 0);
    }
  }
});

test('the host hears nothing rather than the second monitor\'s figures', async () => {
  const pc = {
    getTransceivers: () => [['main', '1'], ['second', '2']].map(([id, mid]) => ({ mid, receiver: { track: { kind: 'video', id } } })),
    getStats: async () => new Map([['v', { type: 'inbound-rtp', kind: 'video', id: 'v', mid: '2', framesDecoded: 100 }]]),
  };
  const sent = [];
  const reporter = new ClientReporter({ getPc: () => pc, send: (m) => sent.push(m), isHidden: () => false });
  await reporter.tick();
  await reporter.tick();
  assert.deepEqual(sent, []);
});

test('assess names the limiter and what was done', () => {
  const s = { width: 1920, height: 1080, droppedDelta: 0, freezesDelta: 0, pliDelta: 0 };
  const out = assess(s, null, null, { limiter: 'hostEncode', detail: 'host encode takes 40.0 ms', scalePercent: 75, relieving: true });
  const w = out.find((a) => a.key === 'limiter');
  assert.match(w.text, /Limited by the host encoder/);
  assert.match(w.text, /75%/);
  assert.equal(assess(s, null, null, { limiter: 'none' }).some((a) => a.key === 'limiter'), false);
});

test('the reduced-resolution warning names the real cause', () => {
  const s = { width: 960, height: 536, droppedDelta: 0, freezesDelta: 0, pliDelta: 0 };
  const cfg = { width: 2560, height: 1440 };
  const b = { limiter: 'none', detail: '', scalePercent: 37, relieving: true, relievingFor: 'clientDecode' };
  assert.match(assess(s, null, cfg, b).find((a) => a.key === 'resolution').text, /for this device \(decode\)/);
  assert.match(assess(s, null, cfg, null).find((a) => a.key === 'resolution').text, /for the network/);
  const text = assess(s, null, cfg, { ...b, limiter: 'clientDecode' }).find((a) => a.key === 'limiter').text;
  assert.match(text, /Limited by this device \(decode\)/);
});
