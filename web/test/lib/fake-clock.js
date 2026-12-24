// A clock the tests move by hand, and stand-ins for globals, so page code that waits, polls or draws
// can be tested without waiting.
//
// node:test's own mock timers have no requestAnimationFrame or performance.now, and they run
// everything due in one go. A page's timer often starts async work whose result decides what the
// next timer does, so this clock lets promises settle after each one.

const FRAME_MS = 16;
const nextTurn = setImmediate;

// Resolves once every promise that can settle by itself has.
export const settled = () => new Promise((resolve) => { nextTurn(resolve); });

// Puts `values` in place of the globals of those names; returns a function that puts back what was
// there. Defined rather than assigned: some of Node's own (navigator, localStorage) only have a
// getter.
export function replaceGlobals(values) {
  const before = Object.keys(values).map((name) => [name, Object.getOwnPropertyDescriptor(globalThis, name)]);
  for (const [name, value] of Object.entries(values)) {
    Object.defineProperty(globalThis, name, { configurable: true, writable: true, value });
  }
  return () => {
    for (const [name, descriptor] of before) {
      if (descriptor) Object.defineProperty(globalThis, name, descriptor);
      else delete globalThis[name];
    }
  };
}

export class FakeClock {
  constructor() {
    this.now = 0;
    this.timers = new Map();
    this.nextId = 1;
  }

  // Takes over the timers, animation frames and performance.now(); returns a function that gives
  // them back.
  install() {
    const clear = (id) => { this.timers.delete(id); };
    const restore = replaceGlobals({
      setTimeout: (fn, ms, ...args) => this.add(() => fn(...args), ms),
      clearTimeout: clear,
      setInterval: (fn, ms, ...args) => this.add(() => fn(...args), ms, Math.max(1, ms)),
      clearInterval: clear,
      requestAnimationFrame: (fn) => this.add(() => fn(this.now), FRAME_MS),
      cancelAnimationFrame: clear,
    });
    const now = Object.getOwnPropertyDescriptor(performance, 'now');
    Object.defineProperty(performance, 'now', { configurable: true, value: () => this.now });
    return () => {
      if (now) Object.defineProperty(performance, 'now', now);
      else delete performance.now;
      restore();
    };
  }

  add(run, ms = 0, every = null) {
    const id = this.nextId++;
    this.timers.set(id, { id, run, at: this.now + ms, every });
    return id;
  }

  // Moves on by `ms`, running what falls due in order, each at its own time.
  async advance(ms) {
    const end = this.now + ms;
    await settled();
    for (;;) {
      let next = null;
      for (const t of this.timers.values()) if (t.at <= end && (!next || t.at < next.at)) next = t;
      if (!next) break;
      this.now = Math.max(this.now, next.at);
      if (next.every === null) this.timers.delete(next.id);
      else next.at += next.every;
      next.run();
      await settled();
    }
    this.now = end;
  }
}

// A clock for one test.
export function useFakeClock(t) {
  const clock = new FakeClock();
  t.after(clock.install());
  return clock;
}
