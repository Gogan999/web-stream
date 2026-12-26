// Just enough of a DOM to run the page's own code in Node: a tree parsed from HTML, events that
// capture and bubble, focus, menus, video and canvas stubs, fullscreen and pointer lock. No layout and
// no CSS: every box has the size a test gives it, and only `hidden` hides. What depends on either
// is for the e2e tests.

const VOID_TAGS = new Set(['meta', 'link', 'input', 'img', 'br']);
const BOOLEAN = new Set(['hidden', 'disabled', 'checked']);
const REFLECTED = new Set(['id', 'value', 'type', 'title', 'src', 'href']);
const NOT_BUBBLING = new Set(['focus', 'blur', 'mouseenter', 'mouseleave', 'playing', 'emptied', 'resize', 'scroll', 'pagehide', 'pageshow']);
// Browsers take listeners for these on the window, the document, <html> or <body> as passive
// unless told otherwise.
const PASSIVE = new Set(['wheel', 'touchstart', 'touchmove']);
const EMPTY_PAGE = '<html><head></head><body></body></html>';

const datasetKey = (name) => name.slice('data-'.length).replace(/-(.)/g, (_, c) => c.toUpperCase());

// Anything with listeners. Node's EventTarget knows no parents, so nothing would bubble.
export class FakeTarget {
  constructor(parent = null) {
    this.parentNode = parent;
    this.listeners = [];
  }

  addEventListener(type, fn, options = {}) {
    const { capture = false, once = false, signal = null, passive = PASSIVE.has(type) && this.wholePage } =
      typeof options === 'object' ? options : { capture: options };
    this.listeners.push({ type, fn, capture, once, signal, passive });
  }

  get wholePage() { return true; }

  dispatchEvent(event) {
    let stopped = false;
    Object.defineProperty(event, 'target', { configurable: true, value: this });
    Object.defineProperty(event, 'stopPropagation', { configurable: true, value: () => { stopped = true; } });
    let ended = false;
    Object.defineProperty(event, 'stopImmediatePropagation', { configurable: true, value: () => { stopped = ended = true; } });
    const path = [];
    for (let node = this; node; node = node.parentNode) path.push(node);
    const steps = [
      ...path.toReversed().map((node) => [node, true]),
      ...(event.bubbles ? path : [this]).map((node) => [node, false]),
    ];
    for (const [node, capture] of steps) {
      if (stopped) break;
      node.hear(event, capture, () => ended);
    }
    return !event.defaultPrevented;
  }

  hear(event, capture, ended) {
    for (const l of [...this.listeners]) {
      if (ended()) break;
      if (l.type !== event.type || l.capture !== capture || l.signal?.aborted) continue;
      if (l.once) this.listeners.splice(this.listeners.indexOf(l), 1);
      // A passive listener can't keep the browser from scrolling or zooming.
      if (l.passive) Object.defineProperty(event, 'preventDefault', { configurable: true, value: () => {} });
      l.fn.call(this, event);
      if (l.passive) delete event.preventDefault;
    }
  }

  // Sends an event with these properties, as the browser would, and returns it.
  fire(type, properties = {}) {
    const event = Object.assign(new Event(type, { bubbles: !NOT_BUBBLING.has(type), cancelable: true }), properties);
    this.dispatchEvent(event);
    return event;
  }
}

class ClassList extends Set {
  add(...names) {
    for (const name of names) super.add(name);
    return this;
  }

  remove(...names) {
    for (const name of names) this.delete(name);
  }

  contains(name) {
    return this.has(name);
  }

  toggle(name, on = !this.has(name)) {
    if (on) this.add(name);
    else this.delete(name);
    return on;
  }
}

export class FakeElement extends FakeTarget {
  constructor(tag, ownerDocument) {
    super();
    this.tagName = tag.toUpperCase();
    this.ownerDocument = ownerDocument;
    this.attributes = new Map();
    this.childNodes = []; // elements and strings
    this.classList = new ClassList();
    this.dataset = {};
    this.style = { setProperty(name, value) { this[name] = value; } };
    this.id = '';
    this.title = '';
    this.value = '';
    this.hidden = false;
    this.disabled = false;
    this.checked = false;
    Object.assign(this, { clientWidth: 1280, clientHeight: 720, offsetLeft: 0, offsetTop: 0, offsetHeight: 40, scrollTop: 0, scrollHeight: 720 });
    if (tag === 'video') Object.assign(this, { videoWidth: 0, videoHeight: 0, paused: true, muted: false, srcObject: null, autoplayBlocked: false });
  }

  get wholePage() { return this === this.ownerDocument.documentElement || this === this.ownerDocument.body; }

  get className() { return [...this.classList].join(' '); }
  set className(names) {
    this.classList.clear();
    this.classList.add(...String(names).split(/\s+/).filter(Boolean));
  }

  get src() { return this.getAttribute('src') ?? ''; }
  set src(url) { this.attributes.set('src', String(url)); }

  get children() { return this.childNodes.filter((n) => typeof n !== 'string'); }

  get textContent() { return this.childNodes.map((n) => (typeof n === 'string' ? n : n.textContent)).join(''); }
  set textContent(text) { this.replaceChildren(...(text == null || text === '' ? [] : [String(text)])); }

  getAttribute(name) {
    if (name.startsWith('data-')) return this.dataset[datasetKey(name)] ?? null;
    return this.attributes.get(name) ?? null;
  }

  setAttribute(name, value) {
    if (name.startsWith('data-')) this.dataset[datasetKey(name)] = String(value);
    else if (BOOLEAN.has(name)) this[name] = true;
    else if (name === 'class') this.className = value;
    else this.attributes.set(name, String(value));
    if (REFLECTED.has(name)) this[name] = value;
  }

  toggleAttribute(name, on) {
    if (on) this.setAttribute(name, '');
    else if (name.startsWith('data-')) delete this.dataset[datasetKey(name)];
    else this.attributes.delete(name);
  }

  append(...nodes) {
    for (const node of nodes) {
      if (typeof node !== 'string') {
        node.remove();
        node.parentNode = this;
      }
      this.childNodes.push(node);
    }
  }

  remove() {
    const siblings = this.parentNode?.childNodes;
    if (siblings) siblings.splice(siblings.indexOf(this), 1);
    this.parentNode = null;
  }

  after(node) {
    node.remove();
    const siblings = this.parentNode.childNodes;
    siblings.splice(siblings.indexOf(this) + 1, 0, node);
    node.parentNode = this.parentNode;
  }

  replaceChildren(...nodes) {
    for (const child of this.children) child.parentNode = null;
    this.childNodes = [];
    this.append(...nodes);
  }

  cloneNode() {
    const copy = this.ownerDocument.createElement(this.tagName.toLowerCase());
    copy.value = this.value;
    copy.append(...this.childNodes.map((n) => (typeof n === 'string' ? n : n.cloneNode())));
    return copy;
  }

  contains(node) {
    for (let n = node; n; n = n.parentNode) if (n === this) return true;
    return false;
  }

  // Lists of tag, #id, .class and [attribute] tests; anything else (:hover) matches nothing.
  matches(selector) {
    return selector.split(',').some((one) => {
      const parts = one.trim().match(/^[a-z][a-z0-9]*|#[\w-]+|\.[\w-]+|\[[\w-]+(?:="[^"]*")?\]/g) ?? [];
      return parts.join('') === one.trim() && parts.every((part) => {
        if (part[0] === '#') return this.id === part.slice(1);
        if (part[0] === '.') return this.classList.has(part.slice(1));
        if (part[0] !== '[') return this.tagName === part.toUpperCase();
        const [, name, value] = /^\[([\w-]+)(?:="([^"]*)")?\]$/.exec(part);
        const own = this.getAttribute(name);
        return own !== null && (value === undefined || own === value);
      });
    });
  }

  closest(selector) {
    for (let n = this; n instanceof FakeElement; n = n.parentNode) if (n.matches(selector)) return n;
    return null;
  }

  querySelectorAll(selector) {
    return this.children.flatMap((c) => [...(c.matches(selector) ? [c] : []), ...c.querySelectorAll(selector)]);
  }

  querySelector(selector) {
    return this.querySelectorAll(selector)[0] ?? null;
  }

  getClientRects() {
    for (let n = this; n; n = n.parentNode) if (n.hidden && n instanceof FakeElement) return [];
    return [this.getBoundingClientRect()];
  }

  getBoundingClientRect() {
    return { left: 0, top: 0, width: this.clientWidth, height: this.clientHeight };
  }

  focus() {
    const doc = this.ownerDocument;
    if (doc.activeElement === this || this.disabled || !this.getClientRects().length) return;
    const old = doc.activeElement;
    doc.activeElement = this;
    old?.fire('blur');
    this.fire('focus');
  }

  blur() {
    const doc = this.ownerDocument;
    if (doc.activeElement !== this) return;
    doc.activeElement = doc.body;
    this.fire('blur');
  }

  click() {
    if (this.disabled) return;
    if (this.tagName === 'A' && this.download) this.ownerDocument.downloads.push({ href: this.href, name: this.download });
    this.fire('click');
  }

  setSelectionRange(start, end) {
    this.selectionStart = start;
    this.selectionEnd = end;
  }

  // `autoplayBlocked` refuses sound without a tap, as phones do.
  async play() {
    if (this.autoplayBlocked && !this.muted) throw new Error('NotAllowedError');
    this.paused = false;
  }

  async requestPointerLock() {
    this.ownerDocument.pointerLockElement = this;
    this.ownerDocument.fire('pointerlockchange');
  }

  async requestFullscreen() {
    const doc = this.ownerDocument;
    if (doc.fullscreenRefused) throw new TypeError('Fullscreen request denied');
    doc.fullscreenElement = this;
    doc.fire('fullscreenchange');
  }

  // Canvas: the picture's size is all a test can tell from the URL.
  getContext() {
    return { putImageData() {} };
  }

  toDataURL(type) {
    return `data:${type},${this.width}x${this.height}`;
  }
}

// A menu always has one of its options chosen, unless it was set to a value it doesn't list.
class FakeSelect extends FakeElement {
  chosen = null;

  get options() { return this.children; }

  get value() { return this.chosen?.value ?? ''; }
  set value(value) { this.chosen = this.options.find((o) => o.value === String(value)) ?? null; }

  append(...nodes) {
    super.append(...nodes);
    if (!this.options.includes(this.chosen)) this.chosen = this.options[0] ?? null;
  }
}

export class FakeDocument extends FakeTarget {
  constructor(window, html) {
    super(window);
    Object.assign(this, { title: '', hidden: false, focused: true, pointerLockElement: null, fullscreenElement: null, fullscreenEnabled: true, fullscreenRefused: false });
    this.downloads = []; // links clicked to save something
    this.byId = new Map();
    this.parse(html);
    this.body = this.documentElement.querySelector('body');
    this.activeElement = this.body;
  }

  parse(html) {
    let at = this;
    for (const [, close, tag, attributes, text] of html.matchAll(/<(\/?)([a-z][a-z0-9]*)((?:\s+[a-z-]+(?:="[^"]*")?)*)\s*>|([^<]+)/gi)) {
      if (text !== undefined) {
        if (at !== this) at.childNodes.push(text);
      } else if (close) {
        at = at.parentNode;
      } else {
        const element = this.createElement(tag);
        for (const [, name, value = ''] of attributes.matchAll(/([a-z-]+)(?:="([^"]*)")?/gi)) element.setAttribute(name, value);
        if (element.id) this.byId.set(element.id, element);
        if (at === this) {
          element.parentNode = this;
          this.documentElement = element;
        } else {
          at.append(element);
        }
        if (!VOID_TAGS.has(tag)) at = element;
      }
    }
  }

  createElement(tag) {
    return tag === 'select' ? new FakeSelect(tag, this) : new FakeElement(tag, this);
  }

  getElementById(id) {
    return this.byId.get(id) ?? null;
  }

  hasFocus() {
    return this.focused;
  }

  exitPointerLock() {
    if (!this.pointerLockElement) return;
    this.pointerLockElement = null;
    this.fire('pointerlockchange');
  }

  async exitFullscreen() {
    this.fullscreenElement = null;
    this.fire('fullscreenchange');
  }
}

export class FakeWindow extends FakeTarget {
  constructor(html = EMPTY_PAGE) {
    super();
    this.document = new FakeDocument(this, html);
    this.visualViewport = Object.assign(new FakeTarget(), { scale: 1, height: 720, offsetTop: 0 });
    Object.assign(this, { isSecureContext: true, innerWidth: 1280, innerHeight: 720, scrollY: 0, closed: false, popupsBlocked: false });
    this.popups = [];
    this.opens = []; // what open() was called with, blocked or not
  }

  open(url, name, features) {
    this.opens.push({ url, name, features });
    if (this.popupsBlocked) return null;
    const popup = new FakeWindow();
    this.popups.push(popup);
    return popup;
  }

  close() {
    if (this.closed) return;
    this.closed = true;
    this.fire('pagehide', { persisted: false });
  }

  focus() {}

  scrollTo() {}
}

// Says an element changed size only when a test does.
export class FakeResizeObserver {
  static all = new Set();

  constructor(callback) {
    this.callback = callback;
    this.seen = new Set();
    FakeResizeObserver.all.add(this);
  }

  observe(element) {
    this.seen.add(element);
  }

  disconnect() {
    this.seen.clear();
  }

  static resized(element) {
    for (const o of FakeResizeObserver.all) if (o.seen.has(element)) o.callback();
  }
}

export class FakeImageData {
  constructor(data, width, height) {
    Object.assign(this, { data, width, height });
  }
}
