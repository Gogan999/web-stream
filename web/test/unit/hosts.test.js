import test from 'node:test';
import assert from 'node:assert/strict';
import * as hosts from '../../js/hosts.js';

function memory() {
  const m = new Map();
  return { getItem: (k) => (m.has(k) ? m.get(k) : null), setItem: (k, v) => m.set(k, String(v)) };
}

test('addresses get the host port; full URLs keep theirs; pairing links are recognized', () => {
  assert.deepEqual(hosts.parseTarget('192.168.1.20'), { origin: 'https://192.168.1.20:8443', link: null });
  assert.deepEqual(hosts.parseTarget(' 192.168.1.20:9000 '), { origin: 'https://192.168.1.20:9000', link: null });
  assert.deepEqual(hosts.parseTarget('https://pc.example.com/'), { origin: 'https://pc.example.com', link: null });
  const secret = 'A'.repeat(43);
  assert.deepEqual(hosts.parseTarget(`https://10.0.0.5:8443/#pair=${secret}`), { origin: 'https://10.0.0.5:8443', link: secret });
  assert.deepEqual(hosts.parseTarget('http://localhost:8080'), { origin: 'http://localhost:8080', link: null });
  assert.equal(hosts.parseTarget(''), null);
  assert.equal(hosts.parseTarget('ftp://x'), null);
  assert.equal(hosts.parseTarget('https://'), null);
});

test('signaling URL follows the PC origin', () => {
  assert.equal(hosts.signalUrlFor('https://10.0.0.5:8443'), 'wss://10.0.0.5:8443/ws');
  assert.equal(hosts.signalUrlFor('http://localhost:8080'), 'ws://localhost:8080/ws');
});

test('saved PCs round-trip, are replaced by origin, renamed and forgotten', () => {
  const store = memory();
  let [list, a] = hosts.upsertHost([], { origin: 'https://a:8443', token: 't1' }, 1);
  [list] = hosts.upsertHost(list, { origin: 'https://b:8443', token: 't2', name: 'Office' }, 2);
  assert.equal(a.name, 'a:8443');
  let again;
  [list, again] = hosts.upsertHost(list, { origin: 'https://a:8443', token: 't3' }, 3);
  assert.equal(again.id, a.id);
  assert.equal(again.token, 't3');
  assert.equal(again.added, 1);
  assert.equal(list.length, 2);
  list = hosts.renameHost(list, a.id, 'Gaming PC');
  hosts.saveHosts(list, store);
  const loaded = hosts.loadHosts(store);
  assert.deepEqual(loaded.map((h) => h.name).sort(), ['Gaming PC', 'Office']);
  assert.equal(hosts.forgetToken(loaded, a.id).find((h) => h.id === a.id).token, null);
  assert.equal(hosts.removeHost(loaded, a.id).length, 1);
});

const ID = '0123456789abcdef0123456789abcdef';
const OTHER_ID = 'f'.repeat(32);

test('a saved PC keeps the id its host gave it', () => {
  const store = memory();
  // As saved by versions before host ids.
  const old = { id: 'a1', origin: 'https://a:8443', token: 't1', name: 'A', added: 1 };
  store.setItem('ws-hosts', JSON.stringify([old]));
  const list = hosts.loadHosts(store);
  assert.deepEqual(list, [old]);

  const known = hosts.setHostId(list, 'a1', ID);
  assert.deepEqual(known, [{ ...old, hostId: ID }]);
  hosts.saveHosts(known, store);
  assert.deepEqual(hosts.loadHosts(store), known);
  assert.equal(hosts.setHostId(known, 'a1', ID), known, 'nothing to save');
  assert.equal(hosts.setHostId(known, 'gone', ID), known);
  assert.equal(hosts.setHostId(known, 'a1', OTHER_ID)[0].hostId, OTHER_ID);

  const [again, entry] = hosts.upsertHost(hosts.forgetToken(known, 'a1'), { origin: old.origin, token: 't2' }, 5);
  assert.deepEqual(entry, { ...old, token: 't2', hostId: ID });
  assert.deepEqual(again, [entry]);
  assert.equal('hostId' in hosts.upsertHost([], { origin: 'https://b:8443', token: 't' })[1], false);
});

test('only 32 lowercase hex digits are a host id', () => {
  const store = memory();
  const [list] = hosts.upsertHost([], { origin: 'https://a:8443', token: 't1' });
  assert.equal(hosts.localHostId(store), null);
  hosts.setLocalHostId(ID, store);
  assert.equal(hosts.localHostId(store), ID);
  for (const bad of [null, undefined, '', 1, [ID], ID.slice(1), `${ID}0`, `${ID}\n`, ID.toUpperCase(), 'g'.repeat(32)]) {
    assert.equal(hosts.setHostId(list, list[0].id, bad), list);
    hosts.setLocalHostId(bad, store);
    assert.equal(hosts.localHostId(store), ID);
  }
  store.setItem('ws-host-local-id', '"nonsense"');
  assert.equal(hosts.localHostId(store), null);
});

test('the view last used is kept per PC: only a trackpad is stored, anything else is the screen', () => {
  const store = memory();
  assert.equal(hosts.usedAsPad('den', store), false);
  hosts.setUsedAsPad('den', false, store);
  assert.equal(store.getItem('ws-host-views'), null, 'nothing to store');
  hosts.setUsedAsPad('den', true, store);
  hosts.setUsedAsPad(hosts.LOCAL, true, store);
  assert.deepEqual(JSON.parse(store.getItem('ws-host-views')), { den: 'pad', local: 'pad' });
  hosts.setUsedAsPad('den', false, store);
  assert.deepEqual([hosts.usedAsPad('den', store), hosts.usedAsPad(hosts.LOCAL, store)], [false, true]);
  assert.equal(store.getItem('ws-hosts'), null, 'apart from the list of PCs');
  for (const broken of ['{not json', 'null', '7', '"pad"', '[]', '["pad"]', '{"den":true}', '{"den":"screen"}', '{"den":{"view":"pad"}}']) {
    store.setItem('ws-host-views', broken);
    assert.equal(hosts.usedAsPad('den', store), false, broken);
    hosts.setUsedAsPad('den', true, store);
    assert.equal(hosts.usedAsPad('den', store), true, broken);
  }
  store.setItem('ws-host-views', '{"den":"pad","old":"other"}');
  assert.equal(hosts.usedAsPad('toString', store), false);
  hosts.setUsedAsPad('den', false, store);
  assert.deepEqual(JSON.parse(store.getItem('ws-host-views')), {});
  const throwing = { getItem() { throw new Error('denied'); }, setItem() { throw new Error('denied'); } };
  assert.equal(hosts.usedAsPad('den', throwing), false);
  hosts.setUsedAsPad('den', true, throwing);
});

test('broken or missing storage reads as empty', () => {
  const store = memory();
  store.setItem('ws-hosts', '{not json');
  assert.deepEqual(hosts.loadHosts(store), []);
  assert.deepEqual(hosts.loadHosts(null), []);
  store.setItem('ws-hosts', JSON.stringify([{ id: 'local', origin: 'x' }, { id: 'ok', origin: 'https://x' }, null]));
  assert.deepEqual(hosts.loadHosts(store).map((h) => h.id), ['ok']);
  hosts.setLastHost('ok', store);
  assert.equal(hosts.lastHost(store), 'ok');
  const throwing = { getItem() { throw new Error('denied'); }, setItem() { throw new Error('denied'); } };
  assert.deepEqual(hosts.loadHosts(throwing), []);
  hosts.saveHosts([], throwing);
});
