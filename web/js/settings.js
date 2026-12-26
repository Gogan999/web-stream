// Stream settings chosen in the browser: codec, bitrate, resolution, frame rate, encoder quality
// and keyframe handling, turned into the host's VideoConfig.

// Priority is what the user picks; the host's encoder preset is its `quality` field.
export const PRIORITIES = Object.freeze(['smooth', 'balanced', 'sharp', 'source']);
export const PRIORITY_QUALITY = Object.freeze({ smooth: 'speed', balanced: 'balanced', sharp: 'clarity', source: 'source' });
export const QUALITY_PRIORITY = Object.freeze({ speed: 'smooth', balanced: 'balanced', clarity: 'sharp', source: 'source' });

// What choosing Source sets besides the preset: host-native pixels, no automatic shrinking, and a
// bitrate with room for it.
export const SOURCE_PRESET = Object.freeze({ resolution: 'native', fps: 60, minScale: 100, bitrate: 'auto' });
// Video codecs the host encodes, as VideoConfig names them, with the browser's MIME type for each.
export const CODECS = Object.freeze({ h264: 'video/H264', h265: 'video/H265', av1: 'video/AV1' });
// The most the host asks of its encoder, where that is below BITRATES_KBPS: the limit of the level
// HEVC and AV1 are sent at (`max_kbps` in crates/capture/src/caps.rs).
export const CODEC_MAX_KBPS = Object.freeze({ h265: 40000, av1: 40000 });
export const MOUSE_MODES = Object.freeze(['relative', 'absolute']);
export const BITRATES_KBPS = Object.freeze([5000, 10000, 15000, 20000, 30000, 50000, 80000, 120000, 150000]);
export const FRAME_RATES = Object.freeze([30, 60, 90, 120, 144]);
// How many ordinary frames' worth of bits a keyframe may use: sharper keyframes, longer to send.
export const KEYFRAME_SCALES = Object.freeze([1, 2, 3, 4]);
// 'screen' fits this screen, 'native' is the host display's own size; the rest are fixed heights in
// the display's shape.
export const RESOLUTIONS = Object.freeze(['screen', 'native', '2160', '1440', '1080', '720']);
export const MENU_RESOLUTIONS = Object.freeze(['screen', 'native', '1440', '1080', '720']);

// Auto resolution: the smallest share of the chosen width and height the host may drop to when the
// bitrate is too low for it.
export const MIN_SCALES = Object.freeze([0, 50, 75, 100]);

// Game audio: Opus kb/s and frame length in ms; 'host' keeps the host's own setting.
export const AUDIO_KBPS = Object.freeze(['host', '96', '128', '192', '256', '320', '510']);
export const AUDIO_FRAMES = Object.freeze(['host', '10', '20']);
// Trackpad only: how far the pointer moves, in the PC's pixels for each px of the finger's.
export const PAD_SPEEDS = Object.freeze([1, 1.5, 2, 3, 4]);
// How much the stats overlay shows; see stats.js.
export const STATS_LEVELS = Object.freeze(['essential', 'detailed', 'debug']);

// codec null: Auto, the host picks from what this browser decodes (else streams its own codec).
// beforeSource: what SOURCE_PRESET replaced, while the priority is Source.
export const DEFAULTS = Object.freeze({
  codec: null, mouseMode: 'relative',
  bitrate: 'auto', resolution: 'screen', fps: 60, priority: 'balanced', keyframeScale: 2, recoverDrops: true, minScale: 0,
  matchHost: false, mic: false, autoconnect: true,
  audioKbps: 'host', audioFrame: 'host', statsLevel: 'essential', padSpeed: 2,
  beforeSource: null,
});

const STORAGE_KEY = 'ws-stream-settings';
const even = (v) => Math.max(2, Math.floor(v / 2) * 2);

// Changes the priority. Source brings its preset; leaving it puts back what the preset replaced, or
// "Shrink picture if slow" would stay at Never without anyone having chosen that.
export function choosePriority(settings, priority) {
  if (priority === settings.priority) return;
  if (priority === 'source') {
    settings.beforeSource = Object.fromEntries(Object.keys(SOURCE_PRESET).map((k) => [k, settings[k]]));
    Object.assign(settings, SOURCE_PRESET);
  } else if (settings.priority === 'source') {
    Object.assign(settings, settings.beforeSource);
    settings.beforeSource = null;
  }
  settings.priority = priority;
}

// A setting changed by hand stays as it is when Source is left.
export function chosenByHand(settings, key) {
  if (!settings.beforeSource) return;
  const { [key]: _, ...rest } = settings.beforeSource;
  settings.beforeSource = rest;
}

// Bitrate for "Auto": 20 Mb/s at 1080p60, growing a little slower than the pixel rate.
export function autoKbps(width, height, fps) {
  const ratio = (width * height * fps) / (1920 * 1080 * 60);
  const kbps = 20000 * Math.pow(ratio, 0.9);
  return Math.round(Math.min(150000, Math.max(5000, kbps)) / 500) * 500;
}

// Largest even size with the display's shape that fits in the box, never above the display's own
// size.
export function fitToDisplay(boxW, boxH, dispW, dispH) {
  if (!(dispW > 0 && dispH > 0)) return { width: even(boxW), height: even(boxH) };
  const scale = Math.min(boxW / dispW, boxH / dispH, 1);
  return { width: even(dispW * scale), height: even(dispH * scale) };
}

// The stream size for a resolution setting.
export function streamSize(resolution, screen, display, rotate = false) {
  const dw = display?.width ?? 1920;
  const dh = display?.height ?? 1080;
  if (resolution === 'native') return { width: even(dw), height: even(dh) };
  if (resolution === 'screen') {
    const turn = rotate && (screen.width >= screen.height) !== (dw >= dh);
    return turn ? fitToDisplay(screen.height, screen.width, dw, dh) : fitToDisplay(screen.width, screen.height, dw, dh);
  }
  // A fixed height keeps the display's shape: 1080p on a 3440x1440 display is 2580x1080.
  const scale = Math.min(Number(resolution) / dh, 1);
  return { width: even(dw * scale), height: even(dh * scale) };
}

// The VideoConfig to ask the host for.
export function videoConfig(settings, { screen, display, codec = 'h264', rotate = false }) {
  settings = sanitize(settings);
  codec = settings.codec ?? codec;
  const { width, height } = streamSize(settings.resolution, screen, display, rotate);
  const fps = Number(settings.fps) || DEFAULTS.fps;
  const bitrateKbps = settings.bitrate === 'auto' ? autoKbps(width, height, fps) : Number(settings.bitrate);
  const quality = PRIORITY_QUALITY[settings.priority] ?? PRIORITY_QUALITY[DEFAULTS.priority];
  return {
    codec, width, height, fps, bitrateKbps, quality,
    keyframeScale: settings.keyframeScale, recoverDrops: settings.recoverDrops, minScalePercent: settings.minScale,
  };
}

// The setAudioConfig message for the audio settings; null fields keep the host's own.
export function audioConfig(settings) {
  const s = sanitize(settings);
  return {
    type: 'setAudioConfig',
    bitrateKbps: s.audioKbps === 'host' ? null : Number(s.audioKbps),
    frameMs: s.audioFrame === 'host' ? null : Number(s.audioFrame),
  };
}

// A host that predates a field leaves it out: it runs that field's default.
const HOST_DEFAULTS = { quality: 'balanced', keyframeScale: 2, recoverDrops: true, minScalePercent: 0 };

export function sameConfig(a, b) {
  return !!a && !!b && ['codec', 'width', 'height', 'fps', 'bitrateKbps', 'quality', 'keyframeScale', 'recoverDrops', 'minScalePercent']
    .every((k) => (a[k] ?? HOST_DEFAULTS[k]) === (b[k] ?? HOST_DEFAULTS[k]));
}

// The codecs this browser can decode, of CODECS; all of them if it can't say.
export function decodableCodecs(receiver = globalThis.RTCRtpReceiver) {
  const caps = receiver?.getCapabilities?.('video')?.codecs;
  const all = Object.keys(CODECS);
  if (!caps) return all;
  const mimes = new Set(caps.map((c) => c.mimeType.toLowerCase()));
  return all.filter((c) => mimes.has(CODECS[c].toLowerCase()));
}

// This screen in device pixels.
export function screenPixels(win = globalThis) {
  const dpr = win.devicePixelRatio || 1;
  return { width: Math.round(win.screen.width * dpr), height: Math.round(win.screen.height * dpr) };
}

// The settings Source replaced that are still to be put back, each checked as the setting itself is.
function sanitizeBeforeSource(saved) {
  if (!saved || typeof saved !== 'object') return null;
  const checked = sanitize({ ...saved, priority: DEFAULTS.priority });
  return Object.fromEntries(Object.keys(SOURCE_PRESET).filter((k) => Object.hasOwn(saved, k)).map((k) => [k, checked[k]]));
}

// Each stored field is checked and falls back to its default.
export function sanitize(saved) {
  const v = saved && typeof saved === 'object' ? saved : {};
  const kbps = Number(v.bitrate);
  let resolution = v.resolution;
  let minScale = v.minScale;
  let priority = v.priority;
  if (!PRIORITIES.includes(priority)) {
    // Settings saved before Priority existed: `quality` becomes the matching priority.
    const quality = v.quality === 'text' ? 'source' : v.quality;
    priority = QUALITY_PRIORITY[quality] ?? DEFAULTS.priority;
    if (quality === 'source') {
      resolution = 'native';
      minScale = 100;
    }
  }
  return {
    codec: Object.hasOwn(CODECS, v.codec) ? v.codec : DEFAULTS.codec,
    mouseMode: MOUSE_MODES.includes(v.mouseMode) ? v.mouseMode : DEFAULTS.mouseMode,
    bitrate: Number.isInteger(kbps) && kbps >= 500 && kbps <= 200000 ? String(kbps) : DEFAULTS.bitrate,
    resolution: RESOLUTIONS.includes(resolution) ? resolution : DEFAULTS.resolution,
    fps: FRAME_RATES.includes(Number(v.fps)) ? Number(v.fps) : DEFAULTS.fps,
    priority,
    keyframeScale: KEYFRAME_SCALES.includes(Number(v.keyframeScale)) ? Number(v.keyframeScale) : DEFAULTS.keyframeScale,
    recoverDrops: v.recoverDrops !== false,
    minScale: MIN_SCALES.includes(Number(minScale)) ? Number(minScale) : DEFAULTS.minScale,
    matchHost: v.matchHost === true,
    mic: v.mic === true,
    autoconnect: v.autoconnect !== false,
    audioKbps: AUDIO_KBPS.includes(v.audioKbps) ? v.audioKbps : DEFAULTS.audioKbps,
    audioFrame: AUDIO_FRAMES.includes(v.audioFrame) ? v.audioFrame : DEFAULTS.audioFrame,
    statsLevel: STATS_LEVELS.includes(v.statsLevel) ? v.statsLevel : DEFAULTS.statsLevel,
    padSpeed: PAD_SPEEDS.includes(Number(v.padSpeed)) ? Number(v.padSpeed) : DEFAULTS.padSpeed,
    beforeSource: priority === 'source' ? sanitizeBeforeSource(v.beforeSource) : null,
  };
}

const memory = new Map();
const pageOnly = {
  getItem: (key) => memory.get(key) ?? null,
  setItem: (key, value) => { memory.set(key, String(value)); },
  removeItem: (key) => { memory.delete(key); },
};

// With storage blocked, reading the `localStorage` property is itself what throws. What is saved
// then lasts for the page load.
export function pageStorage() {
  try {
    return globalThis.localStorage ?? pageOnly;
  } catch {
    return pageOnly;
  }
}

// Storage that is there can still throw when used.
export function load(storage = pageStorage()) {
  try {
    return sanitize(JSON.parse(storage?.getItem(STORAGE_KEY) ?? 'null'));
  } catch {
    return { ...DEFAULTS };
  }
}

export function save(settings, storage = pageStorage()) {
  try { storage?.setItem(STORAGE_KEY, JSON.stringify(settings)); } catch { }
}
