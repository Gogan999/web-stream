import test from 'node:test';
import assert from 'node:assert/strict';
import { SOURCE_PRESET, PRIORITIES, PRIORITY_QUALITY, QUALITY_PRIORITY, autoKbps, fitToDisplay, streamSize, videoConfig, sameConfig, audioConfig, load, save, pageStorage, sanitize, decodableCodecs, choosePriority, chosenByHand, DEFAULTS } from '../../js/settings.js';

test('auto bitrate is 20 Mb/s at 1080p60 and grows with pixel rate', () => {
  assert.equal(autoKbps(1920, 1080, 60), 20000);
  assert.ok(autoKbps(2560, 1440, 60) > 30000 && autoKbps(2560, 1440, 60) < 40000);
  assert.ok(autoKbps(3840, 2160, 60) > 60000);
  assert.equal(autoKbps(320, 180, 30), 5000);
  assert.equal(autoKbps(7680, 4320, 240), 150000);
});

test('screen size is fitted to the display shape and never upscaled', () => {
  assert.deepEqual(fitToDisplay(2560, 1600, 2560, 1440), { width: 2560, height: 1440 });
  // Small screen, big display: scaled down to fit.
  assert.deepEqual(fitToDisplay(1366, 768, 3840, 2160), { width: 1364, height: 768 });
  // Big screen, small display: the display's own size.
  assert.deepEqual(fitToDisplay(3840, 2160, 1920, 1080), { width: 1920, height: 1080 });
});

test('stream size for each resolution setting', () => {
  const display = { width: 2560, height: 1440 };
  const screen = { width: 1920, height: 1200 };
  assert.deepEqual(streamSize('screen', screen, display), { width: 1920, height: 1080 });
  assert.deepEqual(streamSize('native', screen, display), { width: 2560, height: 1440 });
  assert.deepEqual(streamSize('1080', screen, display), { width: 1920, height: 1080 });
  assert.deepEqual(streamSize('2160', screen, display), { width: 2560, height: 1440 });
  assert.deepEqual(streamSize('1080', screen, { width: 3440, height: 1440 }), { width: 2580, height: 1080 });
  assert.deepEqual(streamSize('1440', screen, { width: 3440, height: 1440 }), { width: 3440, height: 1440 });
});

test('a phone held upright is fitted as it will be turned', () => {
  const display = { width: 1920, height: 1080 };
  assert.deepEqual(streamSize('screen', { width: 1080, height: 2400 }, display, true), { width: 1920, height: 1080 });
  assert.deepEqual(streamSize('screen', { width: 2400, height: 1080 }, display, true), { width: 1920, height: 1080 });
  assert.deepEqual(streamSize('screen', { width: 1920, height: 1080 }, { width: 1080, height: 1920 }, true), { width: 1080, height: 1920 });
  assert.deepEqual(streamSize('screen', { width: 1080, height: 1920 }, display), { width: 1080, height: 606 });
});

test('video config from settings', () => {
  const c = videoConfig({ ...DEFAULTS }, { screen: { width: 1920, height: 1080 }, display: { width: 1920, height: 1080 }, codec: 'av1' });
  assert.deepEqual(c, { codec: 'av1', width: 1920, height: 1080, fps: 60, bitrateKbps: 20000, quality: 'balanced', keyframeScale: 2, recoverDrops: true, minScalePercent: 0 });
  const fixed = videoConfig({ ...DEFAULTS, bitrate: '50000', priority: 'sharp', fps: '120' }, { screen: { width: 1920, height: 1080 }, display: null });
  assert.equal(fixed.bitrateKbps, 50000);
  assert.equal(fixed.fps, 120);
  assert.equal(fixed.quality, 'clarity');
  assert.ok(sameConfig(c, { ...c }));
  // A host that doesn't send quality or the keyframe fields is on their defaults.
  const { quality, keyframeScale, recoverDrops, minScalePercent, ...old } = c;
  assert.ok(sameConfig(c, old));
  assert.ok(!sameConfig(c, { ...c, fps: 30 }));
  assert.ok(!sameConfig(c, { ...c, keyframeScale: 4 }));
  assert.ok(!sameConfig({ ...c, recoverDrops: false }, old));
  assert.ok(!sameConfig({ ...c, minScalePercent: 100 }, old));
  const sharp = videoConfig({ ...DEFAULTS, keyframeScale: 4, recoverDrops: false }, { screen: { width: 1920, height: 1080 }, display: null });
  assert.equal(sharp.keyframeScale, 4);
  assert.equal(sharp.recoverDrops, false);
  assert.equal(videoConfig({ ...DEFAULTS, minScale: 100 }, { screen: { width: 1920, height: 1080 }, display: null }).minScalePercent, 100);
});

test('settings survive broken storage', () => {
  const broken = { getItem() { throw new Error('denied'); }, setItem() { throw new Error('denied'); } };
  assert.deepEqual(load(broken), { ...DEFAULTS });
  save({ ...DEFAULTS }, broken);
  const map = new Map();
  const mem = { getItem: (k) => map.get(k) ?? null, setItem: (k, v) => map.set(k, v) };
  save({ ...DEFAULTS, bitrate: '30000' }, mem);
  assert.equal(load(mem).bitrate, '30000');
  // Auto-tune picks off the list are kept.
  save({ ...DEFAULTS, bitrate: '42500' }, mem);
  assert.equal(load(mem).bitrate, '42500');
  save({ ...DEFAULTS, mic: true }, mem);
  assert.equal(load(mem).mic, true);
});

test('junk in storage falls back field by field', () => {
  const map = new Map([['ws-stream-settings', JSON.stringify({ bitrate: 'abc', resolution: 'foo', fps: 59.5, priority: 'max', quality: 'max', keyframeScale: 9, recoverDrops: 'no', minScale: 33, matchHost: 'yes', mic: 1 })]]);
  const mem = { getItem: (k) => map.get(k) ?? null, setItem: (k, v) => map.set(k, v) };
  assert.deepEqual(load(mem), { ...DEFAULTS });
  map.set('ws-stream-settings', JSON.stringify({ bitrate: '999999', fps: '120', priority: 'sharp' }));
  assert.deepEqual(load(mem), { ...DEFAULTS, fps: 120, priority: 'sharp' });
  map.set('ws-stream-settings', '[1,2]');
  assert.deepEqual(load(mem), { ...DEFAULTS });
  const c = videoConfig({ bitrate: 'abc', resolution: 'foo', fps: 59.5 }, { screen: { width: 1920, height: 1080 }, display: { width: 1920, height: 1080 } });
  assert.deepEqual([c.width, c.height, c.fps, c.bitrateKbps], [1920, 1080, 60, 20000]);
});

test('audio settings become setAudioConfig; host keeps its own by default', () => {
  assert.deepEqual(audioConfig({ ...DEFAULTS }), { type: 'setAudioConfig', bitrateKbps: null, frameMs: null });
  assert.deepEqual(audioConfig({ ...DEFAULTS, audioKbps: '256', audioFrame: '20' }), { type: 'setAudioConfig', bitrateKbps: 256, frameMs: 20 });
  // Junk falls back to the host's setting.
  assert.deepEqual(audioConfig({ audioKbps: '9999', audioFrame: '15' }), { type: 'setAudioConfig', bitrateKbps: null, frameMs: null });
});

test('the chosen codec replaces the host one; no choice keeps it', () => {
  const opts = { screen: { width: 1920, height: 1080 }, display: null, codec: 'h264' };
  assert.equal(videoConfig({ ...DEFAULTS }, opts).codec, 'h264');
  assert.equal(videoConfig({ ...DEFAULTS, codec: 'av1' }, opts).codec, 'av1');
  assert.equal(sanitize({ codec: 'vp9' }).codec, null);
  assert.equal(sanitize({ codec: 'h265' }).codec, 'h265');
});

test('mouse mode is remembered and checked', () => {
  assert.equal(sanitize({}).mouseMode, 'relative');
  assert.equal(sanitize({ mouseMode: 'absolute' }).mouseMode, 'absolute');
  assert.equal(sanitize({ mouseMode: 'other' }).mouseMode, 'relative');
});

test('the trackpad speed is one of those offered, twice the finger unless chosen', () => {
  assert.equal(sanitize({}).padSpeed, 2);
  for (const speed of [1, 1.5, 2, 3, 4]) assert.equal(sanitize({ padSpeed: speed }).padSpeed, speed);
  for (const speed of [0, 5, -1, null, 'fast', [], {}]) assert.equal(sanitize({ padSpeed: speed }).padSpeed, 2);
});

test('only codecs the browser decodes are offered', () => {
  const receiver = (mimes) => ({ getCapabilities: () => ({ codecs: mimes.map((mimeType) => ({ mimeType })) }) });
  assert.deepEqual(decodableCodecs(receiver(['video/VP8', 'video/H264', 'video/AV1'])), ['h264', 'av1']);
  assert.deepEqual(decodableCodecs(receiver(['video/h265', 'video/H264'])), ['h264', 'h265']);
  assert.deepEqual(decodableCodecs(undefined), ['h264', 'h265', 'av1']);
});

test('priority maps to the host encoder preset', () => {
  assert.deepEqual(PRIORITIES, ['smooth', 'balanced', 'sharp', 'source']);
  const opts = { screen: { width: 1920, height: 1080 }, display: null };
  for (const [priority, quality] of [['smooth', 'speed'], ['balanced', 'balanced'], ['sharp', 'clarity'], ['source', 'source']]) {
    assert.equal(PRIORITY_QUALITY[priority], quality);
    assert.equal(videoConfig({ ...DEFAULTS, priority }, opts).quality, quality);
  }
  assert.equal(sanitize({ priority: 'loud' }).priority, 'balanced');
});

test('settings saved before Priority are migrated', () => {
  // Quality names become the matching priority; the saved bitrate and others are kept.
  for (const [quality, priority] of [['speed', 'smooth'], ['balanced', 'balanced'], ['clarity', 'sharp']]) {
    const m = sanitize({ quality, bitrate: '42500', fps: 90, resolution: '1080', minScale: 75 });
    assert.deepEqual([m.priority, m.bitrate, m.fps, m.resolution, m.minScale], [priority, '42500', 90, '1080', 75]);
    assert.equal(m.quality, undefined);
  }
  // Source: stays Source, host-native pixels, automatic shrinking off.
  for (const quality of ['source', 'text']) {
    const m = sanitize({ quality, resolution: '720', minScale: 50, bitrate: 'auto' });
    assert.deepEqual([m.priority, m.resolution, m.minScale], ['source', 'native', 100]);
    const cfg = videoConfig(m, { screen: { width: 1280, height: 720 }, display: { width: 2560, height: 1440 } });
    assert.deepEqual([cfg.width, cfg.height, cfg.minScalePercent, cfg.quality], [2560, 1440, 100, 'source']);
  }
  assert.equal(sanitize({ resolution: '2160', bitrate: '80000' }).resolution, '2160');
  assert.equal(sanitize({ resolution: '2160', bitrate: '80000' }).bitrate, '80000');
  // Migrating twice changes nothing, and a stored priority beats a leftover quality.
  const once = sanitize({ quality: 'source' });
  assert.deepEqual(sanitize(once), once);
  assert.equal(sanitize({ priority: 'smooth', quality: 'source' }).priority, 'smooth');
  assert.equal(sanitize({ priority: 'smooth', quality: 'source' }).resolution, 'screen');
  assert.equal(QUALITY_PRIORITY.source, 'source');
});

test('the Source priority bundle asks for host-native pixels at up to 60 fps with automatic shrinking off', () => {
  const settings = { ...DEFAULTS, priority: 'source', ...SOURCE_PRESET };
  const cfg = videoConfig(settings, { screen: { width: 1280, height: 720 }, display: { width: 2560, height: 1440 } });
  assert.equal(cfg.quality, 'source');
  assert.deepEqual([cfg.width, cfg.height, cfg.fps, cfg.minScalePercent], [2560, 1440, 60, 100]);
});

test('leaving Source puts back what it replaced, except what was changed by hand', () => {
  const before = { ...DEFAULTS, resolution: '1080', fps: 120, minScale: 50, bitrate: '30000' };
  const s = { ...before };
  const map = new Map();
  const mem = { getItem: (k) => map.get(k) ?? null, setItem: (k, v) => map.set(k, v) };
  choosePriority(s, 'source');
  assert.deepEqual([s.priority, s.resolution, s.fps, s.minScale, s.bitrate], ['source', 'native', 60, 100, 'auto']);
  choosePriority(s, 'source');
  // The page may be loaded again in between.
  save(s, mem);
  const later = load(mem);
  assert.deepEqual(later, s);
  choosePriority(later, 'sharp');
  assert.deepEqual(later, { ...before, priority: 'sharp' });

  // Changed by hand while Source was on, even to the very value Source had set.
  s.fps = 90;
  chosenByHand(s, 'fps');
  chosenByHand(s, 'minScale');
  choosePriority(s, 'balanced');
  assert.deepEqual(s, { ...before, fps: 90, minScale: 100 });

  // Source from before this was remembered: nothing to put back, nothing changed.
  const old = sanitize({ priority: 'source', ...SOURCE_PRESET });
  assert.equal(old.beforeSource, null);
  chosenByHand(old, 'fps');
  choosePriority(old, 'smooth');
  assert.deepEqual([old.priority, old.resolution, old.minScale], ['smooth', 'native', 100]);

  // Checked like the settings themselves, and gone with Source.
  assert.deepEqual(sanitize({ priority: 'source', beforeSource: { fps: 59, minScale: 75, codec: 'av1' } }).beforeSource, { fps: 60, minScale: 75 });
  assert.equal(sanitize({ priority: 'source', beforeSource: 'x' }).beforeSource, null);
  assert.equal(sanitize({ priority: 'sharp', beforeSource: { fps: 90 } }).beforeSource, null);
});

test('connect automatically is on unless it was turned off', () => {
  assert.equal(DEFAULTS.autoconnect, true);
  assert.equal(sanitize({}).autoconnect, true);
  assert.equal(sanitize({ autoconnect: 'no' }).autoconnect, true);
  assert.equal(sanitize({ autoconnect: false }).autoconnect, false);
});

test('with the storage property itself throwing, settings last for the page', (t) => {
  const before = Object.getOwnPropertyDescriptor(globalThis, 'localStorage');
  t.after(() => {
    if (before) Object.defineProperty(globalThis, 'localStorage', before);
    else delete globalThis.localStorage;
  });
  Object.defineProperty(globalThis, 'localStorage', { configurable: true, get() { throw new Error('SecurityError'); } });
  assert.deepEqual(load(), DEFAULTS);
  save({ ...DEFAULTS, fps: 30 });
  assert.equal(load().fps, 30);
  pageStorage().removeItem('ws-stream-settings');
  assert.deepEqual(load(), DEFAULTS);
});
