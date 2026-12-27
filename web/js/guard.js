// Gets a page that could not start going again. After the PC is updated, a service worker from before
// that version, or a network that gives out halfway, can leave a page with files that don't fit
// together: js/main.js then never runs to its end, and no button does anything.
//
// A classic script with no imports, so that nothing else has to load for it. index.html runs it before
// js/main.js, which also imports it, for an index.html too old to have it. It is also at
// /api/guard.js, which no service worker handles: one from before this version fails a js/guard.js
// that is slow to come. That tag has to be `async`: any other would hold the page up while the PC is
// out of reach. It goes by what became of
// js/main.js and never by the time: a slow load is not a broken one.

(() => {
  if (window.wsGuard) return;
  window.wsGuard = true;

  const KEY = 'ws-guard-reloads';
  const MOST_RELOADS = 2;
  // js/main.js takes a pairing link out of the address as soon as it runs, also when it then throws.
  const address = location.href;

  // Counts one more reload and returns which one it is, or 0 when there were enough since the page
  // last started. Also 0 without storage: uncounted reloads could go on forever.
  function nextReload() {
    try {
      const n = Number(sessionStorage.getItem(KEY)) + 1;
      if (!(n <= MOST_RELOADS)) return 0;
      sessionStorage.setItem(KEY, String(n));
      return sessionStorage.getItem(KEY) === String(n) ? n : 0;
    } catch {
      return 0;
    }
  }

  // Undefined when it fails or takes too long.
  const within = (promise, ms) => Promise.race([
    Promise.resolve(promise).catch(() => {}),
    new Promise((resolve) => { setTimeout(resolve, ms); }),
  ]);

  // Lets the browser swap an old service worker for the PC's present one, which comes with a complete
  // version of the files.
  async function updateWorker() {
    const reg = await navigator.serviceWorker?.getRegistration();
    if (!reg) return;
    await within(reg.update(), 10000);
    const next = reg.installing ?? reg.waiting;
    if (!next) return;
    await within(new Promise((resolve) => {
      const look = () => { if (next.state === 'activated' || next.state === 'redundant') resolve(); };
      next.addEventListener('statechange', look);
      look();
    }), 30000);
  }

  // Takes the service worker out, so that the reload gets every file from the PC; js/main.js puts it
  // back. Only when the PC answers (no worker handles /api/): otherwise the cache is all there is.
  async function dropWorker() {
    const answer = await within(fetch('/api/session', { cache: 'no-store' }), 10000);
    if (!(answer?.status < 500)) return;
    const regs = await navigator.serviceWorker?.getRegistrations() ?? [];
    await Promise.all(regs.map((reg) => reg.unregister()));
  }

  async function reload(prepare) {
    say('Loading the app again…');
    try { await prepare(); } catch {}
    try { history.replaceState(null, '', address); } catch {}
    location.reload();
  }

  let note = null;
  // Over the whole page, whose controls are dead. Styled here: style.css may be of another version.
  function say(text, action) {
    note?.remove();
    note = document.createElement('div');
    note.id = 'guard-note';
    note.setAttribute('role', 'alert');
    Object.assign(note.style, {
      position: 'fixed', inset: '0', zIndex: '2147483647', boxSizing: 'border-box', padding: '24px',
      display: 'flex', flexDirection: 'column', alignItems: 'center', justifyContent: 'center', gap: '16px',
      background: '#000', color: '#ddd', font: '16px system-ui, sans-serif', textAlign: 'center',
    });
    const line = document.createElement('p');
    line.textContent = text;
    note.append(line);
    if (action) {
      const button = document.createElement('button');
      button.type = 'button';
      button.textContent = 'Reload';
      Object.assign(button.style, { font: 'inherit', padding: '12px 24px' });
      button.addEventListener('click', action);
      note.append(button);
    }
    document.body.append(note);
  }

  let settled = false;
  function settle() {
    if (settled) return;
    settled = true;
    if (window.wsStarted) {
      try { sessionStorage.removeItem(KEY); } catch {}
      return;
    }
    const n = nextReload();
    if (n) reload(n === 1 ? updateWorker : dropWorker);
    else say('The app could not start: some of its files are missing or do not fit together. Check that the PC is on and that this device is online.', () => reload(dropWorker));
  }

  // A script's `load` comes after it ran, also when it threw, and `error` when it or a module it
  // imports could not be fetched. Neither bubbles.
  const look = (e) => { if (String(e.target?.src).endsWith('/js/main.js')) settle(); };
  document.addEventListener('load', look, true);
  document.addEventListener('error', look, true);
  // From /api/ this script may run after js/main.js is done with. The page's own `load` waits for both.
  window.addEventListener('load', settle);
})();
