// First, for an index.html from before it had the guard.
import './guard.js';
import { Session, CHANNELS, endOnPageClose } from './session.js';
import { defaultSignalUrl } from './signaling.js';
import { InputCapture } from './input.js';
import { hidUsage } from './keymap.js';
import { CursorView } from './cursor.js';
import { openPopout } from './popout.js';
import { takeSnapshot, mainVideoReceiver, compute, assess, render, Alerts, FrameTimer } from './stats.js';
import * as pairing from './pairing.js';
import * as hosts from './hosts.js';
import * as settingsStore from './settings.js';
import { AutoTune, Cancelled } from './autotune.js';
import { SoftKeyboard } from './softkeys.js';
import { ClipboardSync } from './clipboard.js';
import * as P from './protocol.js';
import { Files, Uploads, formatSize } from './files.js';
import { applyCapabilities, parseCapabilities } from './capabilities.js';
import { DiagLog, diagEnabled } from './diag.js';
import { ZoomView } from './zoom.js';
import { StallWatchdog, POLL_MS, watchdogOptions } from './watchdog.js';
import { ClientReporter } from './telemetry.js';
import { detectDecoders } from './decoders.js';
import { stageView, phaseOf, UNSURE } from './connection.js';
import { GESTURES, PAD_GESTURES, SLOP_PX } from './touch.js';
import { BUTTON_PX, ENTRIES, LEAST_PX, barLook, buttonPlace, buttonRoom, disconnectSide, dragPlace, entryLook, helpPlace, linePlace, lineTime, listPlace, listSize, parkedPlace, placeAt } from './menu.js';
import { loadUi, saveUi } from './uistate.js';
import { MouseButtons, Taps, padBars } from './pad.js';

const $ = (id) => document.getElementById(id);
// First thing: the pairing link's secret leaves the address bar (and history) before anything else
// runs.
const pairingLink = pairing.takePairingLink();

const ui = {
  connect: $('connect'), connectBig: $('connect-big'), stageHost: $('stage-host'), announce: $('announce'),
  stageConnect: $('stage-connect'), stageTitle: $('stage-title'), stageDetail: $('stage-detail'), stageRaw: $('stage-raw'), pcs: $('pcs'), status: $('status'), display: $('display'), displayQuick: $('display-quick'),
  mouseMode: $('mouse-mode'), mouseToggle: $('mouse-toggle'), mouseLabel: $('mouse-label'), micToggle: $('mic-toggle'), sas: $('sas'),
  priority: $('priority'), autotuneKeep: $('autotune-keep'), resetSettings: $('reset-settings'), version: $('version'),
  fullscreen: $('fullscreen'), statsToggle: $('stats-toggle'), statsLevel: $('stats-level'), stage: $('stage'), video: $('video'), stats: $('stats'),
  cursor: $('cursor'), video2: $('video2'), cursor2: $('cursor2'), display2: $('display2'), popout: $('popout'),
  unpair: $('unpair'), updateHost: $('update-host'), pair: $('pair'), deviceName: $('device-name'), pairStart: $('pair-start'),
  pairCode: $('pair-code'), pairConfirm: $('pair-confirm'), pairMsg: $('pair-msg'),
  resolution: $('resolution'), codec: $('codec'), bitrate: $('bitrate'), fps: $('fps'),
  keyframeScale: $('keyframe-scale'), recoverDrops: $('recover-drops'), minScale: $('min-scale'),
  matchHost: $('match-host'), autoconnect: $('autoconnect'), autotune: $('autotune'), autotuneNote: $('autotune-note'), mic: $('mic'),
  audioKbps: $('audio-kbps'), audioFrame: $('audio-frame'),
  moreToggle: $('more-toggle'), more: $('more'), moreClose: $('more-close'), filesClose: $('files-close'), kbdToggle: $('kbd-toggle'), keysToggle: $('keys-toggle'), keys: $('keys'),
  kbdInput: $('kbd-input'), touchFullscreen: $('touch-fullscreen'), view: $('view'), zoomReset: $('zoom-reset'), zoomPan: $('zoom-pan'),
  filesToggle: $('files-toggle'), files: $('files'), fileList: $('file-list'), fromHost: $('from-host'),
  toHost: $('to-host'), uploadPick: $('upload-pick'), uploadInput: $('upload-input'), uploadList: $('upload-list'),
  diagSave: $('diag-save'), clipboard: $('clipboard'), clipEnabled: $('clip-enabled'), touchPaste: $('touch-paste'),
  pcQuick: $('pc-quick'), pcList: $('pc-list'), pcAdd: $('pc-add'), pairOther: $('pair-other'),
  addPc: $('add-pc'), addAddress: $('add-address'), addDeviceName: $('add-device-name'), addStart: $('add-start'),
  addCode: $('add-code'), addConfirm: $('add-confirm'), addCancel: $('add-cancel'), addMsg: $('add-msg'),
  gestureList: $('gesture-list'), gestureHead: $('gesture-head'), gestureCard: $('gesture-card'), gestureTitle: $('gesture-title'), gestureRows: $('gesture-rows'), gestureOk: $('gesture-ok'),
  scrim: $('scrim'), touchSettings: $('touch-settings'), fsSettings: $('fs-settings'), bar: $('bar'), touchEsc: $('touch-esc'),
  menuButton: $('menu-button'), micDot: $('mic-dot'), waitDot: $('wait-dot'), menuHelp: $('menu-help'), menuSide: $('menu-side'), menu: $('menu'), menuHead: $('menu-head'), menuPc: $('menu-pc'), safeArea: $('safe-area'), messageLine: $('message-line'),
  pad: $('pad'), padHint: $('pad-hint'), padToggle: $('pad-toggle'), padConnect: $('pad-connect'), padSpeed: $('pad-speed'),
  addTrust: $('add-trust'), addTrustHost: $('add-trust-host'), addTrustCa: $('add-trust-ca'), addTrustOpen: $('add-trust-open'),
};

const params = new URLSearchParams(location.search);
// A phone or a tablet: it has no toolbar (style.css), and the toolbar's controls are in the menu
// button's list.
const coarse = matchMedia('(pointer: coarse)');
const signalUrl = defaultSignalUrl();
const diag = diagEnabled(params, settingsStore.pageStorage()) ? new DiagLog() : null;
// Told what the pointer overlays draw, when the diag log is on.
const onDrawn = diag && ((d) => diag.add('cursor_draw', d));
if (diag) {
  ui.diagSave.hidden = false;
  ui.diagSave.addEventListener('click', () => diag.save());
}

const zoom = new ZoomView({
  el: ui.view, stage: ui.stage,
  onChange: () => showEntries(),
});
const pageZoomed = () => document.body.classList.contains('page-zoomed');
// Safari pinch-zooms the page whatever touch-action says: not from the stream or its controls.
for (const ev of ['gesturestart', 'gesturechange', 'gestureend']) {
  document.addEventListener(ev, (e) => {
    if (!pageZoomed() && e.target.closest?.('#view, #menu-button, #menu-help, #menu, #keys, #pad, #gesture-card, #scrim')) e.preventDefault();
  }, { passive: false });
}
ui.zoomReset.addEventListener('click', () => zoom.reset());
ui.zoomPan.addEventListener('click', () => {
  zoom.panMode = !zoom.panMode;
  ui.zoomPan.setAttribute('aria-pressed', String(zoom.panMode));
});

let session = null;
// Counts the sessions dropped or replaced: work that waited on the host checks it is still wanted.
let attempt = 0;
// The page's first question to its own PC (askAtOpening): over once the user does something else.
const firstAsk = new AbortController();
// A brief drop usually mends itself, so the stage waits this long before saying anything.
const INTERRUPTION_GRACE_MS = 2000;
let interruptionTimer = 0;
let soundBlocked = false;
let userClosed = true;
let wakeLock = null;
let input = null;
let savedPcs = hosts.loadHosts();
let localPaired = null; // null until the host has answered
// The page's own PC did not answer: `localPaired` is then unknown, not false.
let localSilent = false;
let target = null;
let cursor = null;
let cursor2 = null;
let popout = null;
let statsTimer = 0;
const reporter = new ClientReporter({ getPc: () => session?.pc, send: (m) => session?.sendControl(m) });
let prevSnap = null;
const frameTimer = new FrameTimer(ui.video);
const alerts = new Alerts();

// Where the menu button was left, and which help was shown (uistate.js).
const uiState = loadUi();

// Stream settings and what the host reported.
const settings = settingsStore.load();
let host = null;
let lastSent = null;
let tuning = null; // running AutoTune
let tuned = null;
let tuneWindow = null;
let micTrack = null;
let remoteUpdate = false;

// A pairing form or Add a PC is up, in place of the stage.
const formUp = () => ['unpaired', 'adding'].some((c) => document.body.classList.contains(c));
// Whether the toolbar can be seen. Without it, messages show on a line over the picture. Phones have
// one with a form only, for its status.
const toolbarShown = () => !document.body.classList.contains('immersive') && (!coarse.matches || formUp());

// The connection's state: the toolbar's words when there is nothing newer to say. `echo`: the stage
// says it too, so a narrow screen drops it from the toolbar (style.css). `aside`: not about the PC on
// the stage.
let status = { text: ui.status.textContent, state: ui.status.dataset.state, echo: true, aside: false };
// The last message: { text, state, line, bar }, the last two being whether its time on the line and
// in the toolbar is still running. `state` colours it, null for the connection's own colour.
let message = null;
let lineTimer = 0;
let barTimer = 0;
const BAR_MS = 8000;
// What auto-tune is doing, until it is done.
let progress = '';
// The last of these words, which the stage repeats while it is up: a phone cuts them off in the
// toolbar, and the line would lie over the stage's own.
let notice = '';

// `aside`: the stage leaves it out.
function setStatus(text, state, echo = false, aside = false) {
  status = { text, state, echo, aside };
  // "Connected" can wait until a message has been read; trouble can't.
  if (message && state !== 'connected') message.bar = false;
  showWords();
  if (echo || aside) return;
  notice = text;
  showStage();
}

// Tells the user something that is not the connection's state. `aloud`: also to a screen reader,
// which hears what is on the line.
function say(text, { state = null, aloud = !toolbarShown() } = {}) {
  dropMessage();
  message = { text, state, line: true, bar: true };
  lineTimer = setTimeout(() => {
    message.line = false;
    // The same words said again later are news again.
    if (!toolbarShown() && ui.announce.textContent === text) ui.announce.textContent = '';
    showWords();
  }, lineTime(text));
  barTimer = setTimeout(() => {
    message.bar = false;
    showWords();
  }, BAR_MS);
  notice = text;
  showWords();
  showStage();
  if (aloud && ui.announce.textContent !== text) ui.announce.textContent = text;
}
function dropMessage() {
  clearTimeout(lineTimer);
  clearTimeout(barTimer);
  message = null;
}

// Not read out: it changes every few seconds. Only the first step takes the place of a message; the
// others come by themselves and leave it its time.
function showProgress(text) {
  if (!progress) dropMessage();
  progress = notice = text;
  showWords();
  showStage();
}

// Puts the newest words in the toolbar, and those that are not the connection's state on the line.
function showWords() {
  let words = status;
  if (ui.menuHead.contains(ui.status)) {
    // Beside the PC's name it is only about the connection to that one. Another PC that does not
    // answer is said to be so in the list of PCs.
    if (status.aside) words = { text: 'Not connected', state: 'idle' };
  } else if (message?.bar) {
    words = { text: message.text, state: message.state ?? status.state };
  } else if (progress && status.state === 'connected') {
    words = { text: progress, state: 'connecting' };
  }
  ui.status.textContent = words.text;
  ui.status.dataset.state = words.state;
  ui.status.toggleAttribute('data-echo', !!words.echo);
  // Settings and Files cover the stage's words.
  const staged = document.body.classList.contains('staged') && ![ui.more, ui.files].includes(openPanel());
  const line = toolbarShown() || staged ? '' : (message?.line ? message.text : progress);
  ui.messageLine.textContent = line;
  ui.messageLine.hidden = !line;
  ui.messageLine.classList.toggle('progress', !message?.line);
  placeLine();
}

// What the stage says (connection.js), by phase: idle, connecting, reconnecting, connected,
// checking, failed, unreachable or unpaired.
let connection = { phase: 'idle' };
let hasPicture = false;
let announced = '';
// A poor route, until it has been read out with the "Connected" it belongs to: right after it, or
// right before, it would replace that or be replaced.
let route = '';
// Another PC was chosen in the list, and the connection to it has yet to come up or fail.
let switching = false;
function setPhase(phase, code = null, raw = '') {
  // What was said before is about the old state, but a message keeps its time.
  if (phase !== connection.phase || code !== connection.code) notice = message?.line ? message.text : '';
  connection = { phase, code, raw };
  if (phase !== 'connecting') returning = false;
  showStage();
  if (!switching || ['connecting', 'checking'].includes(phase)) return;
  switching = false;
  // The list has stayed open to show how it goes. Now the way on is under it, on the stage.
  if (phase !== 'connected' && openPanel() === ui.menu) {
    // Chromium takes the focus from the menu of PCs, which is grey by now.
    const inList = document.activeElement === document.body || ui.menu.contains(document.activeElement);
    setMenuOpen(false);
    if (inList) focusBack(panelOpener);
  }
}
// The gesture card comes up with the first picture on a touch screen, once per device: it counts
// as seen as soon as it shows.
const GESTURES_SEEN_KEY = 'ws-gestures-seen';
let gesturesSeen = false;
// With storage blocked the card comes up once per page load.
try { gesturesSeen = settingsStore.pageStorage().getItem(GESTURES_SEEN_KEY) === '1'; } catch { }
let gestureCardUp = false;
function showGestureCard() {
  const live = connection.phase === 'connected' && hasPicture;
  if (live && !gesturesSeen && document.body.classList.contains('touch')) {
    gesturesSeen = gestureCardUp = true;
    try { settingsStore.pageStorage().setItem(GESTURES_SEEN_KEY, '1'); } catch { }
  }
  ui.gestureCard.hidden = !(live && gestureCardUp);
  showMenuHelp();
}
// Then a word on the menu button, also once per device. It stays until the button is used.
let menuHelpUp = false;
// A screen reader hears it after what comes with the picture: said at once it would replace that.
const HELP_SAY_MS = 1000;
function showMenuHelp() {
  const live = connection.phase === 'connected' && hasPicture && ui.gestureCard.hidden;
  if (live && !uiState.seen.button && isTouch()) {
    uiState.seen.button = menuHelpUp = true;
    saveUi(uiState);
    setTimeout(() => { if (menuHelpUp) ui.announce.textContent = ui.menuHelp.textContent; }, HELP_SAY_MS);
  }
  const shows = live && menuHelpUp;
  if (ui.menuHelp.hidden !== shows) return;
  ui.menuHelp.hidden = !shows;
  if (shows) placeMenu();
}
function menuButtonUsed() {
  menuHelpUp = false;
  // Someone who found it with the card still up needs no telling.
  if (connection.phase === 'connected' && hasPicture && !uiState.seen.button) {
    uiState.seen.button = true;
    saveUi(uiState);
  }
  showMenuHelp();
}
ui.menuHelp.addEventListener('click', menuButtonUsed);
ui.gestureOk.addEventListener('click', () => {
  gestureCardUp = false;
  showGestureCard();
});
// Says there is more where the card has to scroll.
function cueGestureCard() {
  const card = ui.gestureCard;
  card.classList.toggle('more', card.scrollHeight - card.scrollTop - card.clientHeight > 1);
}
ui.gestureCard.addEventListener('scroll', cueGestureCard);
new ResizeObserver(cueGestureCard).observe(ui.gestureCard);

const pcName = () => (connection.phase !== 'unpaired' && target?.name) || hosts.localName() || hosts.hostLabel(location.origin);
function showStage() {
  const view = stageView(connection, {
    picture: hasPicture, pad: padSession(), name: pcName(), remote: isRemote(target), several: targets().length > 1,
  });
  ui.stageConnect.hidden = !view;
  ui.menuPc.textContent = pcName();
  if (view) {
    ui.stageTitle.textContent = view.title;
    ui.stageDetail.textContent = view.detail;
    ui.stageDetail.hidden = !view.detail;
    // Without a toolbar nothing else shows what was said after a failure.
    const raw = toolbarShown() ? view.raw || notice : [view.raw, notice].filter(Boolean).join('\n');
    ui.stageRaw.textContent = raw;
    ui.stageRaw.hidden = !raw;
    ui.connectBig.textContent = view.action;
    ui.connectBig.dataset.act = view.act;
    // The view this PC was not last used in.
    ui.padConnect.hidden = !isTouch() || !target || !['connect', 'retry'].includes(view.act);
    if (target) ui.padConnect.textContent = hosts.usedAsPad(target.id) ? 'Show screen' : 'Use as trackpad';
    // No switching PCs from under a connection in progress.
    ui.pcs.hidden = ['connecting', 'interrupted', 'reconnecting', 'connected'].includes(connection.phase);
    const host = ui.stageHost.textContent;
    ui.stageHost.hidden = !host || (!ui.pcs.hidden && targets().some((t) => t.name === host));
  }
  // Narrow screens drop the toolbar's status while the stage says it, and the menu button is not
  // faint then (style.css).
  if (document.body.classList.contains('staged') !== !!view) {
    wakeMenuButton();
    document.body.classList.toggle('staged', !!view);
    showWords();
  }
  // Once per change of state: a PC's name arriving later is not one.
  const key = view ? `${connection.phase}:${connection.code}:${target?.id}` : 'live';
  // Nothing to say as the page opens.
  const opening = !announced && connection.phase === 'idle';
  const words = view ? view.announce : [`Connected to ${pcName()}`, route].filter(Boolean).join('. ');
  if (!opening && key !== announced && words !== undefined) {
    announced = key;
    ui.announce.textContent = words;
    if (!view) route = '';
  }
  showTouchKeys();
  showGestureCard();
  showPad();
  repark();
}
const retrying = () => connection.phase === 'interrupted' || connection.phase === 'reconnecting';
const hostThere = () => connection.phase === 'connected' || retrying();
// Trackpad only: this session has neither picture nor sound.
const padSession = () => session?.media === false;
// Its screen is there: not while the first connection is still coming up.
const padShown = () => padSession() && hostThere();
// What the PC offers, by its messages.
let sasOffered = false;
let filesOffered = false;
// The list's entries and the toolbar's controls for the state the page is in (menu.js).
function showEntries() {
  const open = openPanel() === ui.menu;
  const state = {
    session: document.body.classList.contains('connected'), live: hostThere(), retrying: retrying(), touch: isTouch(),
    pad: padSession(), zoomed: zoom.zoomed, clipboard: clip.usable, files: filesOffered, sas: sasOffered, pcs: targets().length > 1,
    displays: ui.display.options.length > 1, displayFixed: ui.display.disabled,
    // iPhones have none, and need none: the picture has the whole window.
    fullscreen: !!(document.fullscreenEnabled ?? document.webkitFullscreenEnabled) || document.body.classList.contains('immersive'),
  };
  for (const entry of ENTRIES) {
    const el = $(entry.id);
    Object.assign(el, ui.bar.contains(el) ? barLook(entry, state) : entryLook(entry, state, { open, hidden: el.hidden }));
  }
  ui.padToggle.textContent = state.pad ? 'Show screen' : 'Trackpad only';
  showDots();
}
// The ids of the files that Files has shown. A PC offers its files again after a reconnect, under
// the same random ids.
const seenFiles = new Set();
// What the menu button says of its list while that is closed. The microphone's dot means that this
// device is recording, whether or not the PC hears it: also while connecting and reconnecting.
function showDots() {
  const list = files.list();
  if (openPanel() === ui.files) for (const f of list) seenFiles.add(f.id);
  const mic = !!micTrack && !micTrack.muted && sessionLive();
  const file = list.some((f) => f.state === 'offered' && !seenFiles.has(f.id));
  const text = clip.pending != null;
  ui.micDot.hidden = !mic;
  ui.waitDot.hidden = !file && !text;
  ui.menuButton.setAttribute('aria-label', ['Menu', mic && 'microphone on', file && 'file waiting', text && 'copied text waiting'].filter(Boolean).join(', '));
}
// Each control there is once: where there is no toolbar its own are moved to the list, which keeps
// their handlers. Only as the page opens or gets another kind of pointer, so nothing moves in use.
const barControls = [...ui.bar.children];
const menuGroups = [...ui.menu.children];
function placeControls() {
  if (coarse.matches) for (const { id, group } of ENTRIES) menuGroups[group].append($(id));
  else ui.bar.append(...barControls);
  ui.menuHead.hidden = !coarse.matches;
  placeStatus();
}
// The status is all that a form leaves of the toolbar.
function placeStatus() {
  if (!coarse.matches) return;
  if (formUp()) ui.bar.append(ui.status);
  else ui.menuPc.after(ui.status);
}
// A form came or went, and with it a phone's toolbar.
function formChanged() {
  placeStatus();
  showStage();
  showWords();
}
// The keyboard and the extra keys type on the host, so they go when there is none.
function showTouchKeys() {
  showEntries();
  if (hostThere()) return;
  ui.kbdInput.blur();
  if (ui.keys.hidden) return;
  ui.keys.hidden = true;
  ui.keysToggle.setAttribute('aria-pressed', 'false');
  softKeys.releaseSticky();
}
for (const ev of ['playing', 'resize', 'emptied']) {
  ui.video.addEventListener(ev, () => {
    hasPicture = ui.video.videoWidth > 0 && !ui.video.paused;
    showStage();
  });
}

// Connected (or connecting): the toolbar button disconnects.
function showConnected(on) {
  // In the list it only ever disconnects: the stage has the button that connects.
  ui.connect.textContent = on || coarse.matches ? 'Disconnect' : 'Connect';
  document.body.classList.toggle('connected', on);
  showEntries();
}

// Hooks for the host's capabilities message (see capabilities.js).
function setSasVisible(visible) {
  sasOffered = visible;
  $('keys-sas').hidden = !visible;
  showEntries();
}
// Shown on the not-connected screen and in the title.
function setHostName(name) {
  ui.stageHost.textContent = name ?? '';
  document.title = name ? `${name} - web-stream` : 'web-stream';
  if (name && target) rememberName(target, name);
}
// The "page vX, host vY" line in Settings > Host.
function setHostVersion(version) {
  ui.version.textContent = version ? `Host version ${version}` : '';
  ui.version.hidden = !version;
}

// `pad`: as a trackpad only, or with the screen; left out, as that PC was last used. That is for touch
// screens alone, which have the way back.
async function connect(next = target, pad = null) {
  if (!next) {
    showAddPc();
    return;
  }
  teardown();
  userClosed = false;
  target = next;
  hosts.setLastHost(target.id);
  if (pad !== null) hosts.setUsedAsPad(target.id, pad);
  const media = !(pad ?? (isTouch() && hosts.usedAsPad(target.id)));
  renderPcs();
  const remote = isRemote(target);
  const current = session = new Session({
    signalUrl: remote ? hosts.signalUrlFor(target.origin) : signalUrl,
    token: remote ? target.token : null,
    video: ui.video, video2: ui.video2, media,
  });
  if (!media) {
    hasPicture = false;
    padTouched = false;
    // Locked for the picture's shape, in fullscreen.
    try { screen.orientation?.unlock?.(); } catch { }
  }
  let routeSaid = false;
  current.addEventListener('status', (e) => {
    const { text, state } = e.detail;
    // The route check can answer after its session has ended.
    if (current !== session || (current.closed && state !== 'failed')) return;
    setStatus(text, state, true);
    // Connected, but by a poor route: the stage goes with the picture, so only the toolbar says it.
    // Once, as a line that comes back after every short drop would be in the way.
    const poor = state === 'connected' && text !== 'Connected' && !routeSaid && !toolbarShown();
    if (poor) route = text;
    onSessionStatus(current, e.detail);
    if (!poor) return;
    routeSaid = true;
    // Still not read out over a live picture: it was connected before.
    const aloud = !!route && announced === 'live';
    if (aloud) route = '';
    say(text, { aloud });
  });
  session.addEventListener('welcome', (e) => rememberHostId(next.id, e.detail.hostId));
  session.addEventListener('muted', () => { soundBlocked = true; });
  session.addEventListener('control', (e) => onControl(e.detail));
  session.addEventListener('file-chunk', (e) => files.onChunk(e.detail));
  session.addEventListener('control-open', () => {
    keepAwake();
    files.clear();
    uploads.clear();
    if (diag && session.pc) diag.start(session.pc, ui.video, () => input?.heldMotion());
    session.sendControl({ type: 'listDisplays' });
    if (host) {
      host.decodersSent = null;
      reportDecoders();
    }
    if (media) reporter.start();
    sendCursorMode();
    session.sendControl({ type: 'setMicEnabled', enabled: settings.mic });
    session.sendControl(settingsStore.audioConfig(settings));
  });
  session.addEventListener('closed', () => {
    releaseWakeLock();
    // Nobody hears it any more. It stays on in the settings, for the next connection.
    setMic(false);
    reporter.stop();
    setRemoteUpdate(false);
    clip.reset();
    setSasVisible(false);
    showConnected(false);
    showDual(false);
    ui.display.disabled = true;
    syncQuickDisplay();
    tuning?.cancel();
    files.clear();
    uploads.clear();
    // A captured mouse could not press the stage's button.
    if (document.pointerLockElement) {
      releasingMouse = true;
      document.exitPointerLock();
    }
  });
  clearTuned();
  host = {
    displays: [], active: null, second: null, config: null, autoCodec: false, stats: null, matched: false, awaitingMatch: false,
    decoderKey: null, decoderList: null, decodersSent: null,
  };
  lastSent = null;
  input = new InputCapture({
    session, video: ui.video, video2: ui.video2, stage: ui.stage, onHotkey,
    keyTarget: ui.kbdInput, onKeySent: (usage, down) => softKeys.keySent(usage, down),
    onReleaseAll: () => {
      softKeys.forget();
      mouseButtons.forget();
      mediaTaps.forget();
    },
    pad: media ? null : {
      speed: () => settings.padSpeed,
      button: (b, down) => (down ? mouseButtons.press(b, 'gesture') : mouseButtons.release(b, 'gesture')),
      holds: () => mouseButtons.heldWithout('gesture'),
    },
    displaySize: () => host?.displays.find((d) => d.id === host.active) ?? null,
    displaySize2: () => displayById(host?.second),
    zoom: media ? zoom : null, onBeforePaste: () => clip.beforePaste(), pageZoomed,
    // An ended session takes no keys, which would otherwise be kept from the stage's button.
    // Focus in another window (the second monitor's) is not using the open panel.
    blocked: () => current.closed || (!!openPanel() && document.hasFocus()),
  });
  input.setMode(media ? ui.mouseMode.value : 'relative');
  input.start();
  if (media) {
    cursor = new CursorView({
      video: ui.video, overlay: ui.cursor, displaySize: () => host?.displays.find((d) => d.id === host.active) ?? null,
      onPlace: (x, y) => zoom.follow(x, y), onDrawn,
    });
    cursor.setMode(ui.mouseMode.value);
    makeCursor2(ui.video2, ui.cursor2);
  }
  showConnected(true);
  if (!ui.stats.hidden) startStats();
  if (settings.mic) setMic(true);
  try {
    await current.start();
  } catch (err) {
    // Disconnected, or connecting elsewhere, while the socket was opening.
    if (current !== session) return;
    current.fail(err.message, 'unreachable');
  }
}

function onSessionStatus(current, detail) {
  const { text, state, code } = detail;
  clearTimeout(interruptionTimer);
  if (code === 'interrupted') {
    interruptionTimer = setTimeout(() => showRetrying(phaseOf(detail)), INTERRUPTION_GRACE_MS);
    return;
  }
  if (code === 'reconnecting') {
    showRetrying(phaseOf(detail));
    return;
  }
  if (state === 'failed' && UNSURE.has(code)) {
    setPhase('checking');
    recheck(target, current, code, text);
    return;
  }
  // An error from the PC leaves the session open, but nothing hears the mic. One that comes over a
  // working connection changes nothing about it, and neither does this.
  if (state === 'failed' && !current.closed && current.pc?.connectionState !== 'connected') {
    setMic(false);
    micWaits = true;
  } else if (state === 'connected' && micWaits) {
    micWaits = false;
    if (settings.mic) setMic(true);
  }
  setPhase(phaseOf(detail), code, state === 'failed' ? text : '');
  if (code === 'bye:revoked') recheck(target, current, code, text);
}

// The message covers the stream and can take the release of a held button or key, so the host
// lets go of everything first.
function showRetrying(phase) {
  input?.releaseAll();
  setPhase(phase);
}

function disconnect() {
  teardown();
  setStatus('Not connected', 'idle', true);
  setPhase('idle');
}

// Drops the session and what hangs on it.
function teardown() {
  userClosed = true;
  attempt++;
  firstAsk.abort();
  notice = progress = route = '';
  dropMessage();
  gestureCardUp = false;
  clearTimeout(interruptionTimer);
  reporter.stop();
  diag?.stop();
  if (input) input.stop();
  if (session) session.close();
  showDual(false);
  cursor?.stop();
  cursor2?.stop();
  zoom.reset();
  micTrack?.stop();
  micTrack = null;
  micWaits = false;
  input = null;
  cursor = null;
  cursor2 = null;
  session = null;
  stopStats();
  tuning?.cancel();
  files.clear();
  uploads.clear();
  setRemoteUpdate(false);
  setSasVisible(false);
  host = null;
  clearTuned();
  ui.display.replaceChildren();
  syncQuickDisplay();
  showConnected(false);
}

// The host's messages about its picture, which a trackpad has no use for.
const PICTURE_NEWS = new Set(['displays', 'secondDisplay', 'displayChanged', 'videoStats', 'bottleneck']);

function onControl(msg) {
  if (padSession() && PICTURE_NEWS.has(msg.type)) return;
  // The pointer's shape goes to both videos; its position is told apart by where it falls.
  const pointer = [cursor?.onControl(msg), cursor2?.onControl(msg)];
  if (pointer.some(Boolean)) return;
  if (files.onControl(msg)) return;
  if (uploads.onControl(msg)) return;
  if (clip.onControl(msg)) return;
  if (msg.type === 'displays' && Array.isArray(msg.displays)) {
    ui.display.replaceChildren(...msg.displays.map((d, i) => {
      const o = document.createElement('option');
      o.value = String(d.id);
      const hz = d.refreshMhz ? '@' + Math.round(d.refreshMhz / 1000) : '';
      const mode = d.width && d.height ? ` ${d.width}x${d.height}${hz}` : '';
      o.textContent = `${i + 1}: ${d.name || d.id}${mode}${d.primary ? ' (primary)' : ''}`;
      return o;
    }));
    if (msg.active != null) ui.display.value = String(msg.active);
    ui.display.disabled = msg.displays.length < 2;
    syncQuickDisplay();
    fillSecond(msg.displays, msg.second ?? null);
    if (host) {
      // This says what the host shows now; a reply still owed may have been lost to a reconnect.
      host.secondAsked = false;
      host.displays = msg.displays;
      host.second = msg.second ?? null;
      showDual(host.second != null);
      if (msg.active != null) host.active = msg.active;
      host.awaitingMatch = false;
      applySettings();
    }
  } else if (msg.type === 'secondDisplay' && host) {
    host.secondAsked = false;
    host.second = msg.id ?? null;
    ui.display2.value = host.second == null ? 'off' : String(host.second);
    showDual(host.second != null);
    applySettings();
  } else if (msg.type === 'displayChanged' && msg.id != null) {
    ui.display.value = String(msg.id);
    syncQuickDisplay();
    if (host) {
      host.active = msg.id;
      if (msg.config) host.config = msg.config;
      host.autoCodec = msg.autoCodec === true;
      showCodec();
      applySettings();
    }
  } else if (msg.type === 'videoStats' && host) {
    host.stats = msg;
    diag?.add('host_stats', msg);
    if (tuneWindow) tuneWindow.push(msg);
  } else if (msg.type === 'bottleneck' && host) {
    host.bottleneck = msg;
    diag?.add('bottleneck', msg);
  } else if (msg.type === 'capabilities') {
    applyCapabilities(parseCapabilities(msg), { setSasVisible, setHostName, setHostVersion, setClipboardAvailable: (on) => clip.setAvailable(on) });
  } else if (msg.type === 'remoteUpdate') {
    setRemoteUpdate(msg.enabled === true);
  } else if (msg.type === 'updateStatus' && typeof msg.message === 'string') {
    say(`Host update: ${msg.message}`);
    setRemoteUpdate(true, msg.state === 'started');
  } else if (msg.type === 'micUnavailable') {
    say(`Host: ${msg.message}`);
    settings.mic = false;
    showMic();
    settingsStore.save(settings);
    setMic(false);
  } else if (msg.type === 'error' && typeof msg.message === 'string') {
    const text = `Host: ${msg.message}`;
    // The host's newest words replace a failure's.
    connection = { ...connection, raw: '' };
    // With the stage up this says why there is no picture.
    say(text, { aloud: !toolbarShown() || !ui.stageConnect.hidden });
    if (remoteUpdate) setRemoteUpdate(true);
    if (host) {
      // A refused second monitor gets an error and no secondDisplay reply.
      if (host.secondAsked) {
        host.secondAsked = false;
        host.second = null;
        ui.display2.value = 'off';
        showDual(false);
      }
      lastSent = null;
      if (host.awaitingMatch) {
        host.awaitingMatch = false;
        applySettings();
      }
    }
  }
}

// Asks the host for the stream the settings describe, once the host has said what it streams now.
function applySettings() {
  if (!session || !host) return;
  reportDecoders();
  if (!host.config || tuning) return;
  if (settings.matchHost && !host.matched) {
    host.matched = true;
    host.awaitingMatch = true;
    const { width, height } = settingsStore.screenPixels();
    session.sendControl({ type: 'setHostResolution', width, height });
  }
  if (host.awaitingMatch) return;
  sendConfig(currentConfig());
}

function currentConfig() {
  const display = host.displays.find((d) => d.id === host.active) ?? null;
  const config = settingsStore.videoConfig(settings, { screen: settingsStore.screenPixels(), display, codec: host.config.codec, rotate: isTouch() });
  return tuned ? { ...config, ...tuned } : config;
}

// The stream size and rate the settings ask for, to rate the browser's decoders at.
function decoderStream() {
  const display = host.displays.find((d) => d.id === host.active) ?? null;
  const c = settingsStore.videoConfig(settings, { screen: settingsStore.screenPixels(), display, rotate: isTouch() });
  return { width: c.width, height: c.height, fps: c.fps, bitrateKbps: c.bitrateKbps };
}

// Tells the host what this browser decodes, rated again whenever the stream size or rate changes.
function reportDecoders() {
  const stream = decoderStream();
  const key = `${stream.width}x${stream.height}@${stream.fps}`;
  if (key !== host.decoderKey) {
    const h = host;
    h.decoderKey = key;
    detectDecoders(stream).then((list) => {
      if (h !== host || h.decoderKey !== key) return;
      h.decoderList = list;
      sendDecoders();
    }, () => {});
  }
  sendDecoders();
}

// Sends the decoders and the Auto codec flag when they changed.
function sendDecoders() {
  if (!session || !host?.decoderList) return;
  const msg = { type: 'decoders', decoders: host.decoderList, auto: settings.codec == null };
  const json = JSON.stringify(msg);
  if (json === host.decodersSent) return;
  host.decodersSent = json;
  session.sendControl(msg);
}

const AUTOTUNE_NOTE = ui.autotuneNote.textContent;
function clearTuned() {
  tuned = null;
  ui.autotuneNote.textContent = AUTOTUNE_NOTE;
  ui.autotuneKeep.hidden = true;
}

function sendConfig(config) {
  if (settingsStore.sameConfig(config, host.config) || settingsStore.sameConfig(config, lastSent)) return;
  lastSent = config;
  session.sendControl({ type: 'setVideoConfig', config });
}

function fillSelect(select, values, label) {
  select.replaceChildren(...values.map((v) => {
    const o = document.createElement('option');
    o.value = String(v);
    o.textContent = label(v);
    return o;
  }));
}

const RES_LABELS = { screen: 'Match this screen', native: 'Host native', 2160: '2160p', 1440: '1440p', 1080: '1080p', 720: '720p' };
fillSelect(ui.resolution, settingsStore.MENU_RESOLUTIONS, (v) => RES_LABELS[v]);
fillSelect(ui.bitrate, ['auto', ...settingsStore.BITRATES_KBPS], (v) => (v === 'auto' ? 'Auto' : `${v / 1000} Mb/s`));
fillSelect(ui.fps, settingsStore.FRAME_RATES, (v) => String(v));
const CODEC_LABELS = { h264: 'H.264', h265: 'H.265 (HEVC)', av1: 'AV1' };
const decodable = settingsStore.decodableCodecs();
fillSelect(ui.codec, ['auto', ...decodable], (v) => (v === 'auto' ? 'Auto' : CODEC_LABELS[v]));
if (settings.codec && !decodable.includes(settings.codec)) settings.codec = null;
fillSelect(ui.priority, settingsStore.PRIORITIES, (v) => v[0].toUpperCase() + v.slice(1));
fillSelect(ui.keyframeScale, settingsStore.KEYFRAME_SCALES, (v) => (v === 1 ? '1x (fastest)' : v === 4 ? '4x (sharpest)' : `${v}x`));
const MIN_SCALE_LABELS = { 0: 'As needed', 75: 'Down to 75%', 50: 'Down to 50%', 100: 'Never' };
fillSelect(ui.minScale, [0, 75, 50, 100], (v) => MIN_SCALE_LABELS[v]);
fillSelect(ui.audioKbps, settingsStore.AUDIO_KBPS, (v) => (v === 'host' ? 'Host setting' : `${v} kb/s`));
fillSelect(ui.padSpeed, settingsStore.PAD_SPEEDS, (v) => `${v}x`);
fillSelect(ui.statsLevel, settingsStore.STATS_LEVELS, (v) => v[0].toUpperCase() + v.slice(1));
fillSelect(ui.audioFrame, settingsStore.AUDIO_FRAMES, (v) => (v === 'host' ? 'Host setting' : v === '10' ? '10 ms (lowest delay)' : '20 ms (better sound)'));

function ensureOption(select, value, label) {
  if ([...select.options].some((o) => o.value === String(value))) return;
  const o = document.createElement('option');
  o.value = String(value);
  o.textContent = label();
  select.append(o);
}

// Shows the settings.
function showSettings() {
  ensureOption(ui.bitrate, settings.bitrate, () => `${Number(settings.bitrate) / 1000} Mb/s`);
  ensureOption(ui.resolution, settings.resolution, () => RES_LABELS[settings.resolution]);
  ui.resolution.value = settings.resolution;
  showCodec();
  ui.mouseMode.value = settings.mouseMode;
  ui.bitrate.value = String(settings.bitrate);
  ui.fps.value = String(settings.fps);
  ui.priority.value = settings.priority;
  ui.keyframeScale.value = String(settings.keyframeScale);
  ui.minScale.value = String(settings.minScale);
  ui.recoverDrops.checked = !!settings.recoverDrops;
  ui.matchHost.checked = !!settings.matchHost;
  ui.autoconnect.checked = settings.autoconnect !== false;
  showMic();
  showMouseLabel();
  ui.audioKbps.value = settings.audioKbps;
  ui.audioFrame.value = settings.audioFrame;
  ui.statsLevel.value = settings.statsLevel;
  ui.padSpeed.value = String(settings.padSpeed);
}
// The chosen codec, or Auto with what the host streams and whether it picked it for this browser.
function showCodec() {
  ui.codec.value = settings.codec ?? 'auto';
  const now = settings.codec == null ? host?.config?.codec : null;
  const picked = host?.autoCodec ? ', picked for this browser' : '';
  ui.codec.options[0].textContent = now ? `Auto (${CODEC_LABELS[now] ?? now}${picked})` : 'Auto';
}

// The Mic checkbox in Settings and the toolbar's Mic toggle show one setting.
function showMic() {
  ui.mic.checked = !!settings.mic;
  ui.micToggle.setAttribute('aria-pressed', String(!!settings.mic));
}
// Mouse button: Game / Desktop, or Trackpad / Direct on a touch screen.
const mouseLead = ui.mouseToggle.querySelector('.lead');
function showMouseLabel() {
  const touch = document.body.classList.contains('touch');
  const relative = settings.mouseMode === 'relative';
  mouseLead.textContent = coarse.matches ? 'Touch: ' : 'Mouse: ';
  ui.mouseLabel.textContent = touch ? (relative ? 'Trackpad' : 'Direct') : (relative ? 'Game' : 'Desktop');
  ui.mouseToggle.title = touch
    ? 'Trackpad: drag moves the pointer. Direct: the pointer goes where you touch.'
    : 'Game: the mouse is captured and moves relatively. Desktop: the pointer follows yours. Ctrl+Alt+Shift+M';
  showGestures(padShown() || relative ? 'trackpad' : 'direct');
}
// The gestures of the current touch mode, in Settings and on the card.
function showGestures(mode) {
  const name = mode === 'trackpad' ? 'Trackpad' : 'Direct';
  ui.gestureHead.textContent = `Touch gestures (${name})`;
  ui.gestureTitle.textContent = `${name} gestures`;
  for (const list of [ui.gestureList, ui.gestureRows]) {
    list.replaceChildren(...(padShown() ? PAD_GESTURES : GESTURES[mode]).flatMap(([gesture, does]) => [
      Object.assign(document.createElement('dt'), { textContent: gesture }),
      Object.assign(document.createElement('dd'), { textContent: does }),
    ]));
  }
  // A card at its height limit does not resize when its list changes.
  cueGestureCard();
}
// The toolbar's display switch lists what Settings > Display lists, and shows only for 2+ displays.
function syncQuickDisplay() {
  ui.displayQuick.replaceChildren(...[...ui.display.options].map((o) => o.cloneNode(true)));
  ui.displayQuick.value = ui.display.value;
  showEntries();
}
showSettings();

for (const [el, key] of [[ui.resolution, 'resolution'], [ui.codec, 'codec'], [ui.bitrate, 'bitrate'], [ui.fps, 'fps'], [ui.priority, 'priority'], [ui.keyframeScale, 'keyframeScale'], [ui.minScale, 'minScale']]) {
  el.addEventListener('change', () => {
    if (key === 'priority') {
      settingsStore.choosePriority(settings, el.value);
    } else {
      settings[key] = ['fps', 'keyframeScale', 'minScale'].includes(key) ? Number(el.value) : el.value;
      settingsStore.chosenByHand(settings, key);
    }
    if (key === 'codec' && el.value === 'auto') settings.codec = null;
    clearTuned();
    settingsStore.save(settings);
    showSettings();
    applySettings();
  });
}

ui.recoverDrops.addEventListener('change', () => {
  settings.recoverDrops = ui.recoverDrops.checked;
  settingsStore.save(settings);
  applySettings();
});

ui.padSpeed.addEventListener('change', () => {
  settings.padSpeed = Number(ui.padSpeed.value);
  settingsStore.save(settings);
});

ui.autoconnect.addEventListener('change', () => {
  settings.autoconnect = ui.autoconnect.checked;
  settingsStore.save(settings);
});

ui.matchHost.addEventListener('change', () => {
  settings.matchHost = ui.matchHost.checked;
  settingsStore.save(settings);
  if (!host) return;
  if (settings.matchHost) {
    host.matched = false;
    applySettings();
  } else if (host.matched) {
    host.matched = false;
    session?.sendControl({ type: 'restoreHostResolution' });
  }
});

// Starts or stops sending the mic.
let micGen = 0;
// Stopped by an error from the PC until the session is connected after all.
let micWaits = false;
async function setMic(on) {
  const s = session;
  const gen = ++micGen;
  micTrack?.stop();
  micTrack = null;
  // A trackpad leaves the choice for the next picture, and doesn't ask for the microphone.
  if (!s?.media || s.closed || micWaits) return;
  let track = null;
  if (on) {
    try {
      const stream = await navigator.mediaDevices.getUserMedia({
        audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true },
      });
      track = stream.getAudioTracks()[0];
    } catch (err) {
      if (gen !== micGen || s !== session) return;
      micUnavailable(err.message);
      on = false;
    }
    // Disconnected, or toggled again, while the browser asked for permission.
    if (gen !== micGen || s !== session) {
      track?.stop();
      return;
    }
  }
  micTrack = track;
  // The browser or the system took the mic away. A track stopped here does not say so.
  track?.addEventListener('ended', () => {
    if (track !== micTrack) return;
    micUnavailable('the browser or the system stopped it');
    setMic(false);
  });
  // Only silenced, as by iOS for a call: it goes on by itself.
  for (const ev of ['mute', 'unmute']) track?.addEventListener(ev, showDots);
  showDots();
  await s.setMicTrack(track);
  s.sendControl({ type: 'setMicEnabled', enabled: on });
}
function micUnavailable(why) {
  say(`Mic unavailable: ${why}`);
  settings.mic = false;
  showMic();
  settingsStore.save(settings);
}

for (const [el, key] of [[ui.audioKbps, 'audioKbps'], [ui.audioFrame, 'audioFrame']]) {
  el.addEventListener('change', () => {
    settings[key] = el.value;
    settingsStore.save(settings);
    session?.sendControl(settingsStore.audioConfig(settings));
  });
}

function changeMic(on) {
  settings.mic = on;
  showMic();
  settingsStore.save(settings);
  setMic(settings.mic);
}
ui.mic.addEventListener('change', () => changeMic(ui.mic.checked));
ui.micToggle.addEventListener('click', () => changeMic(!settings.mic));

// Health of the stream over `ms`, from the browser's stats and the host's videoStats.
async function measureWindow(ms) {
  const pc = session?.pc;
  if (!pc) throw new Cancelled();
  const a = await takeSnapshot(pc);
  tuneWindow = [];
  await new Promise((r) => setTimeout(r, ms));
  const got = tuneWindow;
  tuneWindow = null;
  if (!session?.pc) throw new Cancelled();
  const b = await takeSnapshot(session.pc);
  const s = compute(a, b);
  const clientLoss = s.lossPct == null ? null : s.lossPct / 100;
  const hostLoss = got.map((h) => h.loss).filter((l) => l != null);
  const encode = got.map((h) => h.encodeMs).filter((e) => e > 0);
  const last = got.at(-1);
  const mean = (key) => {
    const known = got.map((h) => h[key]).filter((v) => v != null);
    return known.length ? known.reduce((x, y) => x + y, 0) / known.length : null;
  };
  return {
    freezes: s.freezesDelta,
    keyframeRequests: got.reduce((n, h) => n + (h.keyframeRequests ?? 0), 0),
    droppedFrames: got.reduce((n, h) => n + (h.lateFrames ?? 0) + (h.lostFrames ?? 0), 0),
    loss: Math.max(clientLoss ?? 0, ...hostLoss),
    bweKbps: last?.bweKbps ?? null,
    encoderKbps: mean('encoderKbps'),
    sentKbps: mean('sentKbps'),
    hostFps: got.length ? got.reduce((x, h) => x + (h.fps ?? 0), 0) / got.length : null,
    encodeMs: encode.length ? encode.reduce((x, y) => x + y, 0) / encode.length : null,
    decodeMs: s.decodeMs,
  };
}

async function autoTune() {
  if (tuning) {
    tuning.cancel();
    return;
  }
  if (!session?.pc || !host?.config) {
    say('Connect first, then auto-tune');
    return;
  }
  const base = currentConfig();
  const display = displayById(host.active);
  const s = session;
  tuning = new AutoTune({
    base,
    // A display sends no more frames than it shows, whatever Max FPS says.
    hz: display?.refreshMhz ? display.refreshMhz / 1000 : null,
    apply: (config) => {
      // A run that outlives its connection leaves the next one alone.
      if (session !== s) return;
      lastSent = config;
      s.sendControl({ type: 'setVideoConfig', config });
    },
    measure: measureWindow,
    stats: () => host?.stats ?? null,
    onProgress: showProgress,
  });
  ui.autotune.textContent = 'Stop auto-tune';
  for (const el of [ui.resolution, ui.codec, ui.bitrate, ui.fps, ui.priority, ui.keyframeScale, ui.minScale, ui.recoverDrops, ui.display, ui.displayQuick, ui.matchHost]) el.disabled = true;
  try {
    const { config, changed, summary } = await tuning.run();
    // Its connection is gone, and what came of it is nothing to the next one.
    if (session !== s) return;
    progress = '';
    if (changed) {
      tuned = { bitrateKbps: config.bitrateKbps, quality: config.quality };
      ui.autotuneKeep.hidden = false;
    }
    // The toolbar cuts long text off; under the button there is room for all of it.
    ui.autotuneNote.textContent = summary;
    say(changed ? `${summary} (this connection only; Settings > Video > Keep these)` : summary);
  } catch (err) {
    if (session !== s) return;
    progress = '';
    say(err instanceof Cancelled ? 'Auto-tune stopped, nothing kept' : `Auto-tune failed, nothing kept: ${err.message}`);
  } finally {
    tuning = null;
    tuneWindow = null;
    ui.autotune.textContent = 'Auto-tune (test)';
    for (const el of [ui.resolution, ui.codec, ui.bitrate, ui.fps, ui.priority, ui.keyframeScale, ui.minScale, ui.recoverDrops, ui.matchHost]) el.disabled = false;
    ui.display.disabled = ui.display.options.length < 2;
    syncQuickDisplay();
    showSettings();
    if (session) applySettings();
  }
}

ui.autotune.addEventListener('click', autoTune);
ui.autotuneKeep.addEventListener('click', () => {
  if (!tuned) return;
  settingsStore.choosePriority(settings, settingsStore.QUALITY_PRIORITY[tuned.quality] ?? settings.priority);
  settings.bitrate = String(tuned.bitrateKbps);
  settingsStore.chosenByHand(settings, 'bitrate');
  settingsStore.save(settings);
  clearTuned();
  showSettings();
  say('Saved auto-tune result as Max bitrate and Priority');
});

ui.resetSettings.addEventListener('click', () => {
  if (!confirm('Put all settings on this page back to their defaults?')) return;
  const matched = settings.matchHost;
  const mic = settings.mic;
  Object.assign(settings, settingsStore.DEFAULTS);
  settingsStore.save(settings);
  clearTuned();
  showSettings();
  setMouseMode(settings.mouseMode);
  if (mic) setMic(false);
  if (matched) ui.matchHost.dispatchEvent(new Event('change'));
  uiState.button = { upright: null, sideways: null };
  saveUi(uiState);
  placeMenu();
  session?.sendControl(settingsStore.audioConfig(settings));
  if (session) applySettings();
  say('Settings reset to defaults');
});

// The host pointer's view on the second monitor's video: in the page, or in its window.
function makeCursor2(video, overlay) {
  cursor2?.stop();
  cursor2 = new CursorView({
    video, overlay, displaySize: () => displayById(host?.second), onDrawn,
    shift: () => {
      const main = displayById(host?.active);
      const other = displayById(host?.second);
      return main && other ? { x: main.x - other.x, y: main.y - other.y } : { x: 0, y: 0 };
    },
  });
  cursor2.setMode(ui.mouseMode.value);
}

const displayById = (id) => (id == null ? null : host?.displays.find((d) => d.id === id) ?? null);

// The second monitor's choices: off, or any display.
function fillSecond(displays, second) {
  ui.display2.replaceChildren(...[{ id: 'off', label: 'Off' }, ...displays.map((d, i) => ({ id: String(d.id), label: `${i + 1}: ${d.name || d.id}` }))]
    .map(({ id, label }) => {
      const o = document.createElement('option');
      o.value = id;
      o.textContent = label;
      return o;
    }));
  ui.display2.value = second == null ? 'off' : String(second);
  ui.display2.disabled = displays.length < 2;
}

// Two monitors side by side, or one.
function showDual(on) {
  if (!on) popIn();
  document.body.classList.toggle('dual', on && !popout);
  ui.video2.hidden = !on || !!popout;
  ui.popout.hidden = !popout && !(session && !session.closed && host?.displays.length > 1);
  cursor?.schedule();
  cursor2?.schedule();
}

// Moves the second monitor's video to a window of its own, or back. False if no window opened.
function popOut() {
  if (popout || !session || !input) return false;
  const p = openPopout({ input, onClose: () => { if (popout === p) popIn(); } });
  if (!p) {
    say('The browser blocked the pop-up window: allow pop-ups for this page');
    return false;
  }
  popout = p;
  p.video.srcObject = ui.video2.srcObject;
  ui.video2.srcObject = null;
  session.video2 = input.video2 = p.video;
  p.video.play().catch(() => {});
  makeCursor2(p.video, p.overlay);
  ui.popout.textContent = 'Pop in';
  showDual(true);
  p.window.focus();
  return true;
}

// Pop out with the second monitor off turns it on too. The window opens first, while the click
// still counts for the pop-up blocker.
function popOutSecond() {
  if (host?.second != null) {
    popOut();
    return;
  }
  const other = host?.displays.find((d) => d.id !== host.active);
  if (!other) return;
  // While reconnecting the request would be dropped, leaving a blank window.
  if (!session?.canSend(CHANNELS.CONTROL)) {
    say('Not connected yet: try Pop out again in a moment');
    return;
  }
  if (!popOut()) return;
  host.second = other.id;
  host.secondAsked = true;
  ui.display2.value = String(other.id);
  session.sendControl({ type: 'selectSecondDisplay', id: other.id });
}

function popIn() {
  const p = popout;
  if (!p) return;
  popout = null;
  ui.video2.srcObject = p.video.srcObject;
  p.video.srcObject = null;
  if (session) session.video2 = ui.video2;
  if (input) input.video2 = ui.video2;
  ui.video2.play().catch(() => {});
  if (cursor2) makeCursor2(ui.video2, ui.cursor2);
  ui.popout.textContent = 'Pop out';
  p.close();
  showDual(host?.second != null);
}

ui.popout.addEventListener('click', () => (popout ? popIn() : popOutSecond()));

ui.display2.addEventListener('change', () => {
  if (!session) return;
  const id = ui.display2.value === 'off' ? null : Number(ui.display2.value);
  session.sendControl({ type: 'selectSecondDisplay', id });
});

function selectDisplay(id) {
  if (!session) return;
  ui.display.value = id;
  ui.displayQuick.value = id;
  zoom.reset();
  session.sendControl({ type: 'selectDisplay', id: Number(id) });
}

const fullscreenElement = () => document.fullscreenElement ?? document.webkitFullscreenElement ?? null;
const isTouch = () => document.body.classList.contains('touch');

async function toggleFullscreen() {
  if (document.body.classList.contains('fake-fs')) {
    setFakeFullscreen(false);
    return;
  }
  if (fullscreenElement()) {
    await (document.exitFullscreen ?? document.webkitExitFullscreen).call(document);
    return;
  }
  const request = ui.stage.requestFullscreen ?? ui.stage.webkitRequestFullscreen;
  try {
    await request.call(ui.stage, { navigationUI: 'hide' });
    if (!fullscreenElement()) await new Promise((r) => setTimeout(r, 300));
    if (!fullscreenElement()) throw new Error('not fullscreen');
  } catch {
    if (isTouch()) setFakeFullscreen(true);
    return;
  }
  try { await navigator.keyboard?.lock(); } catch { /* unsupported */ }
  if (isTouch() && !padSession()) {
    const d = host?.displays.find((x) => x.id === host.active);
    const portrait = d?.width && d?.height && d.height > d.width;
    screen.orientation?.lock?.(portrait ? 'portrait' : 'landscape').catch(() => {});
  }
}

// The pairing forms are outside the stage, which is all that fullscreen shows.
function leaveFullscreen() {
  if (fullscreenElement() || document.body.classList.contains('fake-fs')) toggleFullscreen();
}

function setFakeFullscreen(on) {
  document.body.classList.toggle('fake-fs', on);
  showFullscreenState();
}

function showFullscreenState() {
  const on = !!fullscreenElement() || document.body.classList.contains('fake-fs');
  if (document.body.classList.contains('immersive') !== on) {
    closePanels();
    document.body.classList.toggle('immersive', on);
    // Only the stage's descendants show in fullscreen.
    (on ? ui.stage : document.body).append(ui.announce);
    ui.fsSettings.hidden = true;
    showStage();
    showWords();
  }
  ui.fullscreen.textContent = on ? 'Exit fullscreen' : 'Fullscreen';
  ui.touchFullscreen.textContent = on ? 'Exit fullscreen' : 'Fullscreen';
}

for (const ev of ['fullscreenchange', 'webkitfullscreenchange']) {
  document.addEventListener(ev, () => {
    if (fullscreenElement()) {
      try { navigator.keyboard?.lock()?.catch(() => {}); } catch { /* unsupported */ }
    } else {
      navigator.keyboard?.unlock?.();
      try { screen.orientation?.unlock?.(); } catch { }
    }
    showFullscreenState();
  });
}

function toggleStats() {
  ui.stats.hidden = !ui.stats.hidden;
  ui.statsToggle.setAttribute('aria-pressed', String(!ui.stats.hidden));
  if (ui.stats.hidden) stopStats();
  else startStats();
}

// A stream that arrives but never decodes is rescued by asking the host for a keyframe, and the
// host restarts its video if that repeats.
const stallWatchdog = new StallWatchdog(watchdogOptions(params));
let stallPolling = null;
setInterval(async () => {
  const pc = session?.pc;
  // A hidden tab is not judged, so don't collect its stats four times a second either.
  if (!pc || padSession() || document.hidden) return stallWatchdog.reset();
  // Answers that overlapped could arrive out of order. Kept per connection: one closed while it is
  // asked may never answer.
  if (stallPolling === pc) return;
  const receiver = mainVideoReceiver(pc);
  if (!receiver) return stallWatchdog.reset();
  stallPolling = pc;
  try {
    const video = [...(await receiver.getStats()).values()].find((s) => s.type === 'inbound-rtp');
    if (pc !== session?.pc) return;
    if (stallWatchdog.update(video, performance.now(), document.hidden)) {
      diag?.add('stall_ask', {});
      session?.sendControl({ type: 'requestKeyframe' });
    }
  } catch {
    // a closing connection
  } finally {
    if (stallPolling === pc) stallPolling = null;
  }
}, POLL_MS);

function startStats() {
  stopStats();
  if (padSession()) return;
  frameTimer.start();
  ui.stats.textContent = 'waiting for stream…';
  statsTimer = setInterval(async () => {
    const pc = session?.pc;
    if (!pc) return;
    const snap = await takeSnapshot(pc);
    if (prevSnap) showStats(compute(prevSnap, snap), snap.t);
    prevSnap = snap;
  }, 500);
}

function showStats(s, now) {
  const active = alerts.update(assess(s, host?.stats, host?.config, host?.bottleneck), now);
  ui.stats.replaceChildren(...render(settings.statsLevel, s, frameTimer.avgMs, host?.stats, host?.config, active).map(({ text, sev }) => {
    const line = document.createElement('span');
    if (sev) line.className = sev;
    line.textContent = `${text}\n`;
    return line;
  }));
}

function stopStats() {
  clearInterval(statsTimer);
  frameTimer.stop();
  alerts.clear();
  prevSnap = null;
}

function setStatsLevel(level) {
  settings.statsLevel = level;
  ui.statsLevel.value = level;
  settingsStore.save(settings);
}

function setMouseMode(mode) {
  ui.mouseMode.value = mode;
  settings.mouseMode = mode;
  showMouseLabel();
  settingsStore.save(settings);
  if (!padSession()) input?.setMode(mode);
  cursor?.setMode(mode);
  cursor2?.setMode(mode);
  sendCursorMode();
}

// The host sends pointer positions only for relative mode, where the browser draws the pointer.
function sendCursorMode() {
  session?.sendControl({ type: 'setCursorPositions', enabled: ui.mouseMode.value === 'relative' });
}

// Tells how to send Esc while windowed.
let releasingMouse = false;
let escHintShown = false;
document.addEventListener('pointerlockchange', () => {
  if (document.pointerLockElement) return;
  const byUs = releasingMouse;
  releasingMouse = false;
  if (byUs || escHintShown || !input || ui.mouseMode.value !== 'relative' || fullscreenElement()) return;
  if (document.hidden || !document.hasFocus()) return;
  escHintShown = true;
  say('Esc frees the mouse in a window. Use Fullscreen to send Esc, or Ctrl+Alt+Shift+E');
});

// Opens or closes a panel from the keyboard, and says which.
function hotkeyPanel(panel, setOpen) {
  const open = openPanel() !== panel;
  // The panel needs the pointer, held by this window or the second monitor's.
  const held = open && [document, popout?.window.document].find((d) => d?.pointerLockElement);
  if (held) {
    if (held === document) releasingMouse = true;
    held.exitPointerLock();
  }
  // Pressed in the second monitor's window: the panel is in this one.
  if (open && popout && (held !== document)) window.focus();
  setOpen(open);
  if (open) focusFirst(panel);
  return open;
}

// Ctrl+Alt+Shift+<key>.
function onHotkey(code) {
  const digit = /^Digit([1-9])$/.exec(code);
  if (digit) {
    const opt = ui.display.options[Number(digit[1]) - 1];
    if (opt) selectDisplay(opt.value);
    return true;
  }
  switch (code) {
    case 'KeyS': toggleStats(); return true;
    case 'KeyL': {
      const levels = settingsStore.STATS_LEVELS;
      setStatsLevel(levels[(levels.indexOf(settings.statsLevel) + 1) % levels.length]);
      if (ui.stats.hidden) toggleStats();
      return true;
    }
    case 'KeyF': toggleFullscreen(); return true;
    case 'KeyO': hotkeyPanel(ui.more, setSettingsOpen); return true;
    case 'KeyB':
      if (!hotkeyPanel(ui.menu, setMenuOpen)) focusBack(panelOpener);
      return true;
    case 'KeyM': setMouseMode(ui.mouseMode.value === 'relative' ? 'absolute' : 'relative'); return true;
    case 'KeyQ': releasingMouse = !!document.pointerLockElement; document.exitPointerLock(); return true;
    case 'KeyE': input?.tapKey(hidUsage('Escape')); return true;
  }
  return false;
}

ui.connect.addEventListener('click', () => (session && !session.closed ? disconnect() : connect()));
ui.connectBig.addEventListener('click', () => {
  const { act } = ui.connectBig.dataset;
  if (act === 'disconnect') disconnect();
  else if (act === 'pair') setPairForm(true);
  else if (act === 'retry' && !target) retryHost();
  else if (act === 'screen') connect(target, false);
  else connect();
});
ui.padConnect.addEventListener('click', () => connect(target, !hosts.usedAsPad(target.id)));
ui.padToggle.addEventListener('click', () => connect(target, !padSession()));
ui.display.addEventListener('change', () => selectDisplay(ui.display.value));
ui.displayQuick.addEventListener('change', () => selectDisplay(ui.displayQuick.value));
ui.mouseMode.addEventListener('change', () => setMouseMode(ui.mouseMode.value));
ui.mouseToggle.addEventListener('click', () => setMouseMode(ui.mouseMode.value === 'relative' ? 'absolute' : 'relative'));
ui.fullscreen.addEventListener('click', toggleFullscreen);
for (const el of [$('sas'), $('keys-sas')]) {
  el.addEventListener('click', () => session?.sendControl({ type: 'secureAttention' }));
}
ui.touchFullscreen.addEventListener('click', toggleFullscreen);
ui.statsToggle.addEventListener('click', toggleStats);
ui.statsLevel.addEventListener('change', () => setStatsLevel(ui.statsLevel.value));
for (const el of [ui.connect, ui.connectBig, ui.fullscreen, ui.sas, ui.mouseToggle, ui.micToggle, ui.statsToggle, ui.autotune, ui.clipboard]) el.addEventListener('mouseup', () => el.blur());

// Update host: only when the host allows it, and only after a confirm.
function setRemoteUpdate(enabled, running = false) {
  remoteUpdate = enabled;
  ui.updateHost.disabled = !enabled || running;
  ui.updateHost.textContent = running ? 'Updating host…' : 'Update host';
}
ui.updateHost.addEventListener('click', () => {
  if (!session || !remoteUpdate) return;
  const ok = confirm('Update the host to the latest main and restart it?\n\n'
    + 'It builds while the stream keeps running (several minutes), then restarts: '
    + 'the stream drops for a few seconds and reconnects to the new build. '
    + 'If the build fails, the host keeps running the old one.');
  if (!ok || !session) return;
  ui.updateHost.disabled = true;
  session.sendControl({ type: 'updateHost' });
});

// Settings, Files and the menu button's list: a toggle opens one; a click or tap anywhere else, or
// Esc, closes it. While one is open the keyboard and mouse belong to it.
const settingsOpeners = [ui.moreToggle, ui.fsSettings];
const openPanel = () => (document.body.classList.contains('more-open') ? ui.more
  : document.body.classList.contains('files-open') ? ui.files
    : document.body.classList.contains('menu-open') ? ui.menu : null);
const controlsOf = (panel) => [...panel.querySelectorAll('button, select, input')]
  .filter((el) => !el.disabled && el.getClientRects().length);
// The button that opened the panel; null when a hotkey or a dropped file did.
let panelOpener = null;
function claimInput(opener) {
  panelOpener = opener;
  // A shortcut can open a panel during a drag, and it is laid out around the button.
  finishDrag();
  input?.releaseAll();
  ui.kbdInput.blur();
}
function setSettingsOpen(open, opener = null) {
  // Every press on the page asks for it to be closed.
  if (!open && openPanel() !== ui.more) return;
  if (open) {
    setMenuOpen(false);
    setFilesOpen(false);
    claimInput(opener);
  }
  document.body.classList.toggle('more-open', open);
  for (const el of settingsOpeners) el.setAttribute('aria-expanded', String(open));
  panelMoved(open);
}
function setFilesOpen(open, opener = null) {
  if (!open && openPanel() !== ui.files) return;
  if (open) {
    setMenuOpen(false);
    setSettingsOpen(false);
    claimInput(opener);
  }
  document.body.classList.toggle('files-open', open);
  ui.filesToggle.setAttribute('aria-expanded', String(open));
  panelMoved(open);
}
// Settings or Files came or went, and the menu button with it.
function panelMoved(open) {
  showWords();
  showDots();
  if (!open) wakeMenuButton();
}
function setMenuOpen(open, opener = null) {
  if (!open && openPanel() !== ui.menu) return;
  if (open) {
    setSettingsOpen(false);
    setFilesOpen(false);
    claimInput(opener);
  }
  document.body.classList.toggle('menu-open', open);
  ui.menuButton.setAttribute('aria-expanded', String(open));
  if (open) {
    ui.menu.scrollTop = 0;
    placeMenu();
  } else {
    opened = null;
    // What changed while it was open.
    showEntries();
    repark();
    wakeMenuButton();
  }
}
function closePanels() {
  setSettingsOpen(false);
  setFilesOpen(false);
  setMenuOpen(false);
}
// Focus given by script: browsers guess whether to outline it, and guess wrong. After a tap Chromium
// and Safari take it for a keyboard's, for good on a phone, where no key ever moves it on; and
// after an earlier tap Safari leaves a keyboard's without. So it is marked `quiet` or `keyed`
// (style.css) by what was used last, until it goes elsewhere.
let byPointer = false;
function markFocus(el) {
  el.classList.toggle('quiet', byPointer);
  el.classList.toggle('keyed', !byPointer);
}
document.addEventListener('pointerdown', () => { byPointer = true; }, { capture: true });
document.addEventListener('keydown', () => {
  byPointer = false;
  if (document.activeElement?.classList.contains('quiet')) markFocus(document.activeElement);
}, { capture: true });
document.addEventListener('blur', (e) => {
  // The focus is still there when it is the app that lost it.
  if (e.target !== document.activeElement) e.target.classList?.remove('quiet', 'keyed');
}, { capture: true });
function giveFocus(el) {
  el.focus({ preventScroll: true });
  markFocus(el);
}
// For whoever opened it without a pointer: a click from the keyboard or a screen reader counts no
// presses. In the list `press` says it better: VoiceOver's may count one, and a finger's counts none.
const withoutPointer = (click) => press === null && (!click.detail || ui.menu.contains(click.target));
function focusFirst(panel) {
  const controls = controlsOf(panel);
  // Not Disconnect: a second Enter must not end the session.
  const first = controls.find((el) => el !== ui.connect) ?? controls[0];
  if (first) giveFocus(first);
}
// After Esc or a panel's own button. A scrim tap moves no focus.
function focusBack(opener) {
  // Focused, the fullscreen button would stay over the picture and take the host's clicks.
  if (opener === ui.fsSettings) ui.fsSettings.hidden = true;
  giveFocus(opener?.getClientRects().length ? opener : ui.stage);
}
// The section shortcuts scroll the panel and move focus there, so Tab carries on from the section.
const settingsHead = $('set-head');
$('set-jump').addEventListener('click', (e) => {
  const section = $(e.target.dataset.jump);
  if (!section) return;
  ui.more.scrollTop = section.offsetTop - settingsHead.offsetHeight;
  section.focus({ preventScroll: true });
});
// Keeps a control focused by Shift+Tab out from under the sticky head, whose row may wrap.
new ResizeObserver(() => ui.more.style.setProperty('--head-height', `${settingsHead.offsetHeight}px`)).observe(settingsHead);
for (const el of settingsOpeners) {
  el.addEventListener('click', (e) => {
    const open = !document.body.classList.contains('more-open');
    setSettingsOpen(open, el);
    if (!open) focusBack(el);
    else if (withoutPointer(e)) focusFirst(ui.more);
  });
}
for (const el of [ui.moreClose, ui.filesClose]) {
  el.addEventListener('click', () => {
    closePanels();
    focusBack(panelOpener);
  });
}

// The window without a phone keyboard: some browsers make the window itself smaller for one, and
// the button's place must not change with it.
let wholeWindow = { width: 0, height: 0, now: 0 };
function windowHeight() {
  const { innerWidth: width, innerHeight: now } = window;
  // The keyboard still covers it for a moment after the text field has lost the focus.
  const typing = document.activeElement === ui.kbdInput || now === wholeWindow.now;
  const height = typing && width === wholeWindow.width ? Math.max(now, wholeWindow.height) : now;
  wholeWindow = { width, height, now };
  return height;
}
// The stage as menu.js takes it; null under a pairing form, where there is none.
function measureStage() {
  const { clientWidth: width, clientHeight: height } = ui.stage;
  if (!width || !height) return null;
  const area = ui.safeArea;
  const whole = windowHeight();
  return {
    width, height,
    safe: {
      top: area.offsetTop, left: area.offsetLeft,
      right: width - area.offsetLeft - area.clientWidth, bottom: height - area.offsetTop - area.clientHeight,
    },
    // Not the media query: a keyboard that makes the window smaller can leave it wider than tall.
    upright: whole >= window.innerWidth,
    windowHeight: whole, windowTop: ui.stage.getBoundingClientRect().top,
  };
}
// Upright and sideways the button has a place each.
const heldNow = (screen) => (screen.upright ? 'upright' : 'sideways');
// The stage and the middle of the button on it, as last placed.
let onScreen = null;
let buttonAt = { x: 0, y: 0 };
// Whether it waits at the top right, for there is no picture. It stays with an open list and under a
// finger, dragged or not.
let parked = true;
// The page is shown again and connects by itself: mostly the picture is soon back, so the button stays
// where it is, as while the page is hidden.
let returning = false;
const canPark = () => openPanel() !== ui.menu && !(press?.button && press.down) && !returning && !document.hidden;
function repark() {
  if (canPark() && parked === hostThere()) placeMenu(true);
}
function moveButton(at) {
  buttonAt = at;
  ui.menuButton.style.transform = `translate(${at.x - BUTTON_PX / 2}px, ${at.y - BUTTON_PX / 2}px)`;
}

// The menu button, its help and its list, placed again whenever the stage, the safe area or the list
// itself changes size (menu.js). `glide` is true for a button let go: it is seen to go to its side.
function placeMenu(glide) {
  const screen = measureStage();
  if (!screen) return;
  // A turned phone ends the drag, where it had got to before.
  if (press?.dragging && screen.upright !== onScreen.upright) endDrag();
  screen.bars = placePad(screen);
  onScreen = screen;
  if (canPark()) parked = !hostThere();
  const { width, height, safe, upright, bars } = screen;
  ui.menuButton.classList.toggle('glide', glide === true);
  ui.menuButton.hidden = height - bars < LEAST_PX;
  moveButton(press?.dragging ? dragPlace({ ...buttonAt, ...screen })
    : parked ? parkedPlace(screen) : buttonPlace({ ...screen, place: uiState.button[heldNow(screen)] }));
  const room = buttonRoom({ button: buttonAt, height, upright });
  for (const [side, px] of Object.entries(room)) ui.stage.style.setProperty(`--button-${side}`, `${px}px`);
  ui.stage.dataset.buttonSide = buttonAt.x < width / 2 ? 'left' : 'right';
  if (!ui.menuHelp.hidden) {
    const { offsetWidth: helpWidth, offsetHeight: helpHeight } = ui.menuHelp;
    const help = helpPlace({ button: buttonAt, width, height, safe, helpWidth, helpHeight });
    ui.menuHelp.style.left = `${help.left}px`;
    ui.menuHelp.style.top = `${help.top}px`;
  }
  placeLine();
  if (openPanel() !== ui.menu) return;
  const { menu } = ui;
  const button = isTouch() && !ui.menuButton.hidden ? buttonAt : null;
  const place = (crowded) => {
    const size = listSize({ button, width, safe, upright, crowded });
    menu.style.width = `${size.width}px`;
    menu.style.setProperty('--columns', size.columns);
    // Its whole height, also while it scrolls: the content and the borders.
    const listHeight = menu.scrollHeight + menu.offsetHeight - menu.clientHeight;
    const list = listPlace({ button, width, height, safe, upright, bars, listWidth: size.width, listHeight });
    return listHeight > list.maxHeight && !crowded ? place(true) : list;
  };
  const list = place(false);
  if (opened && (list.left !== opened.left || list.top !== opened.top)) Object.assign(opened, list, { moved: performance.now() });
  menu.style.left = `${list.left}px`;
  menu.style.top = `${list.top}px`;
  menu.style.maxHeight = `${list.maxHeight}px`;
  ui.menuHead.dataset.disconnect = disconnectSide({ button, width, top: list.top });
}
// The trackpad's buttons (pad.js). Returns what they take of the stage, from its bottom.
function placePad(screen) {
  const on = padShown();
  const keys = ui.keys.hidden ? 0 : ui.keys.offsetTop + ui.keys.scrollHeight;
  const { look, button, bottom, height, pad } = on ? padBars({ ...screen, keys }) : { look: null, height: 0 };
  ui.pad.hidden = !look;
  // No room for its three lines.
  ui.padHint.classList.toggle('tight', pad < 90);
  ui.stage.style.setProperty('--pad-bars', `${height}px`);
  ui.stage.style.setProperty('--pad-top', `${keys}px`);
  if (!look) {
    // Nobody could let go of them.
    mouseButtons.letGo();
    return 0;
  }
  ui.pad.dataset.look = look;
  ui.pad.style.setProperty('--pad-button', `${button}px`);
  ui.pad.style.setProperty('--pad-bottom', `${bottom}px`);
  return height;
}
// The message line, clear of what else is at the top of the stage.
function placeLine() {
  const line = ui.messageLine;
  if (line.hidden || !onScreen) return;
  // What is hidden has no size.
  const blocks = [ui.gestureCard, ui.menuHelp, ui.keys, ui.pad].filter((el) => el.offsetWidth).map((el) => ({
    left: el.offsetLeft, top: el.offsetTop, right: el.offsetLeft + el.offsetWidth, bottom: el.offsetTop + el.offsetHeight,
  }));
  if (ui.menuButton.offsetWidth) {
    // Where it is going to: it may still be gliding there.
    const { x, y } = buttonAt;
    const r = BUTTON_PX / 2;
    blocks.push({ left: x - r, top: y - r, right: x + r, bottom: y + r });
  }
  // The name and the button at the top of the open panel.
  const panel = openPanel();
  const head = panel?.querySelector('.head');
  if (head) {
    const { offsetLeft: left, offsetTop: top } = panel;
    blocks.push({ left, top, right: left + panel.offsetWidth, bottom: top + head.offsetHeight });
  }
  const at = linePlace({ ...onScreen, blocks, heightAt: (px) => {
    line.style.maxWidth = `${px}px`;
    return line.offsetHeight;
  } });
  line.style.maxWidth = `${at.maxWidth}px`;
  line.style.left = `${at.x}px`;
  line.style.top = `${at.top}px`;
}
// The others come and go with the button or its list, which are placed again then (placeMenu).
new ResizeObserver(placeLine).observe(ui.gestureCard);
const menuSizes = new ResizeObserver(placeMenu);
for (const el of [ui.stage, ui.safeArea, ui.menu, ui.menuHelp]) menuSizes.observe(el);
// The window's height, which counts too, can be known later than the stage's.
window.addEventListener('resize', placeMenu);
// The finger or mouse on the button or an entry, and behind the click that follows; null for a
// keyboard or a screen reader. The click does not say: Chromium counts none for a tap whose
// pointerdown was prevented, as it does for a keyboard's.
// `down`: not lifted yet. `moved`: too far for a tap. `dragging`: the button goes with it.
// `done`: the button did its work as the finger lifted, so the click has none left. `missed`: it is
// the button's, but came down on the list (see `opened`).
let press = null;
let pressTimer = 0;
// The click comes at once after the release, or not at all: the finger slid off, or was a second one.
const CLICK_WAIT_MS = 500;
function forgetPress() {
  finishDrag();
  clearTimeout(pressTimer);
  press = null;
  // The connection can have come or gone under the finger.
  repark();
}
// Where in the window the button was when a press on it opened the list, and when and where the list
// was last placed. The phone keyboard goes as the list opens, and both move down: a second tap on the
// same spot would press what is there now, which can be Disconnect. It is still meant for the button.
let opened = null;
const LIST_SETTLED_MS = 1000;
const onOldSpot = (e) => !!opened && openPanel() === ui.menu && performance.now() - opened.moved < LIST_SETTLED_MS
  && Math.hypot(e.clientX - opened.x, e.clientY - opened.y) <= BUTTON_PX / 2;
document.addEventListener('pointerdown', (e) => {
  // The click of the last one is not coming any more.
  if (press && !press.down) forgetPress();
  // The finger has gone on to something else.
  if (!onOldSpot(e)) opened = null;
}, { capture: true });
for (const el of [ui.menuButton, ui.menu]) {
  el.addEventListener('pointerdown', (e) => {
    // The other mouse buttons press nothing.
    if (e.button) return;
    const missed = el === ui.menu && onOldSpot(e);
    const button = el === ui.menuButton || missed;
    // The first finger has the button, dragging or not.
    if (button && press?.button && press.down) return;
    forgetPress();
    press = {
      id: e.pointerId, button, touch: e.pointerType !== 'mouse', down: true, moved: false, dragging: false, done: false, missed,
      x: e.clientX, y: e.clientY, from: buttonAt,
    };
    if (!button || missed) return;
    ui.menuButton.setPointerCapture?.(e.pointerId);
    // Focused from a keyboard before, and now under a finger.
    if (document.activeElement === ui.menuButton) markFocus(ui.menuButton);
    wakeMenuButton();
  });
  el.addEventListener('keydown', () => {
    // A key ends a drag, but the click at the end of it is still to come.
    if (press?.down && press.moved) finishDrag();
    else forgetPress();
  });
}
ui.menuButton.addEventListener('pointermove', (e) => {
  if (!press?.button || !press.down || e.pointerId !== press.id) return;
  const dx = e.clientX - press.x;
  const dy = e.clientY - press.y;
  if (!press.moved) {
    if (Math.hypot(dx, dy) < SLOP_PX) return;
    press.moved = true;
    // An open panel is laid out around the button, and a zoomed page moves under the finger.
    if (!onScreen || openPanel() || pageZoomed()) return;
    press.dragging = true;
    ui.menuButton.classList.remove('glide');
    ui.menuButton.classList.add('drag');
    menuButtonUsed();
  }
  if (press.dragging) moveButton(dragPlace({ ...onScreen, x: press.from.x + dx, y: press.from.y + dy }));
});
// Chromium takes a drag for a scroll, with nothing to scroll or not, and then sends no click for the
// next tap anywhere on the page.
ui.menuButton.addEventListener('touchmove', (e) => { if (!pageZoomed()) e.preventDefault(); }, { passive: false });
// Keeps the place the button was dragged to. A parked one goes back.
function endDrag() {
  press.dragging = false;
  ui.menuButton.classList.remove('drag');
  if (parked) return;
  uiState.button[heldNow(onScreen)] = placeAt({ ...onScreen, ...buttonAt });
  saveUi(uiState);
}
function finishDrag() {
  if (!press?.dragging) return;
  endDrag();
  placeMenu(true);
}
function endPress(e) {
  if (!press?.down || e.pointerId !== press.id) return;
  press.down = false;
  if (press.missed && Math.hypot(e.clientX - press.x, e.clientY - press.y) >= SLOP_PX) press.moved = true;
  if (press.button) wakeMenuButton();
  finishDrag();
  if (e.type !== 'pointerup') {
    forgetPress();
    return;
  }
  pressTimer = setTimeout(forgetPress, CLICK_WAIT_MS);
  // Not every tap brings a click: Chromium sends none while another finger rests on the picture. The
  // entries wait for theirs, as iOS opens the keyboard and reads the clipboard only there.
  if (!press.button || !press.touch || press.moved) return;
  press.done = true;
  if (!press.missed || openPanel() === ui.menu) pressMenuButton();
}
document.addEventListener('pointerup', endPress);
document.addEventListener('pointercancel', endPress);
// Follows either; by itself where the browser took the pointer away.
ui.menuButton.addEventListener('lostpointercapture', endPress);
// A press that missed the button gives neither a click nor the browser's own menu to what it hit.
document.addEventListener('click', (e) => {
  if (!press?.missed || press.down) return;
  e.preventDefault();
  e.stopImmediatePropagation();
  const { done, moved } = press;
  forgetPress();
  // The list can have closed by itself.
  if (!done && !moved && openPanel() === ui.menu) pressMenuButton();
}, { capture: true });
ui.menu.addEventListener('touchend', (e) => { if (press?.missed) e.preventDefault(); });
// A long press is a tap that took its time.
ui.menuButton.addEventListener('contextmenu', (e) => e.preventDefault());

// Unused for this long, the button is faint over a live picture (style.css).
const IDLE_MS = 3000;
let idleTimer = 0;
function wakeMenuButton() {
  ui.menuButton.classList.remove('idle');
  clearTimeout(idleTimer);
  idleTimer = setTimeout(() => {
    if (press?.button && press.down) wakeMenuButton();
    else ui.menuButton.classList.add('idle');
  }, IDLE_MS);
}
ui.menuButton.addEventListener('blur', wakeMenuButton);
// A key held down presses once: its repeats would go on to what the press opened.
for (const el of [ui.menuButton, ui.menu, ui.more, ui.files, ui.filesToggle, ...settingsOpeners]) {
  el.addEventListener('keydown', (e) => { if (e.repeat && e.key === 'Enter') e.preventDefault(); });
}
function pressMenuButton() {
  menuButtonUsed();
  if (openPanel()) {
    closePanels();
    focusBack(ui.menuButton);
    return;
  }
  if (press && onScreen) opened = { x: buttonAt.x, y: buttonAt.y + onScreen.windowTop, moved: performance.now() };
  setMenuOpen(true, ui.menuButton);
  // From a keyboard or a screen reader, on to the first entry.
  if (press === null) focusFirst(ui.menu);
}
ui.menuButton.addEventListener('click', () => {
  // The end of a drag, or of a tap that has done its work.
  if (press?.moved || press?.done) forgetPress();
  else pressMenuButton();
});
// For anyone who cannot drag. Its usual height, on the other side.
ui.menuSide.addEventListener('click', () => {
  const screen = measureStage();
  if (!screen) return;
  const held = heldNow(screen);
  const side = uiState.button[held]?.side === 'left' ? 'right' : 'left';
  uiState.button[held] = { ...placeAt({ ...screen, ...buttonPlace(screen) }), side };
  saveUi(uiState);
  placeMenu();
  say(`Menu button moved to the ${side}`);
});
// A choice closes the list before the entry's own handler runs, still inside the tap: iOS opens the
// keyboard and reads the clipboard only there.
ui.menu.addEventListener('click', (e) => {
  const entry = ENTRIES.find((x) => x.id === e.target.closest('button')?.id);
  if (!entry || entry.stays) return;
  setMenuOpen(false);
  focusBack(panelOpener);
}, { capture: true });
// Whatever opened the list gets the focus back from Settings too.
ui.touchSettings.addEventListener('click', (e) => {
  setSettingsOpen(true, panelOpener);
  if (withoutPointer(e)) focusFirst(ui.more);
});
ui.touchEsc.addEventListener('click', () => input?.tapKey(hidUsage('Escape')));

// Desktop fullscreen has no toolbar: a Settings button shows while the mouse is near the top edge.
const FS_EDGE_PX = 60;
const FS_LINGER_MS = 2500;
let fsTimer = 0;
function hideFsSettings() {
  if (document.body.classList.contains('more-open') || ui.fsSettings.matches(':hover, :focus-visible')) {
    fsTimer = setTimeout(hideFsSettings, FS_LINGER_MS);
  } else {
    ui.fsSettings.hidden = true;
  }
}
ui.stage.addEventListener('pointermove', (e) => {
  if (e.pointerType !== 'mouse' || e.clientY > FS_EDGE_PX || isTouch() || document.pointerLockElement
      || !document.body.classList.contains('immersive')) return;
  ui.fsSettings.hidden = false;
  clearTimeout(fsTimer);
  fsTimer = setTimeout(hideFsSettings, FS_LINGER_MS);
});
document.addEventListener('pointerlockchange', () => { if (document.pointerLockElement) ui.fsSettings.hidden = true; });
ui.filesToggle.addEventListener('click', (e) => {
  const open = !document.body.classList.contains('files-open');
  // From the list, back to what opened that.
  const opener = ui.menu.contains(ui.filesToggle) ? panelOpener : ui.filesToggle;
  setFilesOpen(open, opener);
  if (!open) focusBack(opener);
  else if (withoutPointer(e)) focusFirst(ui.files);
});
// Pointers that went down on the scrim. A mouse drag that starts in a panel also comes up there.
const scrimPresses = new Set();
document.addEventListener('pointerdown', (e) => {
  // It closes on release: gone any sooner, the rest of the press would land on what was under it.
  if (e.target === ui.scrim) {
    scrimPresses.add(e.pointerId);
    return;
  }
  // A mouse released off the scrim left its entry behind.
  scrimPresses.delete(e.pointerId);
  const within = (...els) => els.some((el) => el.contains(e.target));
  // What opens a panel also closes it, on its click.
  if (!within(ui.more, ...settingsOpeners)) setSettingsOpen(false);
  if (!within(ui.files, ui.filesToggle)) setFilesOpen(false);
  if (!within(ui.menu, ui.menuButton)) setMenuOpen(false);
}, { capture: true });
for (const ev of ['pointerup', 'pointercancel']) {
  ui.scrim.addEventListener(ev, (e) => {
    if (!scrimPresses.delete(e.pointerId)) return;
    // On a zoomed page a cancel is the browser starting to pan or pinch.
    if (e.type === 'pointercancel' && pageZoomed()) return;
    setTimeout(closePanels);
  });
}
// No click or mouse events made up after a touch: they would land on what was underneath.
ui.scrim.addEventListener('touchend', (e) => e.preventDefault());
ui.scrim.addEventListener('contextmenu', (e) => e.preventDefault());
document.addEventListener('keydown', (e) => {
  const panel = openPanel();
  if (!panel) return;
  if (e.key === 'Escape') {
    e.preventDefault();
    closePanels();
    focusBack(panelOpener);
  } else if (e.key === 'Tab') {
    // Round from one end of the panel to the other, and into it from wherever focus was left. A click
    // between the controls leaves it on the panel itself, from where Shift+Tab would go out.
    const controls = controlsOf(panel);
    const [end, next] = e.shiftKey ? [controls[0], controls.at(-1)] : [controls.at(-1), controls[0]];
    const at = document.activeElement;
    if (at !== end && at !== panel && panel.contains(at)) return;
    e.preventDefault();
    next?.focus();
  }
});

// Files the host shares: the Files button shows how many; each row saves, cancels or says what
// happened.
const files = new Files({ sendControl: (msg) => session?.sendControl(msg) });
files.addEventListener('offer', (e) => {
  say(`Host shared ${e.detail.name} (${formatSize(e.detail.size)}): see Files`);
});
// Files this browser sends to the host, when it takes them: Send files… or a drop on the page.
const uploads = new Uploads({
  sendControl: (msg) => session?.sendControl(msg),
  sendFile: (buf) => session?.sendFile(buf) ?? false,
  fileBuffered: () => session?.fileBuffered() ?? null,
});

// Clipboard text, both ways (clipboard.js).
const clip = new ClipboardSync({
  sendControl: (msg) => session?.sendControl(msg),
  notify: (text) => say(text),
  onChange: () => {
    showEntries();
    showClipboardLabel();
    ui.clipEnabled.checked = clip.enabled;
    ui.clipEnabled.disabled = !clip.available;
  },
});
function showClipboardLabel() {
  ui.clipboard.dataset.pending = String(clip.pending != null);
  // In the list it is next to Paste.
  ui.clipboard.textContent = clip.pending != null ? 'Copy from PC' : coarse.matches ? 'Send clipboard' : 'Clipboard';
}
ui.clipEnabled.checked = clip.enabled;
ui.clipEnabled.disabled = true;
ui.clipEnabled.addEventListener('change', () => clip.setEnabled(ui.clipEnabled.checked));
ui.clipboard.addEventListener('click', () => clip.button());
window.addEventListener('focus', () => clip.onFocus());
// A press beside an open panel focuses the stage too, before its release closes the panel.
ui.stage.addEventListener('focus', () => { if (!openPanel()) clip.onFocus(); });
// Its own button does this on the click, and says so.
ui.stage.addEventListener('pointerdown', (e) => { if (!ui.clipboard.contains(e.target)) clip.onGesture(); });
// Type text on the host as Unicode, whatever its keyboard layout.
function typeText(text) {
  for (const buf of P.text(text)) input?.rel(buf);
}
// Paste on a touch screen: the host gets this device's clipboard, then Ctrl+V.
async function touchPaste() {
  if (await clip.toHost()) {
    const ctrl = hidUsage('ControlLeft');
    const v = hidUsage('KeyV');
    for (const [usage, down] of [[ctrl, true], [v, true], [v, false], [ctrl, false]]) input?.rel(P.key(usage, down));
    return;
  }
  const text = await clip.readLocal();
  if (text) typeText(text);
  else say('Allow clipboard access to paste');
}
ui.touchPaste.addEventListener('click', touchPaste);

let filesQueued = false;
const queueFiles = () => {
  if (filesQueued) return;
  filesQueued = true;
  requestAnimationFrame(() => { filesQueued = false; showFiles(); });
};
files.addEventListener('change', queueFiles);
uploads.addEventListener('change', queueFiles);
// Rows are updated in place.
const fileRows = new Map();
const uploadRows = new Map();
function showFiles() {
  const list = files.list();
  filesOffered = list.length > 0 || uploads.enabled;
  ui.filesToggle.textContent = list.length ? `Files (${list.length})` : 'Files';
  if (!filesOffered) setFilesOpen(false);
  showEntries();
  ui.fromHost.hidden = list.length === 0;
  ui.toHost.hidden = !uploads.enabled;
  showRows(ui.fileList, fileRows, list, (f) => ({
    button: { offered: 'Save', receiving: 'Cancel', saved: 'Save again', failed: 'Save' }[f.state],
    progress: f.state === 'receiving' ? f.stored : null,
    failed: f.state === 'failed',
    info: fileInfo(f),
  }));
  showRows(ui.uploadList, uploadRows, uploads.list(), (u) => ({
    button: u.state === 'queued' || u.state === 'waiting' || u.state === 'sending' ? 'Cancel' : null,
    progress: u.state === 'sending' ? u.acked : null,
    failed: u.state === 'failed',
    info: uploadInfo(u),
  }));
}
function showRows(listEl, rows, items, view) {
  for (const [id, row] of rows) {
    if (!items.some((i) => i.id === id)) { row.li.remove(); rows.delete(id); }
  }
  for (const item of items) {
    let row = rows.get(item.id);
    if (!row) {
      const li = document.createElement('li');
      const name = Object.assign(document.createElement('span'), { className: 'name', textContent: item.name, title: item.name });
      const info = Object.assign(document.createElement('span'), { className: 'info' });
      const button = Object.assign(document.createElement('button'), { type: 'button' });
      button.dataset.id = String(item.id);
      const bar = document.createElement('progress');
      li.append(name, button, info, bar);
      listEl.append(li);
      row = { li, info, button, bar };
      rows.set(item.id, row);
    }
    const v = view(item);
    row.button.hidden = !v.button;
    row.button.textContent = v.button ?? '';
    row.bar.hidden = v.progress === null;
    row.bar.max = Math.max(item.size, 1);
    row.bar.value = v.progress ?? 0;
    row.info.classList.toggle('failed', v.failed);
    row.info.textContent = v.info;
  }
}
function rate(bytes, startedAt) {
  const secs = (performance.now() - startedAt) / 1000;
  return secs > 0.5 ? ` · ${formatSize(Math.round(bytes / secs))}/s` : '';
}
function fileInfo(f) {
  const size = formatSize(f.size);
  if (f.state === 'saved') return `Saved · ${size}`;
  if (f.state === 'failed') return f.error;
  if (f.state !== 'receiving') return size;
  return `${formatSize(f.stored)} of ${size}${rate(f.stored, f.startedAt)}`;
}
function uploadInfo(u) {
  const size = formatSize(u.size);
  if (u.state === 'saved') return `On the host as ${u.savedAs} · ${size}`;
  if (u.state === 'failed') return u.error;
  if (u.state === 'sending') return `${formatSize(u.acked)} of ${size}${rate(u.acked, u.startedAt)}`;
  return `${size} · waiting`;
}
ui.uploadPick.addEventListener('click', () => ui.uploadInput.click());
ui.uploadInput.addEventListener('change', () => {
  uploads.add(ui.uploadInput.files);
  ui.uploadInput.value = '';
});
ui.uploadList.addEventListener('click', (e) => {
  const button = e.target.closest('button[data-id]');
  if (button) uploads.cancel(Number(button.dataset.id));
});
// Dropping files anywhere on the page sends them, when the host takes them.
const dragsFiles = (e) => uploads.enabled && e.dataTransfer?.types.includes('Files');
document.addEventListener('dragover', (e) => {
  if (!dragsFiles(e)) return;
  e.preventDefault();
  e.dataTransfer.dropEffect = 'copy';
  document.body.classList.add('drop-target');
});
document.addEventListener('dragleave', (e) => { if (!e.relatedTarget) document.body.classList.remove('drop-target'); });
document.addEventListener('drop', (e) => {
  document.body.classList.remove('drop-target');
  if (!dragsFiles(e)) return;
  e.preventDefault();
  uploads.add(e.dataTransfer.files);
  setFilesOpen(true);
});
ui.fileList.addEventListener('click', (e) => {
  const button = e.target.closest('button[data-id]');
  if (!button) return;
  const id = Number(button.dataset.id);
  if (files.files.get(id)?.state === 'receiving') files.cancel(id);
  else files.save(id);
});

// Touch screens: the menu button's entries and the on-screen keyboard.
const softKeys = new SoftKeyboard({
  textarea: ui.kbdInput,
  keys: ui.keys,
  send: (usage, down) => input?.rel(P.key(usage, down)),
  sendText: typeText,
  onPaste: (text) => { clip.pushText(text); typeText(text); },
});
// A page the user has zoomed (touch only: a desktop trackpad zoom keeps the mouse working). Read at
// startup too, as a reload can keep the zoom.
function showPageZoom() {
  const zoomed = isTouch() && (window.visualViewport?.scale ?? 1) > 1.01;
  // A finger or button already down will not be seen coming up.
  if (zoomed && !pageZoomed()) input?.releaseAll();
  document.body.classList.toggle('page-zoomed', zoomed);
}
const markTouch = () => {
  document.body.classList.add('touch');
  showEntries();
  showMouseLabel();
  showPageZoom();
  showGestureCard();
};
if (coarse.matches) {
  placeControls();
  showConnected(false);
  showClipboardLabel();
  markTouch();
}
showPageZoom();
document.addEventListener('pointerdown', (e) => {
  if (e.pointerType !== 'touch') return;
  const first = !isTouch();
  markTouch();
  if (!first) return;
  // The menu button is there now.
  showStage();
  showWords();
}, { capture: true });
// A tablet that gets a mouse or loses it.
coarse.addEventListener('change', () => {
  const focused = document.activeElement;
  closePanels();
  placeControls();
  showConnected(document.body.classList.contains('connected'));
  showClipboardLabel();
  if (coarse.matches) markTouch();
  else showMouseLabel();
  showStage();
  showWords();
  // Moved, or gone with its toolbar or its panel.
  if (focused?.getClientRects().length) focused.focus({ preventScroll: true });
  else focusBack(ui.menuButton);
});

// Trackpad only (pad.js): the video, which stays empty, is the pad. Its gestures are input.js's.
const mouseButtons = new MouseButtons(
  (button, down) => input?.touchButton(button, down),
  (button, down) => ui.pad.querySelector(`[data-button="${button}"]`)?.classList.toggle('down', down),
);
const mediaTaps = new Taps();
// Until the first touch the pad says how it works.
let padTouched = false;
function showPad() {
  const on = padShown();
  const changed = document.body.classList.contains('pad') !== on;
  document.body.classList.toggle('pad', on);
  ui.padHint.hidden = !on || padTouched;
  for (const b of ui.pad.querySelectorAll('button')) b.disabled = retrying();
  // None has anything to work on.
  for (const el of [ui.autotune, ui.statsToggle, ui.mic]) el.disabled = on;
  if (!changed) return;
  // Nor has the second monitor's choice, which would go on showing the last picture's.
  if (on) fillSecond([], null);
  showMouseLabel();
  // Gliding if the button goes to or from where it waits (repark), as with a picture.
  placeMenu(canPark() && parked === hostThere());
}
ui.video.addEventListener('pointerdown', () => {
  if (padTouched || !padShown()) return;
  padTouched = true;
  showPad();
});
function pressMedia(name) {
  const usage = hidUsage(name);
  input?.tapKey(usage);
  // Another key ends a sticky Ctrl, Alt, Shift or Win.
  softKeys.keySent(usage, false);
}
ui.pad.addEventListener('pointerdown', (e) => {
  const button = e.target.closest('button');
  // The other mouse buttons press nothing, and a zoomed page moves under the finger.
  if (!button || e.button || pageZoomed()) return;
  const { media } = button.dataset;
  mediaTaps.start(e.pointerId, media ?? button.id, e.clientX, e.clientY);
  // Grey while reconnecting. It can be back before the finger lifts, which then presses nothing.
  if (button.disabled) mediaTaps.spend(e.pointerId);
  else if (!media) {
    // A mouse that slides off keeps holding it, as a finger does.
    button.setPointerCapture?.(e.pointerId);
    mouseButtons.press(Number(button.dataset.button), e.pointerId);
    input?.gestures.screenButton();
  }
});
document.addEventListener('pointerup', (e) => {
  mouseButtons.lift(e.pointerId);
  const key = mediaTaps.end(e.pointerId, e.clientX, e.clientY, performance.now());
  if (key && !key.startsWith('pad-')) pressMedia(key);
});
document.addEventListener('pointercancel', (e) => {
  mouseButtons.lift(e.pointerId);
  mediaTaps.cancel(e.pointerId);
});
// Also as the buttons go from under a finger that is still down.
ui.pad.addEventListener('lostpointercapture', (e) => {
  mouseButtons.lift(e.pointerId);
  mediaTaps.spend(e.pointerId);
});
// From a keyboard or a screen reader. A finger's has done its work.
ui.pad.addEventListener('click', (e) => {
  const button = e.target.closest('button');
  if (!button) return;
  const { media } = button.dataset;
  if (!mediaTaps.stands(media ?? button.id, performance.now())) return;
  if (media) {
    pressMedia(media);
    return;
  }
  const b = Number(button.dataset.button);
  mouseButtons.press(b, 'click');
  mouseButtons.release(b, 'click');
});
// As with the menu button: a finger that moves is not scrolling, and a long press is only that.
ui.pad.addEventListener('touchmove', (e) => { if (!pageZoomed()) e.preventDefault(); }, { passive: false });
ui.pad.addEventListener('contextmenu', (e) => e.preventDefault());

for (const el of [ui.menuButton, ui.menuHelp, ui.menu, ui.keys, ui.pad, ui.gestureCard]) {
  for (const ev of ['pointerdown', 'mousedown']) {
    el.addEventListener(ev, (e) => {
      // A menu of the browser's own needs its press.
      if (!e.target.closest('select') || press?.missed) e.preventDefault();
    });
  }
}
// Opens the keyboard on click, inside the tap's user activation.
ui.kbdToggle.addEventListener('click', () => softKeys.show());
ui.keysToggle.addEventListener('click', () => {
  ui.keys.hidden = !ui.keys.hidden;
  ui.keysToggle.setAttribute('aria-pressed', String(!ui.keys.hidden));
  if (ui.keys.hidden) softKeys.releaseSticky();
});

// Mobile: sound after a tap, screen kept on, recovery after the app was in the background.
function unmute() {
  if (!soundBlocked) return;
  soundBlocked = false;
  for (const v of [ui.video, ui.video2]) {
    v.muted = false;
    if (v.srcObject && v.paused) v.play().catch(() => {});
  }
}
for (const ev of ['pointerup', 'touchend', 'keydown']) document.addEventListener(ev, unmute, { capture: true });

async function keepAwake() {
  if (document.hidden || wakeLock || !navigator.wakeLock) return;
  try {
    wakeLock = await navigator.wakeLock.request('screen');
    wakeLock.addEventListener('release', () => { wakeLock = null; });
  } catch { /* refused or unsupported */ }
}

function releaseWakeLock() {
  wakeLock?.release().catch(() => {});
  wakeLock = null;
}

function resumed() {
  if (document.hidden) return;
  if (session && !session.closed) {
    for (const v of [ui.video, ui.video2]) if (v.srcObject && v.paused) v.play().catch(() => {});
    keepAwake();
  } else if (!userClosed && target && ui.addPc.hidden && ui.pair.hidden) {
    returning = true;
    connect();
  }
  repark();
}
document.addEventListener('visibilitychange', resumed);
window.addEventListener('pageshow', (e) => { if (e.persisted) resumed(); });
endOnPageClose(window, () => session);

// iOS keyboards cover the page instead of resizing it: fit the page to what is visible.
const vv = window.visualViewport;
if (vv) {
  const fit = () => {
    const covered = Math.abs(vv.scale - 1) < 0.01 && window.innerHeight - vv.height > 80;
    document.documentElement.style.setProperty('--app-height', covered ? `${Math.round(vv.height)}px` : '');
    if (covered && (window.scrollY || vv.offsetTop)) window.scrollTo(0, 0);
  };
  vv.addEventListener('resize', fit);
  vv.addEventListener('resize', showPageZoom);
  vv.addEventListener('scroll', fit);
}

// Saved PCs and the page's own host.

const isRemote = (t) => !!t && t.id !== hosts.LOCAL;
const remoteOf = (t) => (isRemote(t) ? { origin: t.origin, token: t.token } : undefined);
const localTarget = () => ({ id: hosts.LOCAL, origin: location.origin, token: null, name: hosts.localName() || hosts.hostLabel(location.origin) });

function pickTarget(id) {
  if (id === hosts.LOCAL) return localPaired ? localTarget() : null;
  return savedPcs.find((h) => h.id === id && h.token) ?? null;
}

function targets() {
  return [...(localPaired ? [localTarget()] : []), ...savedPcs.filter((h) => h.token)];
}

function defaultTarget() {
  return pickTarget(hosts.lastHost()) ?? targets()[0] ?? null;
}

function storePcs(list) {
  savedPcs = list;
  hosts.saveHosts(savedPcs);
}

function rememberName(t, name) {
  if (t.id === hosts.LOCAL) hosts.setLocalName(name);
  else storePcs(hosts.renameHost(savedPcs, t.id, name));
  t.name = name;
  renderPcs();
}

// By the PC's place in the list: it may have been forgotten or renamed since.
function rememberHostId(id, hostId) {
  if (id === hosts.LOCAL) {
    hosts.setLocalHostId(hostId);
    return;
  }
  const list = hosts.setHostId(savedPcs, id, hostId);
  if (list !== savedPcs) storePcs(list);
}

function renderPcs() {
  const list = targets();
  if (target && !list.some((t) => t.id === target.id)) target = null;
  ui.pcList.replaceChildren(...list.map((t) => {
    const li = document.createElement('li');
    if (target?.id === t.id) li.setAttribute('aria-current', 'true');
    const go = document.createElement('button');
    go.type = 'button';
    go.className = 'pc-connect';
    const name = document.createElement('b');
    name.textContent = t.name;
    const where = document.createElement('small');
    where.textContent = hosts.hostLabel(t.origin);
    go.append(name, where);
    go.addEventListener('click', () => connect(t));
    const pad = document.createElement('button');
    pad.type = 'button';
    pad.className = 'pc-pad';
    pad.textContent = 'Trackpad';
    pad.setAttribute('aria-label', `Use ${t.name} as trackpad`);
    pad.addEventListener('click', () => connect(t, true));
    li.append(go, pad);
    if (isRemote(t)) {
      const del = document.createElement('button');
      del.type = 'button';
      del.className = 'pc-remove';
      del.textContent = '×';
      del.title = `Forget ${t.name}`;
      del.setAttribute('aria-label', `Forget ${t.name}`);
      del.addEventListener('click', () => forgetPc(t));
      li.append(del);
    }
    return li;
  }));
  if (!localPaired && savedPcs.length) ui.pcList.append(localRow());
  ui.pcQuick.replaceChildren(...list.map((t) => {
    const o = document.createElement('option');
    o.value = t.id;
    o.textContent = t.name;
    return o;
  }));
  if (target) ui.pcQuick.value = target.id;
  ui.unpair.hidden = !target;
  showStage();
}

// The page's own PC while it is not one to connect to: not paired, or not known to be.
function localRow() {
  const name = hosts.localName() || hosts.hostLabel(location.origin);
  const li = document.createElement('li');
  const button = document.createElement('button');
  button.type = 'button';
  button.className = 'pc-connect';
  if (localSilent || localPaired === null) {
    const title = Object.assign(document.createElement('b'), { textContent: name });
    const state = Object.assign(document.createElement('small'), { textContent: localSilent ? 'Not reachable. Try again' : 'Checking…' });
    button.append(title, state);
    button.disabled = !localSilent;
    button.addEventListener('click', () => {
      button.disabled = true;
      state.textContent = 'Checking…';
      retryLocal();
    });
  } else {
    button.textContent = `Pair ${name}`;
    button.addEventListener('click', () => setPairForm(true));
  }
  li.append(button);
  return li;
}

async function retryLocal() {
  // With no PC chosen the stage is about this one, and follows the answer.
  if (!target) {
    await retryHost();
  } else {
    const asked = attempt;
    await checkPairing(() => asked === attempt);
  }
  // The row is redrawn also when the answer came too late to be used.
  renderPcs();
}

async function forgetPc(t) {
  if (!confirm(`Forget ${t.name}? You will need a new code from it to connect again.`)) return;
  if (target?.id === t.id) disconnect();
  const told = pairing.unpair(remoteOf(t));
  // Off this device's list whether or not the PC can be told.
  storePcs(hosts.removeHost(savedPcs, t.id));
  hosts.setUsedAsPad(t.id, false);
  if (target?.id === t.id) target = defaultTarget();
  renderPcs();
  await told.catch(() => sayStillTrusted(`Removed ${t.name} from this device, but couldn't reach it`, ''));
}

const sessionLive = () => !!session && !session.closed;

// An unpair the PC never confirmed.
function sayStillTrusted(what, again) {
  const text = `${what}: it still trusts this browser. ${again}`
    + 'On that PC, "Forget paired browsers..." on the web-stream app\'s Home tab removes all paired browsers, not only this one.';
  // It can arrive once the user has connected again: that session's state is not a failure.
  // Read out also when the last try ended the same way.
  ui.announce.textContent = '';
  say(text, { state: sessionLive() ? null : 'failed', aloud: true });
}

// After a failed connection: tells an unreachable PC from one that no longer knows this device.
async function recheck(t, failed, code, text) {
  let paired;
  try {
    ({ paired } = await pairing.getSession(remoteOf(t)));
  } catch {
    if (failed !== session) return;
    setStatus(`Can't reach ${t.name}`, 'failed', true);
    setPhase('unreachable');
    return;
  }
  // Disconnected, or connecting again, while the host was asked.
  if (failed !== session) return;
  if (!isRemote(t)) {
    showPairing(paired);
    if (paired) setPhase('failed', code, text);
    else if (savedPcs.length) {
      setStatus('Not paired', 'idle', true);
      setPhase('unpaired');
    }
  } else if (paired) {
    setPhase('failed', code, text);
  } else {
    storePcs(hosts.forgetToken(savedPcs, t.id));
    setPhase('idle');
    renderPcs();
    showAddPc(t.origin, `${t.name} no longer knows this device. Pair it again.`);
  }
}

// "Try again" when the page's own host never answered, so there is no PC to connect to yet.
async function retryHost() {
  const asked = attempt;
  const wanted = () => asked === attempt && ui.addPc.hidden;
  setPhase('checking');
  const paired = await checkPairing(wanted);
  if (paired && wanted()) connect(localTarget());
  else if (asked === attempt && connection.phase === 'checking') setPhase('idle');
}

ui.pcQuick.addEventListener('change', () => {
  const t = pickTarget(ui.pcQuick.value);
  if (!t || t.id === target?.id) return;
  switching = ui.menu.contains(ui.pcQuick);
  connect(t);
});

// Pairing this page's own host: the host sets an HttpOnly cookie once the code is confirmed.
let pairingId = null;

function setPairForm(on) {
  if (on) {
    // The form takes the keys, so no panel may stay open under it.
    closePanels();
    hideAddPc();
  }
  document.body.classList.toggle('unpaired', on);
  ui.pair.hidden = !on;
  formChanged();
  if (!on && connection.phase === 'unpaired') setPhase('idle');
  if (on) {
    leaveFullscreen();
    pairStep(false);
    setStatus('Not paired', 'idle', true);
    setPhase('unpaired');
    if (!ui.deviceName.value) ui.deviceName.value = pairing.defaultDeviceName();
  }
}

function showPairing(paired) {
  localPaired = paired;
  localSilent = false;
  if (!paired && target?.id === hosts.LOCAL) {
    disconnect();
    target = null;
  }
  setPairForm(!paired && savedPcs.length === 0);
  if (!target) target = defaultTarget();
  renderPcs();
}

// `wanted` turns false when the user has moved on while the host was asked.
async function checkPairing(wanted = () => true) {
  try {
    const s = await pairing.getSession();
    if (!wanted()) return false;
    showPairing(s.paired);
    return s.paired;
  } catch {
    if (wanted()) showHostSilent();
    return false;
  }
}

function showHostSilent() {
  // An earlier answer of the host's own still stands.
  localSilent = !localPaired;
  if (!target) target = defaultTarget();
  renderPcs();
  // With no PC to connect to, the stage says this itself.
  // A stream from another PC, started meanwhile, keeps its own status.
  if (!sessionLive()) setStatus('Host unreachable', 'failed', !target, isRemote(target));
  if (!target) setPhase('unreachable');
}

// A request can fail for a moment only, as while a phone's network or tunnel comes up, and without
// an answer there is neither a pairing form nor a connection. So the page's first question is asked
// again after these waits, and then no more: the PC may well be off.
const ASK_AGAIN_MS = [1000, 2000, 4000];
// Requests can also take seconds to fail, so none starts this long after the first one did.
const ASK_UNTIL_MS = 8000;

async function askAtOpening() {
  const over = () => firstAsk.signal.aborted;
  // A connection to another PC doesn't wait for this one.
  let waits = target && settings.autoconnect && !pairingLink ? [] : ASK_AGAIN_MS;
  const began = performance.now();
  for (let first = true; ; first = false) {
    try {
      const { paired } = await pairing.getSession();
      if (!over()) {
        showPairing(paired);
        return paired;
      }
      // The user has moved on, so this is for the list of PCs only, and not over a newer answer.
      if (localPaired === null) {
        localPaired = paired;
        localSilent = false;
      }
      renderPcs();
      return false;
    } catch (err) {
      // A request that was lost is worth another; a PC that stayed silent for the whole of one has had
      // its time. AbortError: see timeout() in pairing.js.
      if (/^(Timeout|Abort)Error$/.test(err.name) && !document.hidden) break;
    }
    if (over() || !waits.length) break;
    // Not for a page out of sight: its one more try comes whenever it is back.
    if (!document.hidden && performance.now() - began + waits[0] >= ASK_UNTIL_MS) break;
    if (first) {
      if (!target) setPhase('checking');
      renderPcs();
    }
    // A page out of sight stops asking, and has one more try when it is back.
    waits = await pauseAsking(waits[0]) ? waits.slice(1) : [];
    if (over()) break;
  }
  if (over()) {
    localSilent = localPaired === null;
    renderPcs();
  } else {
    showHostSilent();
  }
  return false;
}

// Resolves to true after `ms`, or to false once a page hidden meanwhile is shown again. Ends at once
// when the first question is over.
function pauseAsking(ms) {
  return new Promise((resolve) => {
    const done = new AbortController();
    let seen = true;
    const end = () => {
      clearTimeout(timer);
      done.abort();
      resolve(seen);
    };
    const timer = setTimeout(end, ms);
    const look = () => {
      if (!document.hidden) {
        if (!seen) end();
        return;
      }
      seen = false;
      clearTimeout(timer);
    };
    document.addEventListener('visibilitychange', look, { signal: done.signal });
    firstAsk.signal.addEventListener('abort', end, { signal: done.signal });
    look();
  });
}

// Marks the pairing form's next step: asking for a code, then sending it.
function pairStep(codeAsked) {
  ui.pairStart.classList.toggle('primary', !codeAsked);
  ui.pairConfirm.classList.toggle('primary', codeAsked);
}

// A pairing form's line under its buttons: an instruction, or what went wrong.
function formMessage(el, text, failed = false) {
  el.textContent = text;
  el.classList.toggle('failed', failed);
}

const unanswered = (err) => `Can't reach the PC. Check that it is on and that this device is on the same network or tunnel, then try again. (${err.message})`;

ui.pairStart.addEventListener('click', async () => {
  formMessage(ui.pairMsg, '');
  try {
    const r = await pairing.startPairing(ui.deviceName.value.trim() || pairing.defaultDeviceName());
    pairingId = r.pairingId;
    ui.pairCode.disabled = false;
    ui.pairConfirm.disabled = false;
    ui.pairCode.value = '';
    pairStep(true);
    ui.pairCode.focus();
    formMessage(ui.pairMsg, `Enter the code shown on the host (valid ${r.expiresIn ?? 120} s).`);
  } catch (err) {
    formMessage(ui.pairMsg, err instanceof TypeError ? unanswered(err) : err.message, true);
  }
});

ui.pair.addEventListener('submit', async (e) => {
  e.preventDefault();
  if (!pairingId) return;
  try {
    await pairing.confirmPairing(pairingId, ui.pairCode.value.trim());
    pairingId = null;
    ui.pairCode.disabled = true;
    ui.pairConfirm.disabled = true;
    formMessage(ui.pairMsg, '');
    target = localTarget();
    showPairing(true);
    connect(localTarget());
  } catch (err) {
    formMessage(ui.pairMsg, err instanceof TypeError ? unanswered(err) : err.message, true);
  }
});

ui.unpair.addEventListener('click', async () => {
  if (isRemote(target)) {
    forgetPc(target);
    return;
  }
  if (!confirm('Unpair this browser? You will need a new code from the host to connect again.')) return;
  const name = pcName();
  disconnect();
  try {
    await pairing.unpair();
  } catch {
    // The panel would cover the message, unless the user has moved on to a session.
    if (!sessionLive()) setSettingsOpen(false);
    sayStillTrusted(`Couldn't reach ${name}`, 'Try Unpair again. ');
    return;
  }
  hosts.setUsedAsPad(hosts.LOCAL, false);
  showPairing(false);
});

ui.pairOther.addEventListener('click', () => showAddPc());

async function pairFromLink(link) {
  try {
    await pairing.pairWithLink(link, ui.deviceName.value.trim() || pairing.defaultDeviceName());
    target = localTarget();
    showPairing(true);
    return true;
  } catch (err) {
    if (!(err instanceof TypeError)) formMessage(ui.pairMsg, err.message, true);
    return false;
  }
}

// Adding another PC: pairs with it from this page and keeps its device token.
let adding = null;

function showAddPc(address = '', message = '') {
  firstAsk.abort();
  // The stage has nothing to wait for when the form goes.
  if (connection.phase === 'checking') setPhase('idle');
  leaveFullscreen();
  setPairForm(false);
  closePanels();
  document.body.classList.add('adding');
  ui.addPc.hidden = false;
  formChanged();
  ui.addAddress.value = address ? hosts.hostLabel(address) : ui.addAddress.value;
  if (!ui.addDeviceName.value) ui.addDeviceName.value = pairing.defaultDeviceName();
  formMessage(ui.addMsg, message, true);
  ui.addTrust.hidden = true;
  resetAddCode();
  ui.addAddress.focus();
}

function hideAddPc() {
  document.body.classList.remove('adding');
  ui.addPc.hidden = true;
  adding = null;
  formChanged();
}

function resetAddCode() {
  adding = null;
  ui.addCode.value = '';
  ui.addCode.disabled = true;
  ui.addConfirm.disabled = true;
  addStep(false);
  syncAddStart();
}

function addStep(codeAsked) {
  ui.addStart.classList.toggle('primary', !codeAsked);
  ui.addConfirm.classList.toggle('primary', codeAsked);
}

function syncAddStart() {
  ui.addStart.textContent = hosts.parseTarget(ui.addAddress.value)?.link ? 'Pair with link' : 'Request code';
}

function showTrust(origin) {
  ui.addTrustHost.textContent = hosts.hostLabel(origin);
  ui.addTrustCa.href = `${origin}/ca.crt`;
  ui.addTrustOpen.href = `${origin}/`;
  ui.addTrust.hidden = false;
}

function addFailed(err, origin) {
  if (err instanceof TypeError) {
    formMessage(ui.addMsg, '');
    showTrust(origin);
  } else {
    formMessage(ui.addMsg, err.message, true);
  }
}

async function finishAdd(origin, token) {
  const [list, entry] = hosts.upsertHost(savedPcs, { origin, token });
  storePcs(list);
  hideAddPc();
  if (!localPaired && !savedPcs.some((h) => h.id !== entry.id)) setPairForm(false);
  await connect(entry);
}

ui.addAddress.addEventListener('input', () => {
  ui.addTrust.hidden = true;
  resetAddCode();
});

ui.addStart.addEventListener('click', async () => {
  formMessage(ui.addMsg, '');
  ui.addTrust.hidden = true;
  const t = hosts.parseTarget(ui.addAddress.value);
  if (!t) {
    formMessage(ui.addMsg, 'That is not an address. Type it as shown in the PC\'s web-stream window, like 192.168.1.20:8443.', true);
    return;
  }
  const name = ui.addDeviceName.value.trim() || pairing.defaultDeviceName();
  if (t.origin === location.origin) {
    hideAddPc();
    if (t.link) await pairFromLink(t.link).then((ok) => ok && connect(localTarget()));
    else setPairForm(true);
    return;
  }
  try {
    if (t.link) {
      const token = await pairing.pairWithLink(t.link, name, { origin: t.origin });
      await finishAdd(t.origin, token);
      return;
    }
    const r = await pairing.startPairing(name, { origin: t.origin });
    adding = { origin: t.origin, pairingId: r.pairingId };
    ui.addCode.disabled = false;
    ui.addConfirm.disabled = false;
    addStep(true);
    ui.addCode.focus();
    formMessage(ui.addMsg, `Enter the code shown on ${hosts.hostLabel(t.origin)} (valid ${r.expiresIn ?? 120} s).`);
  } catch (err) {
    addFailed(err, t.origin);
  }
});

ui.addPc.addEventListener('submit', async (e) => {
  e.preventDefault();
  if (!adding) {
    ui.addStart.click();
    return;
  }
  const { origin, pairingId: id } = adding;
  try {
    const token = await pairing.confirmPairing(id, ui.addCode.value.trim(), { origin });
    await finishAdd(origin, token);
  } catch (err) {
    addFailed(err, origin);
  }
});

ui.addCancel.addEventListener('click', () => {
  hideAddPc();
  if (!localPaired && !savedPcs.length) checkPairing();
});

ui.pcAdd.addEventListener('click', () => showAddPc());

if ('serviceWorker' in navigator && window.isSecureContext) {
  navigator.serviceWorker.register('sw.js').catch(() => {});
}
navigator.storage?.persist?.().catch(() => {});

target = pickTarget(hosts.lastHost());
askAtOpening().then(async (paired) => {
  // The user connected, cancelled or went to add a PC while the page was still asking.
  const over = () => firstAsk.signal.aborted;
  if (!paired && pairingLink === '') {
    formMessage(ui.pairMsg, 'That pairing link was damaged. Scan the QR code on the host again.', true);
  }
  if (!paired && pairingLink && !over()) {
    // Not "checking" for as long as this takes.
    if (connection.phase === 'checking') setPhase('idle');
    paired = await pairFromLink(pairingLink);
  }
  if (!target) target = defaultTarget();
  renderPcs();
  if (over()) return;
  if (pairingLink && paired) connect(localTarget());
  else if (target && settings.autoconnect) connect();
  else if (connection.phase === 'checking') setPhase('idle');
});

// The end of the startup, for guard.js. Keep it last.
window.wsStarted = true;
