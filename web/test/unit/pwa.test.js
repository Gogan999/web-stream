import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, existsSync, readdirSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const web = (p) => fileURLToPath(new URL(`../../${p}`, import.meta.url));
const manifest = JSON.parse(readFileSync(web('manifest.webmanifest'), 'utf8'));
const html = readFileSync(web('index.html'), 'utf8');

function pngSize(file) {
  const b = readFileSync(file);
  assert.equal(b.subarray(1, 4).toString(), 'PNG');
  return [b.readUInt32BE(16), b.readUInt32BE(20)];
}

test('every manifest icon exists at its declared size', () => {
  assert.ok(manifest.icons.some((i) => i.purpose === 'maskable'));
  for (const i of manifest.icons) {
    assert.ok(existsSync(web(`${i.src}`)), i.src);
    const [w, h] = i.sizes.split('x').map(Number);
    assert.deepEqual(pngSize(web(i.src)), [w, h], i.src);
  }
});

test('the home-screen shortcut opens connected, and iOS has its icon and metas', () => {
  assert.equal(manifest.start_url, './?autoconnect');
  assert.match(html, /<link rel="apple-touch-icon" href="icons\/apple-touch-icon\.png">/);
  assert.deepEqual(pngSize(web('icons/apple-touch-icon.png')), [180, 180]);
  assert.match(html, /apple-mobile-web-app-capable/);
  assert.match(html, /apple-mobile-web-app-title/);
});

test('the service worker precaches every client module and skips the API', () => {
  const sw = readFileSync(web('sw.js'), 'utf8');
  for (const f of readdirSync(web('js'))) {
    if (f.endsWith('.js')) assert.match(sw, new RegExp(`'js/${f.replace('.', '\\.')}'`), f);
  }
  assert.match(sw, /api\\\//);
  assert.match(html, /connect-src 'self' https: wss:/);
});

// The worker stores a page load once all of these have come (PAGE in sw.js): one that no page load
// asks for would keep it from ever storing a new version.
test('a page load asks for every stylesheet and module the service worker keeps', () => {
  const asked = new Set([...html.matchAll(/(?:href|src)="([^":]+\.(?:css|js))"/g)].map((m) => m[1]));
  asked.delete('api/guard.js'); // js/guard.js, past the worker
  for (const name of asked) {
    if (!name.endsWith('.js')) continue;
    for (const [, from] of readFileSync(web(name), 'utf8').matchAll(/^(?:import|export)\b[^;']*'\.\/([^']+)';/gm)) asked.add(`js/${from}`);
  }
  const sw = readFileSync(web('sw.js'), 'utf8');
  const kept = [...sw.slice(sw.indexOf('const SHELL'), sw.indexOf('];')).matchAll(/'([^']+\.(?:css|js))'/g)].map((m) => m[1]);
  assert.deepEqual([...asked].sort(), kept.sort());
});

test('the guard loads before main.js, and main.js ends by saying it started', () => {
  assert.match(html, /<script async src="api\/guard\.js"><\/script>/);
  assert.match(html, /<script defer src="js\/guard\.js"><\/script>\s*<script type="module" src="js\/main\.js">/);
  const main = readFileSync(web('js/main.js'), 'utf8');
  assert.match(main, /^(?:\/\/.*\s+)*import '\.\/guard\.js';/);
  assert.match(main, /window\.wsStarted = true;\s*$/);
});
