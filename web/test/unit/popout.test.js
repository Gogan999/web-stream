import test from 'node:test';
import assert from 'node:assert/strict';
import { openPopout } from '../../js/popout.js';
import { replaceGlobals, settled } from '../lib/fake-clock.js';
import { FakeWindow } from '../lib/fake-dom.js';

// A page that popped its second monitor out: its input, which logs what reaches it, and the window.
function popOut(t) {
  const page = new FakeWindow();
  t.after(replaceGlobals({ window: page }));
  const log = [];
  const input = { locked: false, mode: 'absolute', stageFocused: false, releaseAll: () => log.push('release') };
  for (const name of ['onMouseDown', 'onMouseUp', 'onMouseMove']) input[name] = () => log.push(name);
  input.onWheel = (e) => {
    e.preventDefault();
    log.push('onWheel');
  };
  input.onKey = (e, down) => log.push(`${e.code} ${down ? 'down' : 'up'}`);
  let closes = 0;
  const popout = openPopout({ input, onClose: () => { closes++; } });
  // What was logged since the last call.
  const took = () => log.splice(0);
  return { page, popout, input, took, win: page.popups[0], doc: page.popups[0].document, closes: () => closes };
}

test('a blocked pop-up is reported, not half set up', (t) => {
  const page = new FakeWindow();
  page.popupsBlocked = true;
  t.after(replaceGlobals({ window: page }));
  assert.equal(openPopout({ input: {}, onClose: () => assert.fail('nothing was open') }), null);
});

test('it asks for a window of its own, and for the same one every time', (t) => {
  const { page } = popOut(t);
  assert.equal(page.opens.length, 1);
  const [{ url, name, features }] = page.opens;
  assert.equal(url, '');
  assert.equal(name, 'ws-second-monitor', 'without a name every open makes another window');
  assert.match(features, /^popup=yes,width=\d+,height=\d+$/, 'without these it is a tab');
});

test('the window holds the video with the pointer drawn over it, hidden until there is one', (t) => {
  const { popout, doc } = popOut(t);
  assert.equal(doc.title, 'web-stream: second monitor');
  assert.ok(doc.body.contains(popout.video) && doc.body.contains(popout.overlay));
  assert.equal(popout.video.autoplay, true);
  assert.equal(popout.overlay.hidden, true);
  assert.equal(popout.overlay.style.pointerEvents, 'none');
});

test('the mouse goes to the host over the video, and from anywhere while captured', (t) => {
  const { popout, input, took, doc } = popOut(t);
  for (const type of ['mousedown', 'mousemove', 'mouseup', 'wheel']) popout.video.fire(type);
  assert.deepEqual(took(), ['onMouseDown', 'onMouseMove', 'onMouseUp', 'onWheel']);
  for (const type of ['mousedown', 'mousemove', 'mouseup', 'wheel']) doc.body.fire(type);
  assert.deepEqual(took(), [], 'the black bars around it');
  input.locked = true;
  doc.body.fire('mousedown');
  assert.deepEqual(took(), ['onMouseDown']);
  assert.equal(popout.video.fire('contextmenu').defaultPrevented, true);
  assert.equal(popout.video.fire('wheel').defaultPrevented, true, 'Ctrl+wheel must not zoom the window');
});

test('keys go to the host from this window too', (t) => {
  const { win, doc, took } = popOut(t);
  win.fire('keydown', { code: 'KeyA' });
  win.fire('keyup', { code: 'KeyA' });
  assert.deepEqual(took(), ['KeyA down', 'KeyA up']);
  // Before anything in the window can take them.
  for (const type of ['keydown', 'keyup']) doc.body.addEventListener(type, (e) => e.stopPropagation());
  doc.body.fire('keydown', { code: 'KeyB' });
  doc.body.fire('keyup', { code: 'KeyB' });
  assert.deepEqual(took(), ['KeyB down', 'KeyB up']);
});

test('nothing stays held when the pointer or the focus leaves', (t) => {
  const { win, doc, input, took } = popOut(t);
  doc.documentElement.fire('mouseenter');
  assert.equal(input.stageFocused, true);
  doc.documentElement.fire('mouseleave');
  assert.equal(input.stageFocused, false);
  assert.deepEqual(took(), ['release']);
  // A captured mouse can't leave: the event says nothing.
  input.mode = 'relative';
  doc.documentElement.fire('mouseleave');
  assert.deepEqual(took(), []);
  win.fire('blur');
  assert.deepEqual(took(), ['release']);
  input.locked = true;
  doc.fire('pointerlockchange');
  assert.deepEqual(took(), [], 'captured');
  input.locked = false;
  doc.fire('pointerlockchange');
  assert.deepEqual(took(), ['release'], 'let go');
});

test('a double-click goes fullscreen and back', async (t) => {
  const { popout, doc } = popOut(t);
  popout.video.fire('dblclick');
  await settled();
  assert.ok(doc.fullscreenElement === doc.documentElement);
  popout.video.fire('dblclick');
  await settled();
  assert.equal(doc.fullscreenElement, null);
  doc.fullscreenRefused = true;
  popout.video.fire('dblclick');
  await settled();
  assert.equal(doc.fullscreenElement, null);
});

test('closing takes the window away once and stops listening', (t) => {
  const { popout, win, took, closes } = popOut(t);
  popout.close();
  popout.close();
  assert.equal(win.closed, true);
  assert.equal(closes(), 1);
  win.fire('keydown', { code: 'KeyA' });
  popout.video.fire('mousedown');
  assert.deepEqual(took(), []);
});

test('a window the user closes says so, once', (t) => {
  const { popout, win, closes } = popOut(t);
  win.close();
  popout.close();
  assert.equal(closes(), 1);
});
