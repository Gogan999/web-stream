import test from 'node:test';
import assert from 'node:assert/strict';
import { CursorView, cssCursor, decodeImage, overlayBox } from '../../js/cursor.js';
import { replaceGlobals, useFakeClock } from '../lib/fake-clock.js';
import { FakeImageData, FakeResizeObserver, FakeWindow } from '../lib/fake-dom.js';

test('standard shapes use the browser cursor; others the host image', () => {
  assert.equal(cssCursor('nwse-resize', null), 'nwse-resize');
  assert.equal(cssCursor('none', null), 'none');
  const image = { url: 'data:image/png;base64,AA', width: 32, height: 32, hotX: 3, hotY: 4 };
  assert.equal(cssCursor('ew-resize', image), 'ew-resize');
  assert.equal(cssCursor('custom', image), 'url("data:image/png;base64,AA") 3 4, default');
  assert.equal(cssCursor('custom', null), 'default');
  assert.equal(cssCursor('custom', { ...image, width: 200 }), 'default', 'too big for a CSS cursor');
  assert.equal(cssCursor('url(x)', null), 'default', 'unknown kinds are not passed to CSS');
});

test('cursor images are checked before use', () => {
  const rgba = Buffer.from([1, 2, 3, 4]).toString('base64');
  const img = decodeImage({ width: 1, height: 1, hotX: 0, hotY: 0, rgba });
  assert.deepEqual([...img.rgba], [1, 2, 3, 4]);
  assert.equal(decodeImage({ width: 2, height: 1, hotX: 0, hotY: 0, rgba }), null, 'wrong length');
  assert.equal(decodeImage({ width: 1, height: 1, hotX: 1, hotY: 0, rgba }), null, 'hotspot outside');
  assert.equal(decodeImage({ width: 1, height: 1, hotX: 0, hotY: 0, rgba: '!!' }), null, 'not base64');
  assert.equal(decodeImage({ width: 129, height: 1, hotX: 0, hotY: 0, rgba }), null, 'too big');
});

test('overlay sits at the host position, scaled with the picture', () => {
  const image = { width: 32, height: 32, hotX: 0, hotY: 0 };
  const display = { width: 3840, height: 2160 };
  // 1920x1080 stream of a 4K display in a 1000x1000 box: picture 1000x562.5, top bar 218.75.
  const box = overlayBox({ x: 1920, y: 1080 }, image, display, { width: 1000, height: 1000 }, 1920, 1080);
  assert.ok(Math.abs(box.left - 500) < 1e-9 && Math.abs(box.top - 500) < 1e-9);
  assert.ok(Math.abs(box.width - 32 * 1000 / 3840) < 1e-9);
  // The hotspot lands on the position.
  const hot = overlayBox({ x: 0, y: 0 }, { ...image, hotX: 10, hotY: 10 }, display, { width: 1000, height: 1000 }, 1920, 1080);
  assert.ok(hot.left < 0 && hot.top < 218.75);
  assert.equal(overlayBox({ x: -1, y: 5 }, image, display, { width: 1000, height: 1000 }, 1920, 1080), null, 'on another display');
  assert.equal(overlayBox({ x: 5, y: 5 }, null, display, { width: 1000, height: 1000 }, 1920, 1080), null);
});

test('drawn positions are reported as the host sent them, now and then, and only when shown', (t) => {
  let now = 1000;
  let frame = null;
  t.mock.method(performance, 'now', () => now);
  const globals = {
    ResizeObserver: class { observe() {} disconnect() {} },
    requestAnimationFrame: (cb) => { frame = cb; return 1; },
    cancelAnimationFrame() {},
  };
  const kept = Object.keys(globals).map((k) => [k, Object.getOwnPropertyDescriptor(globalThis, k)]);
  Object.assign(globalThis, globals);
  t.after(() => kept.forEach(([k, d]) => (d ? Object.defineProperty(globalThis, k, d) : delete globalThis[k])));

  const drawn = [];
  const video = {
    addEventListener() {}, style: {}, clientWidth: 1920, clientHeight: 1080, videoWidth: 1920, videoHeight: 1080,
    offsetLeft: 0, offsetTop: 0,
  };
  const overlay = { style: {}, getAttribute: () => 'data:', hidden: true };
  const view = new CursorView({
    video, overlay, displaySize: () => ({ width: 1920, height: 1080 }), shift: () => ({ x: -100, y: 0 }), onDrawn: (d) => drawn.push(d),
  });
  view.images.set(1, { url: 'data:', width: 32, height: 32, hotX: 0, hotY: 0 });
  // Moves the pointer, and runs the frame it asked for `wait` ms later.
  const move = (x, wait) => {
    view.onControl({ type: 'cursorPosition', x, y: 50 });
    now += wait;
    frame();
  };
  view.onControl({ type: 'cursorShape', kind: 'custom', id: 1 });
  move(300, 4);
  assert.deepEqual(drawn, [{ x: 300, y: 50, recvToDrawMs: 4 }]);
  move(301, 5);
  assert.equal(drawn.length, 1, 'too soon after the last');
  now += 100;
  view.schedule();
  frame();
  assert.equal(drawn.length, 1, 'nothing new was drawn');
  move(50, 5);
  assert.equal(drawn.length, 1, 'off the display');
  move(302, 6);
  assert.deepEqual(drawn[1], { x: 302, y: 50, recvToDrawMs: 6 });
});

// A 2x2 picture whose hotspot is its top right pixel.
const rgba = Buffer.alloc(16, 255).toString('base64');
const arrow = { width: 2, height: 2, hotX: 1, hotY: 0, rgba };
const ARROW_URL = 'data:image/png,2x2';

// A view of a 1920x1080 display, streamed at its own size and shown at half of it.
function openView(t, options = {}) {
  const clock = useFakeClock(t);
  const { document } = new FakeWindow();
  t.after(replaceGlobals({ document, ImageData: FakeImageData, ResizeObserver: FakeResizeObserver }));
  const video = document.createElement('video');
  Object.assign(video, { videoWidth: 1920, videoHeight: 1080, clientWidth: 960, clientHeight: 540 });
  const overlay = document.createElement('img');
  const view = new CursorView({ video, overlay, displaySize: () => ({ width: 1920, height: 1080 }), ...options });
  const shape = (kind, id, image) => view.onControl({ type: 'cursorShape', kind, id, image });
  const at = (x, y) => view.onControl({ type: 'cursorPosition', x, y });
  // The next frame is drawn.
  const drawn = () => clock.advance(16);
  return { view, video, overlay, shape, at, drawn, clock };
}

test('in desktop mode the browser shows the host shape and nothing is drawn over the video', async (t) => {
  const { view, video, overlay, shape, at, drawn } = openView(t);
  view.setMode('absolute');
  shape('text', 1);
  at(100, 50);
  assert.equal(video.style.cursor, undefined, 'drawn once a frame, not per message');
  await drawn();
  assert.equal(video.style.cursor, 'text');
  assert.equal(overlay.hidden, true);
  shape('custom', 7, arrow);
  await drawn();
  assert.equal(video.style.cursor, `url("${ARROW_URL}") 1 0, default`);
  // The host sends each picture once and only its id after that.
  shape('pointer', 2);
  shape('custom', 7);
  await drawn();
  assert.equal(video.style.cursor, `url("${ARROW_URL}") 1 0, default`);
});

test('in game mode the pointer is drawn with its hotspot on the host position', async (t) => {
  const placed = [];
  const { video, overlay, shape, at, drawn } = openView(t, { onPlace: (x, y) => placed.push([x, y]) });
  video.offsetLeft = 10;
  shape('default', 7, arrow);
  at(100, 50);
  await drawn();
  assert.equal(video.style.cursor, '');
  assert.equal(overlay.src, ARROW_URL);
  assert.equal(overlay.hidden, false);
  assert.deepEqual([overlay.style.width, overlay.style.height], ['1px', '1px']);
  assert.equal(overlay.style.transform, 'translate(59.5px, 25px)');
  assert.deepEqual(placed, [[60, 25]], 'zoom follows the hotspot, not the corner');
});

test('no pointer is drawn while the host hides it or it is on another display', async (t) => {
  const { overlay, shape, at, drawn } = openView(t);
  shape('default', 7, arrow);
  at(100, 50);
  await drawn();
  assert.equal(overlay.hidden, false);
  shape('none', 7);
  await drawn();
  assert.equal(overlay.hidden, true);
  shape('default', 7);
  at(-5, 50);
  await drawn();
  assert.equal(overlay.hidden, true);
});

test("the second monitor's view shifts positions to its own display", async (t) => {
  const { overlay, shape, at, drawn } = openView(t, { shift: () => ({ x: -1920, y: 0 }) });
  shape('default', 7, arrow);
  at(100, 50);
  await drawn();
  assert.equal(overlay.hidden, true, 'still on the first monitor');
  at(2020, 50);
  await drawn();
  assert.equal(overlay.style.transform, 'translate(49.5px, 25px)');
});

test('messages it cannot use are taken without effect; others are left to the page', async (t) => {
  const { view, overlay, shape, at, drawn } = openView(t);
  shape('default', 7, arrow);
  at(100, 50);
  assert.equal(at('left', 50), true);
  assert.equal(shape('default', 7, { ...arrow, width: 3 }), true);
  await drawn();
  assert.equal(overlay.style.transform, 'translate(49.5px, 25px)');
  assert.equal(view.onControl({ type: 'displays' }), false);
  // Neither a kind nor an id: the ordinary arrow.
  view.setMode('absolute');
  shape(5, 'x');
  await drawn();
  assert.equal(view.video.style.cursor, 'default');
});

test('a changed box or stream size redraws, until the view stops', async (t) => {
  const { view, video, overlay, shape, at, drawn, clock } = openView(t);
  shape('default', 7, arrow);
  at(100, 50);
  await drawn();
  video.clientWidth = 1920;
  video.clientHeight = 1080;
  FakeResizeObserver.resized(video);
  await drawn();
  assert.equal(overlay.style.transform, 'translate(99px, 50px)');
  Object.assign(video, { videoWidth: 960, videoHeight: 540, clientWidth: 960, clientHeight: 540 });
  video.fire('resize');
  await drawn();
  assert.equal(overlay.style.transform, 'translate(49.5px, 25px)');
  at(200, 50);
  view.stop();
  assert.equal(overlay.hidden, true);
  assert.equal(clock.timers.size, 0, 'no frame is left waiting');
  FakeResizeObserver.resized(video);
  assert.equal(clock.timers.size, 0);
});

test('cursor images do not pile up: the oldest goes', async (t) => {
  const { view, video, shape, drawn } = openView(t);
  view.setMode('absolute');
  for (let id = 0; id <= 256; id++) shape('custom', id, arrow);
  assert.equal(view.images.size, 256);
  shape('custom', 0);
  await drawn();
  assert.equal(video.style.cursor, 'default');
  shape('custom', 1);
  await drawn();
  assert.match(video.style.cursor, /^url/);
});
