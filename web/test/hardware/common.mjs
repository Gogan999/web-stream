// Shared pieces of the hardware harnesses (soak.mjs, and any later one that needs them): Chrome
// windows full screen on the real displays, the run conditions GOAL-50 R4 asks for beside every
// run, a GPU sampler, and a request that keeps the displays on while a harness runs.
//
//   const chrome = browsers({ chrome: opts.chrome, onProblem: console.log });
//   const page = await chrome.openOn(2560, 0, 'source.html', '?display=1');
//   const cond = await startConditions(runDir, { harness: 'soak', hostBin, hostArgs, env });
//   ...
//   await cond.finish({ chrome: browser.version() });   // writes conditions.json, stops gpu.csv
//   await chrome.closeAll();
//
// The window helpers are copies of run.mjs's launch() and openOn() (kept there as they are, so
// that harness doesn't change under a running baseline), with the cleanup list made per caller.
//
// Conditions (conditions.json in the run's folder), because figures from different conditions
// must never be pooled: the commit and whether the tree had local changes (and which), start and
// end time, the host binary and its build time, host arguments and environment overrides, the
// Chrome version, what displays.ps1 says about every display (size, refresh, position), the HAGS
// state, the NVIDIA driver, and gpu.csv: nvidia-smi sampling pstate, clocks and engine use every
// 500 ms for the whole run. Clock state alone moves encode latency several times over (GOAL-50
// R4), so the sampler is what lets runs be compared within one state. nvidia-smi is only queried,
// never told to change anything, and the sampler is stopped by killing exactly the child this
// process started (never by image name: another nvidia-smi may belong to someone else).
//
// Keeping the displays on: a monitor Windows has turned off for idleness makes the capture stall
// or lose its output, and the host only wakes them when a browser connects (W1), not in the gaps
// between runs or during a long window with no input. keepDisplaysAwake() starts a PowerShell
// child that holds ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED (SetThreadExecutionState) until it is
// killed or this process exits: no power setting changes, and Windows drops the request with the
// process.
//
// Keeping the source in front: a window over the source page, such as the terminal the harness was
// started from, hides the stamps, and the run then measures that window. keepOnTop() holds one window
// this process opened above the others until its stop(). It touches no other window and takes no focus.
//
// WS_HARNESS_REPO names the checkout this folder was copied from, for a harness that runs from a copy:
// conditions.json then has that checkout's commit and changes.
import { randomUUID } from 'node:crypto';
import { execFile, spawn } from 'node:child_process';
import { statSync } from 'node:fs';
import { mkdir, writeFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { promisify } from 'node:util';
import { chromium } from 'playwright';

export const here = dirname(fileURLToPath(import.meta.url));
export const repo = resolve(here, '../../..');
const checkout = process.env.WS_HARNESS_REPO || repo;
export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const run = promisify(execFile);

// The test host cargo builds (cargo build --release -p ws-host --example test-host).
export const defaultHostBin = () => resolve(repo, 'target/release/examples', process.platform === 'win32' ? 'test-host.exe' : 'test-host');

// Chrome windows. Every browser this opens is closed by closeAll(), so a run can tear down all
// of its windows without keeping its own list.
export function browsers({ chrome, onProblem = () => {} } = {}) {
  const open = new Set();
  async function launch(extraArgs = [], { headless = false } = {}) {
    const browser = await chromium.launch({
      ...(chrome ? { executablePath: chrome } : { channel: 'chrome' }),
      headless,
      args: ['--no-proxy-server', '--autoplay-policy=no-user-gesture-required', '--use-fake-ui-for-media-stream',
        '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows',
        '--disable-infobars', '--no-first-run', ...extraArgs],
    });
    open.add(browser);
    browser.on('disconnected', () => open.delete(browser));
    return browser;
  }

  // A full-screen Chrome on the display whose top-left corner is (x, y), showing `file` of this
  // folder. `fullscreen: false` leaves a small window at (x, y) instead.
  async function openOn(x, y, file, query = '', { fullscreen = true } = {}) {
    const browser = await launch([`--window-position=${x},${y}`, '--window-size=800,600', ...(fullscreen ? ['--kiosk'] : [])]);
    const ctx = await browser.newContext({ viewport: null });
    const page = await ctx.newPage();
    page.on('pageerror', (e) => onProblem(`${file}: ${e.message}`));
    await page.goto(`${pathToFileURL(resolve(here, file)).href}${query}`);
    if (!fullscreen) return page;
    // --kiosk under Playwright leaves an ordinary window with borders, so the stamp sits off the
    // capture's top-left and no frame decodes. Ask for real full screen on the display it is on.
    const cdp = await ctx.newCDPSession(page);
    const { windowId } = await cdp.send('Browser.getWindowForTarget');
    await cdp.send('Browser.setWindowBounds', { windowId, bounds: { windowState: 'fullscreen' } });
    await sleep(1000);
    return page;
  }

  const closeAll = async () => {
    await Promise.all([...open].map((b) => b.close().catch(() => {})));
    open.clear();
  };
  return { launch, openOn, closeAll };
}

// What displays.ps1 says, as text (for the record) and parsed: one entry per display, in the
// order Windows lists them. Null fields where a line doesn't parse; never throws.
export async function listDisplays() {
  try {
    const { stdout } = await run('powershell', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', join(here, 'displays.ps1')], { timeout: 30000, windowsHide: true });
    const text = stdout.trim();
    const displays = text.split(/\r?\n/).filter(Boolean).map((line) => {
      const m = /^(\S+) (?:ok=\S+ )?(\d+)x(\d+)@(\d+) at \((-?\d+),(-?\d+)\) primary=(\w+)(?: rates=(\S*))?/.exec(line.trim());
      return m
        ? { name: m[1], width: +m[2], height: +m[3], hz: +m[4], x: +m[5], y: +m[6], primary: m[7] === 'True', rates: m[8] ? m[8].split(',').map(Number) : [] }
        : { line };
    });
    return { text, displays };
  } catch (e) {
    return { text: null, displays: [], error: String(e.message ?? e) };
  }
}

// The commit and the local changes (git status --porcelain), so a run on a dirty tree says so.
export async function gitState() {
  try {
    const commit = (await run('git', ['rev-parse', 'HEAD'], { cwd: checkout })).stdout.trim();
    const changes = (await run('git', ['status', '--porcelain'], { cwd: checkout })).stdout.split(/\r?\n/).filter(Boolean);
    return { commit, dirty: changes.length > 0, changes };
  } catch (e) {
    return { commit: null, dirty: null, error: String(e.message ?? e) };
  }
}

// Hardware-accelerated GPU scheduling: HwSchMode 2 is on, 1 off, absent is the driver's default.
async function hags() {
  try {
    const { stdout } = await run('reg', ['query', 'HKLM\\SYSTEM\\CurrentControlSet\\Control\\GraphicsDrivers', '/v', 'HwSchMode'], { timeout: 10000, windowsHide: true });
    const m = /HwSchMode\s+REG_DWORD\s+0x([0-9a-f]+)/i.exec(stdout);
    return m ? { HwSchMode: parseInt(m[1], 16), on: parseInt(m[1], 16) === 2 } : { HwSchMode: null };
  } catch {
    return { HwSchMode: null };
  }
}

// One nvidia-smi query for the GPU and driver (a read, like the sampler).
async function gpuInfo() {
  try {
    const { stdout } = await run('nvidia-smi', ['--query-gpu=name,driver_version,pstate,clocks.gr,clocks.video,clocks.max.gr,power.limit', '--format=csv,noheader'], { timeout: 15000, windowsHide: true });
    return stdout.trim();
  } catch (e) {
    return `unavailable: ${e.code ?? e.message}`;
  }
}

export const GPU_QUERY = 'timestamp,pstate,clocks.gr,clocks.video,utilization.gpu,utilization.encoder,utilization.decoder,memory.used';

// nvidia-smi writing a CSV line every 500 ms to `file` until stop(). stop() kills that one child and
// waits for it to go; it is safe to call twice, and a missing nvidia-smi only sets `error`.
export function startGpuSampler(file) {
  return watchChild(spawn('nvidia-smi', [`--query-gpu=${GPU_QUERY}`, '--format=csv', '-lms', '500', '-f', file], { stdio: 'ignore', windowsHide: true }));
}

// Holds the displays on (see the header) until stop() or this process ends. Windows only; a no-op
// elsewhere.
export function keepDisplaysAwake() {
  if (process.platform !== 'win32') return { active: false, pid: null, error: null, stop: async () => {} };
  // 2147483651 = ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED (0x80000003, written in
  // decimal because PowerShell reads a 0x8... literal as a negative int). The request belongs to
  // the calling thread, so the script then blocks on that thread reading stdin, which this process
  // never writes and which closes when it exits.
  const script = [
    'Add-Type -Namespace Ws -Name Power -MemberDefinition \'[DllImport("kernel32.dll")] public static extern uint SetThreadExecutionState(uint f);\'',
    'if ([Ws.Power]::SetThreadExecutionState([uint32]2147483651) -eq 0) { exit 1 }',
    '[Console]::In.ReadLine() | Out-Null',
  ].join('\n');
  // -EncodedCommand (UTF-16LE base64) so the quotes in the script survive Windows argument quoting.
  const encoded = Buffer.from(script, 'utf16le').toString('base64');
  return watchChild(spawn('powershell', ['-NoProfile', '-NonInteractive', '-EncodedCommand', encoded], { stdio: ['pipe', 'ignore', 'ignore'], windowsHide: true }));
}

// Finds the window by a title nothing else has, makes it topmost, and looks twice a second whether
// another one got in front of it all the same (also a topmost one): then it goes back up, and says so.
// A hidden or cloaked window, or one beside it, is not in front. The end of stdin is the sign to stop:
// the window is an ordinary one again then, if it is still there.
const ON_TOP = `
$ErrorActionPreference = 'Stop'
Add-Type @'
using System; using System.Text; using System.Runtime.InteropServices;
public static class WsTop {
  public struct RECT { public int L, T, R, B; }
  delegate bool Each(IntPtr w, IntPtr p);
  [DllImport("user32.dll")] static extern bool EnumWindows(Each f, IntPtr p);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetWindowText(IntPtr w, StringBuilder s, int n);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr w);
  [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr w);
  [DllImport("user32.dll")] static extern IntPtr GetWindow(IntPtr w, uint which);
  [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr w, out RECT r);
  [DllImport("user32.dll")] static extern bool SetWindowPos(IntPtr w, IntPtr after, int x, int y, int cx, int cy, uint flags);
  [DllImport("dwmapi.dll")] static extern int DwmGetWindowAttribute(IntPtr w, int what, out int value, int size);
  public static IntPtr Find(string title) {
    IntPtr found = IntPtr.Zero;
    EnumWindows((w, p) => {
      var s = new StringBuilder(512);
      if (IsWindowVisible(w) && GetWindowText(w, s, 512) > 0 && s.ToString().Contains(title)) found = w;
      return found == IntPtr.Zero;
    }, IntPtr.Zero);
    return found;
  }
  // 0x13: no move, no size, no activation. -1 is HWND_TOPMOST, -2 HWND_NOTOPMOST.
  public static bool Set(IntPtr w, bool top) { return SetWindowPos(w, new IntPtr(top ? -1 : -2), 0, 0, 0, 0, 0x13); }
  public static bool Covered(IntPtr mine) {
    RECT m, r; int cloaked;
    if (!GetWindowRect(mine, out m)) return false;
    for (IntPtr w = GetWindow(mine, 3); w != IntPtr.Zero; w = GetWindow(w, 3)) {
      if (!IsWindowVisible(w) || !GetWindowRect(w, out r) || r.R <= r.L || r.B <= r.T) continue;
      if (DwmGetWindowAttribute(w, 14, out cloaked, 4) == 0 && cloaked != 0) continue;
      if (r.L < m.R && r.R > m.L && r.T < m.B && r.B > m.T) return true;
    }
    return false;
  }
}
'@
$eof = [Console]::OpenStandardInput().ReadAsync((New-Object byte[] 1), 0, 1)
$w = [IntPtr]::Zero
for ($i = 0; $i -lt 50 -and $w -eq [IntPtr]::Zero -and -not $eof.IsCompleted; $i++) { $w = [WsTop]::Find($env:WS_ON_TOP); if ($w -eq [IntPtr]::Zero) { Start-Sleep -Milliseconds 100 } }
if ($w -eq [IntPtr]::Zero) { exit 2 }
if (-not [WsTop]::Set($w, $true)) { exit 3 }
[Console]::Out.WriteLine('up')
while (-not $eof.Wait(500) -and [WsTop]::IsWindow($w)) {
  if ([WsTop]::Covered($w)) { [void][WsTop]::Set($w, $true); [Console]::Out.WriteLine('again') }
}
if ([WsTop]::IsWindow($w)) { [void][WsTop]::Set($w, $false) }
`;

// Holds the window of `page` (from openOn) in front of all others until stop(). Resolves once it is, as
// { error, raised, stop() }: `raised` counts how often another window had got in front. Never throws;
// Windows only, `error` says so elsewhere.
export async function keepOnTop(page) {
  if (process.platform !== 'win32') return { error: 'only on Windows', raised: 0, stop: async () => {} };
  const title = `web-stream test source ${randomUUID()}`;
  await page.evaluate((s) => { document.title = s; }, title);
  const child = spawn('powershell', ['-NoProfile', '-NonInteractive', '-EncodedCommand', Buffer.from(ON_TOP, 'utf16le').toString('base64')],
    { stdio: ['pipe', 'pipe', 'ignore'], windowsHide: true, env: { ...process.env, WS_ON_TOP: title } });
  child.stdin.on('error', () => {}); // it may be gone when stop() closes this
  const watched = watchChild(child);
  const exited = new Promise((r) => { child.once('exit', r); child.once('error', r); });
  let raised = 0;
  const up = new Promise((r) => child.stdout.on('data', (d) => {
    raised += String(d).split('again').length - 1;
    if (String(d).includes('up')) r(true);
  }));
  const ok = await Promise.race([up, exited.then(() => false), sleep(20000).then(() => false)]);
  return {
    error: ok ? null : watched.error ?? 'it took over 20 s',
    get raised() { return raised; },
    async stop() {
      child.stdin.end();
      await Promise.race([exited, sleep(3000)]);
      await watched.stop();
    },
  };
}

// Every child watchChild started that has not exited yet. On Windows a child outlives its parent,
// and these can't be reached by Ctrl+C either: windowsHide makes libuv start them with
// CREATE_NO_WINDOW, so they are not on this console. A harness that exits without stopping one
// (process.exit from a signal handler, an uncaught error) would leave nvidia-smi polling the GPU,
// or the displays held on, for good. So on exit each is killed here: a synchronous TerminateProcess
// on its own handle, still never by image name. A process killed from outside (taskkill /F) runs
// no exit handler, and then they do outlive it.
const live = new Set();
process.on('exit', () => {
  for (const child of live) {
    try {
      child.kill();
    } catch {}
  }
});

// A started child as { pid, active, error, stop() }: stop() kills exactly this process (by its
// handle, not its name) and waits up to 5 s for it to exit.
function watchChild(child) {
  const state = { active: true, error: null };
  live.add(child);
  const exited = new Promise((r) => {
    child.once('exit', (code) => {
      state.active = false;
      live.delete(child);
      if (code) state.error ??= `exit ${code}`;
      r();
    });
    child.once('error', (e) => {
      state.active = false;
      live.delete(child);
      state.error = String(e.message ?? e);
      r();
    });
  });
  return {
    pid: child.pid ?? null,
    get active() { return state.active; },
    get error() { return state.error; },
    async stop() {
      // A sampler that is killed exits non-zero: that is the normal end, not an error.
      if (state.active) {
        state.killed = true;
        child.kill();
      }
      await Promise.race([exited, sleep(5000)]);
      return { pid: child.pid ?? null, error: state.killed ? null : state.error };
    },
  };
}

// Records a run's conditions in <dir>/conditions.json and samples the GPU into <dir>/gpu.csv.
// The file is written at the start (so a run that dies still has one) and again by finish(extra),
// which also stops the sampler. `extra` at either end is merged in (Chrome version, link profile).
export async function startConditions(dir, { harness, hostBin, hostArgs = [], env = {}, ...extra } = {}) {
  await mkdir(dir, { recursive: true });
  const file = join(dir, 'conditions.json');
  const gpu = startGpuSampler(join(dir, 'gpu.csv'));
  let hostBuilt = null;
  try {
    hostBuilt = hostBin ? statSync(hostBin).mtime.toISOString() : null;
  } catch {}
  const [git, displays, hagsState, gpuNow] = await Promise.all([gitState(), listDisplays(), hags(), gpuInfo()]);
  const cond = {
    harness,
    startedAt: new Date().toISOString(),
    finishedAt: null,
    git,
    hostBin: hostBin ?? null,
    hostBuilt,
    hostArgs,
    env,
    platform: `${process.platform} ${process.arch}`,
    node: process.version,
    displays: displays.text,
    displaysParsed: displays.displays,
    ...(displays.error ? { displaysError: displays.error } : {}),
    hags: hagsState,
    gpu: gpuNow,
    gpuSampler: { file: 'gpu.csv', query: GPU_QUERY, intervalMs: 500, pid: gpu.pid ?? null },
    ...extra,
  };
  await writeFile(file, JSON.stringify(cond, null, 2));
  return {
    conditions: cond,
    async finish(more = {}) {
      const stopped = await gpu.stop();
      Object.assign(cond, more, { finishedAt: new Date().toISOString() });
      cond.gpuSampler = { ...cond.gpuSampler, error: stopped.error };
      await writeFile(file, JSON.stringify(cond, null, 2));
      return cond;
    },
  };
}
