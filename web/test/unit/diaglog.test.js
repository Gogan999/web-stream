import test from 'node:test';
import assert from 'node:assert/strict';
import { captureBreaks, counterDelta, cursorLatency, cutWindow, encoderTarget, gpuTimes, hostCounters, num, parseFields, openingOf, parseLine, parseLog, parseStruct, restartIdrs, sizeSteps } from '../hardware/diaglog.mjs';

// A few seconds of a host's WS_DIAG log, in the formats crates/ writes. The window under test is
// [2000, 4000): the lines at 1000 and 4000 are outside it.
const LOG = [
  '1000 10.000 streaming display=2 config=VideoConfig { codec: H264, width: 1920, height: 1080, fps: 60 }',
  '1000 10.100 frame idx=0 idr=true intra=false repair=false why=start_or_handoff_drop repeat=false bytes=90000 held_ms=0.10 enc_ms=4.00 kbps=20000 out=sent',
  '1500 10.500 video_egress nacks=4 plis=1 firs=0 packets=100 bytes=100000 loss=None rtt_ms=Some(0)',
  '1500 10.501 transport_stats rtt_ms=Some(2) loss=Some(0.0) bwe=Some(9000000) bytes_tx=78 trouble=Trouble { browser_keyframe_requests: 5, late_frames: 5, lost_frames: 0, send_drops: 0, recovered: 0 }',
  '',
  'not a diag line',
  '2000 11.000 frame idx=60 idr=false intra=false repair=false why=- repeat=false bytes=17015 held_ms=0.29 enc_ms=3.65 kbps=4000 out=sent pre_ms=0.00',
  '2100 11.100 frame idx=61 idr=true intra=false repair=false why=requested repeat=false bytes=60000 held_ms=0.20 enc_ms=5.00 kbps=4000 out=sent',
  '2200 11.200 frame idx=62 idr=false intra=false repair=true why=- repeat=true bytes=900 held_ms=0.20 enc_ms=1.00 kbps=3000 out=full',
  '2300 11.300 send lane=0 idx=61 key=true repair=false bytes=60000 result=Sent since_enc_ms=0.07 batch=1 pacer_age_ms=12.50 pacer_bytes=0 pacer_pkts=0',
  '2400 11.400 late_drop lane=0 idx=63 backlog_ms=180.25',
  '2450 11.450 hold start backlog_ms=25.00',
  '2550 11.550 hold end caught_up after_ms=100.00 backlog_ms=10.00',
  '2600 11.600 keyframe_needed lane=0 cause=browser suppressed=false',
  '2600 11.601 browser_keyframe_request lane=0 kind=Pli',
  '2700 11.700 media_event keyframe_needed lane=0',
  '- - diag_dropped lines=3',
  '2800 11.800 capture_resize size=1440x808 in_place=true ms=3.10',
  '2810 11.810 frame idx=0 idr=true intra=false repair=false why=start_or_handoff_drop repeat=false bytes=50000 kbps=4000 out=sent',
  '3000 12.000 video_egress nacks=10 plis=2 firs=1 packets=300 bytes=300000 loss=Some(0.02) rtt_ms=Some(20)',
  '3000 12.001 transport_stats rtt_ms=Some(21) loss=Some(0.03) bwe=Some(4000000) bytes_tx=500 trouble=Trouble { browser_keyframe_requests: 1, late_frames: 1, lost_frames: 0, send_drops: 0, recovered: 2 }',
  '3500 12.500 transport_stats rtt_ms=Some(22) loss=None bwe=Some(3000000) bytes_tx=600 trouble=Trouble { browser_keyframe_requests: 0, late_frames: 0, lost_frames: 1, send_drops: 0, recovered: 0 }',
  '4000 13.000 video_egress nacks=50 plis=9 firs=9 packets=900 bytes=900000 loss=None rtt_ms=None',
  '4000 13.001 late_drop lane=0 idx=99 backlog_ms=200.00',
].join('\r\n');

test('parses a line: time, kind, key=value fields, bare words, Some/None', () => {
  const e = parseLine('2300 11.300 send lane=0 idx=61 key=true result=Sent pacer_age_ms=12.50');
  assert.equal(e.wall, 2300);
  assert.equal(e.mono, 11.3);
  assert.equal(e.kind, 'send');
  assert.equal(e.f.idx, '61');
  assert.equal(e.f.result, 'Sent');
  assert.equal(e.f._, undefined);

  assert.equal(parseLine('2450 11.450 hold start backlog_ms=25.00').f._, 'start');
  assert.equal(parseLine(''), null);
  assert.equal(parseLine('garbage here'), null);
  assert.equal(parseLine('- - diag_dropped lines=3').wall, null);

  // A Some(...) value is kept whole; a struct's inner "key: value" pairs are not fields.
  const f = parseFields('rtt_ms=Some(2) loss=None bwe=Some(9000000) trouble=Trouble { late_frames: 5 } kind=Pli');
  assert.equal(f.rtt_ms, 'Some(2)');
  assert.equal(f.trouble, 'Trouble');
  assert.equal(f.late_frames, undefined);
  assert.equal(f.kind, 'Pli');
  assert.equal(num(f.rtt_ms), 2);
  assert.equal(num(f.loss), null);
  assert.equal(num('Some(0.02)'), 0.02);
  assert.equal(num('-'), null);
  assert.equal(num(undefined), null);
  assert.deepEqual(parseStruct('trouble=Trouble { browser_keyframe_requests: 1, late_frames: 2 }', 'Trouble'), { browser_keyframe_requests: 1, late_frames: 2 });
  assert.equal(parseStruct('no struct', 'Trouble'), null);
});

test('reads a log with CRLF, skips foreign lines, and gives diag_dropped the previous time', () => {
  const entries = parseLog(LOG);
  assert.equal(entries.length, 22);
  const dropped = entries.find((e) => e.kind === 'diag_dropped');
  assert.equal(dropped.wall, 2700);
  assert.equal(dropped.f.lines, '3');
});

test('cuts the window: from inclusive, to exclusive', () => {
  const w = cutWindow(parseLog(LOG), 2000, 4000);
  assert.equal(w[0].wall, 2000);
  assert.ok(w.every((e) => e.wall >= 2000 && e.wall < 4000));
  assert.equal(w.length, 16);
});

test('a cumulative counter grows from its last value before the window', () => {
  const entries = parseLog(LOG);
  assert.equal(counterDelta(entries, 2000, 4000, 'video_egress', 'nacks'), 6); // 4 -> 10; the 50 at 4000 is outside
  assert.equal(counterDelta(entries, 2000, 4000, 'video_egress', 'plis'), 1);
  // From the last value before the window (4 at 1500) to the last inside it (50 at 4000).
  assert.equal(counterDelta(entries, 2500, 4001, 'video_egress', 'nacks'), 46);
  // Starting inside the window: counted from its first value there.
  assert.equal(counterDelta(parseLog('5 0 video_egress nacks=7\n6 0 video_egress nacks=9'), 0, 10, 'video_egress', 'nacks'), 2);
  // A restart (a lower value) counts from 0 instead of going negative.
  const restart = parseLog('1 0 video_egress nacks=10\n2 0 video_egress nacks=3\n3 0 video_egress nacks=5');
  assert.equal(counterDelta(restart, 0, 10, 'video_egress', 'nacks'), 5);
  assert.equal(counterDelta(entries, 2000, 4000, 'nothing', 'nacks'), null);
});

test('an IDR after a stream start counts as a restart only when the start is in front of it', () => {
  const entries = parseLog(LOG);
  // The stream's first IDR at 1000 follows its streaming line; outside [2000, 4000) it is not counted.
  assert.equal(restartIdrs(entries, 0, 2000), 1);
  assert.equal(restartIdrs(entries, 0, 4000), 2);
});

test('host counters for the window', () => {
  const c = hostCounters(parseLog(LOG), 2000, 4000);
  assert.equal(c.frames.total, 4);
  assert.equal(c.frames.encoded, 3);
  assert.equal(c.frames.outFull, 1);
  assert.equal(c.frames.repeats, 1);
  assert.equal(c.frames.idr, 2);
  assert.deepEqual(c.frames.idrByWhy, { requested: 1, start_or_handoff_drop: 1 });
  // The IDR right after the resize starts the new size; the requested one is the recovery.
  assert.equal(c.frames.idrRestart, 1);
  assert.equal(c.frames.idrRecovery, 1);
  assert.equal(c.frames.repair, 1);
  assert.equal(c.frames.kbpsP50, 4000);
  assert.equal(c.lateDrops, 1);
  assert.deepEqual(c.holds, { starts: 1, ends: 1, endedBy: { caught_up: 1 }, ms: 100, maxMs: 100 });
  assert.deepEqual(c.keyframeNeeded, { browser: 1 });
  assert.deepEqual(c.browserKeyframeRequests, { Pli: 1 });
  assert.deepEqual(c.mediaEvents, { keyframe_needed: 1 });
  assert.equal(c.diagDropped, 3);
  // Trouble is reset at every report: the window's count is the sum of the reports inside it.
  assert.deepEqual(c.trouble, { browser_keyframe_requests: 1, late_frames: 1, lost_frames: 1, send_drops: 0, recovered: 2 });
  assert.deepEqual(c.egress, { nacks: 6, plis: 1, firs: 1, packets: 200, bytes: 200000 });
  assert.deepEqual(c.bweKbps, { n: 2, min: 3000, p50: 3000 });
  assert.equal(c.rttMs.p50, 21);
  assert.equal(c.pacerAgeMs.p99, 12.5);
  assert.deepEqual(c.sendResults, { Sent: 1 });
  assert.deepEqual(c.captureResizes, ['1440x808']);
  assert.equal(c.dxgiLost, 0);
  assert.equal(c.captureErrors, 0);
});

test('pacer age: the opening from the connection, apart from the window', () => {
  const send = (t, age) => `${t} 1.000 send lane=0 idx=1 result=Sent pacer_age_ms=${age}`;
  const log = [
    send(900, '999.00'), // a connection before this one
    '1000 1.000 keyframe_needed lane=0 cause=connected suppressed=false',
    send(1500, '40.00'),
    '2000 1.000 keyframe_needed lane=0 cause=browser suppressed=false',
    send(15999, '60.00'),
    send(16000, '500.00'), // 15 s in, and before the window: in neither
    send(20000, '3.00'),
    '21000 1.000 keyframe_needed lane=0 cause=connected suppressed=false', // a reconnect inside the window
    send(22000, '7.00'),
  ].join('\n');
  const entries = parseLog(log);
  const c = hostCounters(entries, 20000, 30000);
  assert.deepEqual(c.pacerAgeOpeningMs, { seconds: 15, p50: 40, p95: 60, p99: 60, max: 60 });
  assert.deepEqual(c.pacerAgeMs, { p50: 3, p95: 7, p99: 7, max: 7 });
  // A window that starts sooner ends the opening, and a log with no connection has none.
  assert.deepEqual(openingOf(entries, 5000), [1000, 5000]);
  assert.equal(hostCounters(parseLog(LOG), 2000, 4000).pacerAgeOpeningMs, null);
});

test('size steps: directions, reversals and flaps, in the window and against the step before it', () => {
  const start = '0 0.0 streaming display=2 config=VideoConfig { codec: H264, width: 1920, height: 1080, fps: 60 }';
  const at = (s, size) => `${s * 1000} 0.0 streaming resized=${size}`;
  const steps = (lines, from = 0, to = 1e9) => sizeSteps(parseLog(lines.join('\n')), from, to);
  const counts = ({ down, up, reversals, flaps }) => [down, up, reversals, flaps];

  // Down with the link and back up with it: one reversal, no flap.
  const recovery = steps([start, at(20, '960x536'), at(60, '1440x808'), at(75, '1920x1080')]);
  assert.deepEqual(counts(recovery), [1, 2, 1, 0]);
  assert.deepEqual(recovery.steps[0], { t: 20000, from: 1080, to: 536 });
  // Down, up and down again inside 60 s: the size didn't hold.
  assert.deepEqual(counts(steps([start, at(20, '1440x808'), at(40, '1920x1080'), at(50, '1440x808')])), [2, 1, 2, 1]);
  // Each turn within 60 s of the one before, but the three spread over more: reversals only.
  assert.deepEqual(counts(steps([start, at(20, '1440x808'), at(60, '1920x1080'), at(100, '1440x808')])), [2, 1, 2, 0]);
  // Slower than 60 s: neither.
  assert.deepEqual(counts(steps([start, at(20, '1440x808'), at(81, '1920x1080')])), [1, 1, 0, 0]);
  // A step before the window isn't counted, but the first one in it is judged against it.
  assert.deepEqual(counts(steps([start, at(20, '1440x808'), at(40, '1920x1080')], 30000)), [0, 1, 1, 0]);
  // A new stream at the same size, and the second monitor's stream, are not steps.
  assert.deepEqual(counts(steps([start, start.replace(/^0/, '5'), '9 0.0 streaming second display=1 config=VideoConfig { width: 1280, height: 720 }'])), [0, 0, 0, 0]);
  // hostCounters carries them.
  assert.equal(hostCounters(parseLog([start, at(20, '960x536')].join('\n')), 0, 30000).sizeSteps.down, 1);
});

// soak.mjs marks a run invalid when capture broke in its window, so these two must be counted
// inside it only. dxgi_lost has no fields: crates/capture writes it with an empty message.
test('capture breaks are counted inside the window only', () => {
  const log = [
    '1000 1.000 dxgi_lost ',
    '2000 2.000 dxgi_lost ',
    '2500 2.500 dxgi_lost',
    '3000 3.000 capture_error rebuilding error=encoder lost the device',
    '4000 4.000 capture_error rebuilding error=again',
  ].join('\n');
  const c = hostCounters(parseLog(log), 2000, 4000);
  assert.equal(c.dxgiLost, 2);
  assert.equal(c.captureErrors, 1);
});

test('a capture outage without a dxgi_lost or capture_error line: from a resize, or begun before the window', () => {
  const breaks = (lines) => captureBreaks(parseLog(lines.join('\n')), 2000, 4000);
  const none = { inResize: 0, recoveries: [] };
  // A resize whose duplication didn't open again, and one put off because the GPU was gone.
  const lost = breaks([
    '2100 1.000 capture_resize size=1440x808 in_place=true ms=3.10',
    '2101 1.001 capture_resize dup_failed=DXGI: access denied',
    '3750 2.650 capture_recovered why=lost ms=1650.00 reopen_ms=1640.00 tries=9',
  ]);
  assert.deepEqual(lost, { inResize: 1, recoveries: [{ why: 'lost', ms: 1650 }] });
  assert.equal(breaks(['2100 1.000 capture_resize size=1440x808 in_place=false later=true']).inResize, 1);
  // Resizes that worked, in place or with a new encoder.
  assert.deepEqual(breaks(['2100 1.000 capture_resize size=1440x808 in_place=true ms=3.10', '2200 1.100 capture_resize size=960x536 in_place=false ms=2.00']), none);
  // Out from before the window into it, and from inside it to past its end.
  const recovered = (at, ms) => `${at} 1.000 capture_recovered why=fault ms=${ms} reopen_ms=1.00 tries=1`;
  assert.equal(breaks([recovered(2500, '900.00')]).recoveries.length, 1);
  assert.equal(breaks([recovered(4500, '900.00')]).recoveries.length, 1);
  // Over before the window, and begun after it.
  assert.deepEqual(breaks(['1000 0.100 capture_resize dup_failed=x', recovered(1999, '900.00'), recovered(4500, '400.00')]), none);
  assert.deepEqual(hostCounters(parseLog(LOG), 2000, 4000).captureBreaks, none);
});

test('present to acquire and the cursor send, without images that carry no time or old readings', () => {
  const c = hostCounters(parseLog([
    '1000 1.000 dxgi gap_ms=6.40 acc=1 convert_ms=0.15 present_ms=90.00', // before the window
    '2000 2.000 dxgi gap_ms=6.40 acc=1 convert_ms=0.15 present_ms=0.40',
    '2010 2.010 dxgi gap_ms=6.40 acc=1 convert_ms=0.15 present_ms=5.20',
    '2020 2.020 dxgi gap_ms=6.40 acc=1 convert_ms=0.15 present_ms=-1.00',
    '2030 2.030 dxgi gap_ms=6.40 acc=1 convert_ms=0.15', // a log from before the field
    '2040 2.040 cursor_send x=1 y=2 why=poll since_poll_ms=0.12',
    '2050 2.050 cursor_send x=1 y=2 why=target since_poll_ms=812.00',
  ].join('\n')), 2000, 3000);
  assert.deepEqual(c.presentToAcquireMs, { n: 2, p50: 0.4, p95: 5.2, p99: 5.2, max: 5.2 });
  assert.deepEqual(c.cursorSendMs, { n: 1, p50: 0.12, p95: 0.12, p99: 0.12, max: 0.12 });
  assert.equal(c.gpu.n, 0);
  assert.equal(c.gpu.workMs.p50, null);
});

test('GPU passes: the work, and the queue against the quickest start nearby', () => {
  const frame = (t, idx, submitUs) => `${t} 1.000 frame idx=${idx} repeat=false held_ms=0.20 pre_ms=0.00 slot_ms=0.10 submit_ms=0.30 event_ms=5.00 bits_ms=0.40 submit_at_us=${submitUs} completed_at_us=${submitUs + 5000}`;
  const gpu = (t, idx, cpuUs, gpuUs) => `${t} 1.000 gpu_time idx=${idx} work_us=700.0 wait_us=50.0 copy_us=100.0 blt_us=500.0 slot_us=100.0 slot_gpu_us=${gpuUs}.0 slot_cpu_us=${cpuUs}`;
  const entries = parseLog([
    frame(2000, 10, 900000), // another pipeline's frame 10
    frame(2100, 10, 1000200),
    gpu(2110, 10, 1000000, 71000000), // starts 70 s apart on the two clocks: the quickest
    frame(2200, 20, 1100200),
    gpu(2210, 20, 1100000, 71102500), // 2.5 ms more
    gpu(2310, 30, 1200000, 71200000), // its frame line was lost
    '2320 1.000 gpu_time idx=40 disjoint=true',
    '2330 1.000 gpu_time unavailable=CreateQuery timestamp: no',
  ].join('\n'));
  const g = gpuTimes(entries, 2000, 3000);
  assert.deepEqual([g.n, g.unmatched, g.disjoint], [3, 1, 1]);
  assert.equal(g.workMs.p50, 0.7);
  assert.equal(g.waitMs.p50, 0.05);
  assert.deepEqual(g.totalMs, { n: 2, p50: 6, p95: 6, p99: 6, max: 6 });
  assert.equal(g.notWorkMs.p50, 5.3);
  assert.deepEqual([g.queueMs.p50, g.queueMs.max], [0, 2.5]);
  // The completion event is 5.2 ms after the hand-over: 0.1 of slot copy, and 2.5 of queue once.
  assert.deepEqual([g.encodeMs.p50, g.encodeMs.max], [2.6, 5.1]);
  // A sample of another GPU, whose clock is far off, is not measured against these.
  const other = gpuTimes(entries.concat(parseLog(gpu(2400, 50, 1300000, 5000000))), 2000, 3000);
  assert.equal(other.queueMs.max, 2.5);
  // Clocks 50 ppm apart, either way: a sample a second, and only the sixth waits (2 ms).
  for (const ppm of [50, -50]) {
    const lines = Array.from({ length: 11 }, (_, i) => gpu(2000 + i, i, i * 1e6, 70e6 + i * (1e6 + ppm) + (i === 5 ? 2000 : 0)));
    const { queueMs } = gpuTimes(parseLog(lines.join('\n')), 2000, 3000);
    assert.deepEqual([queueMs.n, queueMs.p50, queueMs.max], [11, 0, 2]);
  }
});

// With in_slot=true the stamps are from the convert, and the frame can be held for long after it.
test('GPU passes: a picture drawn into the slot and held before the encoder', () => {
  const frame = (t, idx, heldMs, submitUs, eventMs) => `${t} 1.000 frame idx=${idx} repeat=false held_ms=${heldMs} pre_ms=0.00 slot_ms=0.10 submit_ms=0.30 event_ms=${eventMs} bits_ms=0.40 submit_at_us=${submitUs} completed_at_us=${submitUs + eventMs * 1000}`;
  const gpu = (t, idx, cpuUs, gpuUs) => `${t} 1.000 gpu_time idx=${idx} work_us=500.0 wait_us=0.0 copy_us=0.0 blt_us=500.0 slot_us=0.0 slot_gpu_us=${gpuUs}.0 slot_cpu_us=${cpuUs} in_slot=true`;
  const g = gpuTimes(parseLog([
    frame(2060, 10, 60, 1060200, 5), // captured 0.2 ms before the convert, held 60 ms
    gpu(2070, 10, 1000000, 71000500), // the Blt starts at once and takes 0.5 ms
    frame(2100, 20, 0.2, 1100400, 12), // not held
    gpu(2120, 20, 1100000, 71104500), // the Blt starts 4 ms late, so the encoder waits for it
    frame(2205, 30, 0.2, 1205000, 1), // another pipeline's frame 30, captured after the convert
    frame(2212, 30, 12, 1212200, 5),
    gpu(2220, 30, 1200000, 71200500),
  ].join('\n')), 2000, 3000);
  assert.deepEqual([g.n, g.unmatched], [3, 0]);
  assert.deepEqual([g.totalMs.p50, g.totalMs.max], [17.8, 65.8]);
  assert.deepEqual([g.queueMs.p50, g.queueMs.max], [0, 4]);
  // From going into the encoder (submit_ms and event_ms), or from the end of the late Blt: at
  // 1104.5 ms, and the frame is done at 1112.4.
  assert.deepEqual([g.encodeMs.n, g.encodeMs.p50, g.encodeMs.max], [3, 5.3, 7.9]);

  // Between frames that were copied into the slot, its own Blt is not a wait.
  const copied = (t, idx, cpuUs) => gpu(t, idx, cpuUs, cpuUs + 70e6).replace('true', 'false');
  const mixed = gpuTimes(parseLog([copied(2000, 1, 1000000), gpu(2010, 2, 1100000, 71100500), copied(2020, 3, 1200000)].join('\n')), 2000, 3000);
  assert.deepEqual([mixed.queueMs.n, mixed.queueMs.max], [3, 0]);
});

test('cursor latency: a drawn position against the last send of it', () => {
  const host = parseLog([
    '2000 1.000 cursor_send x=5 y=6 why=poll since_poll_ms=0.50',
    '2500 1.000 cursor_send x=7 y=8 why=poll since_poll_ms=0.10',
    '2600 1.000 cursor_send x=5 y=6 why=poll since_poll_ms=0.20', // back at the first place
    '2700 1.000 cursor_send x=9 y=9 why=target since_poll_ms=700.00',
  ].join('\n'));
  const browser = parseLog([
    '2012 100.0 cursor_draw {"x":5,"y":6,"recvToDrawMs":4}',
    '2609 700.0 cursor_draw {"x":5,"y":6,"recvToDrawMs":6}',
    '2710 800.0 cursor_draw {"x":9,"y":9,"recvToDrawMs":6}', // an old reading, sent again
    '2720 800.0 cursor_draw {"x":1,"y":1,"recvToDrawMs":6}', // never sent
    '2730 800.0 cursor_draw {"x":1,"y"',
    '4000 900.0 cursor_draw {"x":5,"y":6,"recvToDrawMs":4}', // outside
  ].join('\n'));
  const c = cursorLatency(host, browser, 2000, 3000);
  assert.deepEqual([c.n, c.unmatched], [2, 2]);
  assert.deepEqual([c.totalMs.p50, c.totalMs.max], [9.2, 12.5]);
  assert.deepEqual([c.hostMs.p50, c.networkMs.p50, c.drawMs.p50], [0.2, 3, 4]);
});

const target = (t, from, kbps) => `${t} 1.0 encoder_bitrate kbps=${kbps} from=${from} bwe=Some(1)`;

test('the encoder\'s target: its mean, its lows, and how each fall ended', () => {
  const log = parseLog([
    target(1000, 20000, 10000), // held when the window begins
    target(4000, 10000, 2000),
    '4500 1.0 transport_stats rtt_ms=Some(60) loss=Some(0.0) bwe=Some(1066452)',
    target(5000, 2000, 800),
    '5500 1.0 transport_stats rtt_ms=Some(98) loss=Some(0.01) bwe=Some(700000)',
    target(6000, 800, 600),
    target(7000, 600, 1200),
    target(8000, 1200, 900), // the same fall: it was never back
    '8100 1.0 bwe_restart est=900000',
    '8200 1.0 bwe_restart_result ok=true',
    target(8500, 900, 9000),
    target(11000, 9000, 700),
    target(12000, 700, 20000), // outside
  ].join('\n'));
  const r = encoderTarget(log, 2000, 12000);
  assert.equal(r.meanKbps, Math.round((10000 * 2 + 2000 + 800 + 600 + 1200 + 900 * 0.5 + 9000 * 2.5 + 700) / 10));
  assert.equal(r.minKbps, 600);
  assert.deepEqual([r.lowSeconds, r.lowSpells, r.longestLowSeconds, r.restarts], [3.5, 3, 2, 1]);
  assert.equal(r.starved, undefined);
  assert.deepEqual(r.falls, [
    { t: 5000, fromKbps: 10000, backSeconds: 3.5, bweKbps: 700, rttMs: 98, loss: 0.01 },
    { t: 11000, fromKbps: 10000, backSeconds: null, bweKbps: null, rttMs: null, loss: null },
  ]);
  assert.equal(encoderTarget(parseLog(''), 0, 1000), null);
});

test('a low target counts only while more is wanted, and a spell goes on through a pause', () => {
  const frame = (t, bytes) => `${t} 1.0 frame idx=1 bytes=${bytes} kbps=500 out=sent`;
  const log = parseLog([
    target(1000, 20000, 500),
    frame(3500, 50000), frame(5500, 99999), frame(6500, 75000),
    target(8000, 500, 5000),
    target(9000, 5000, 700),
  ].join('\n'));
  // Moving until 4000, still until 6000, moving again, and from 9500 on a link that carries no more.
  const wanted = [[2000, 1000], [4000, 0], [6000, 1000], [9500, 600]].map(([t, lowKbps]) => ({ t, lowKbps, quarterKbps: lowKbps && 5000 }));
  const { lowSeconds, longestLowSeconds, starved } = encoderTarget(log, 2000, 12000, wanted);
  assert.deepEqual([lowSeconds, longestLowSeconds], [9, 6]);
  assert.deepEqual(starved, {
    wantedSeconds: 8, seconds: 4.5, spells: 2, longestSeconds: 4, quarterSeconds: 7,
    // 1 Mb of the 2.35 it was allowed; what it made in the pause does not count.
    usedShare: 0.43,
  });

  // Up again in the pause: the spell is over, whatever follows.
  const dip = parseLog([target(1000, 20000, 500), target(4500, 500, 3000), target(5000, 3000, 500)].join('\n'));
  assert.deepEqual([encoderTarget(dip, 2000, 12000, wanted).starved.spells, encoderTarget(dip, 2000, 12000, wanted).starved.longestSeconds], [2, 6]);
  // No picture that moves: nothing counts, and there is no share.
  const still = encoderTarget(log, 2000, 12000, [{ t: 2000, lowKbps: 0 }]).starved;
  assert.deepEqual([still.wantedSeconds, still.seconds, still.longestSeconds, still.usedShare], [0, 0, 0, null]);
});
