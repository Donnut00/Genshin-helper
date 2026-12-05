// Unit + property tests for extension/open_maps.js (Node >= 22, zero deps).
// Usage: node tests/open_maps_unit.mjs
import { createRequire } from 'node:module';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import assert from 'node:assert/strict';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const require = createRequire(import.meta.url);
const registry = require(join(ROOT, 'extension', 'providers_registry.js'));
const { planOpenMaps, sessionToHandle } = require(join(ROOT, 'extension', 'open_maps.js'));

const ALL = ['hoyolab', 'appsample'].map((id) => registry.PROVIDERS[id].defaultUrl);
const on = (id) => ({ open_maps_on_start: true, app_session_id: id });
let pass = 0;
function t(name, fn) {
  try { fn(); pass++; } catch (e) { console.error('FAIL', name, e.message); process.exitCode = 1; }
}

t('opens only HoYoLAB and AppSample when nothing is open', () => assert.deepEqual(planOpenMaps(on(5), null, [], registry), ALL));
t('skips providers already open (any host pattern/path)', () => {
  const open = ['https://act.hoyolab.com/ys/app/interactive-map/index.html#/map/7', 'https://yuanshen.site/x'];
  assert.deepEqual(planOpenMaps(on(5), null, open, registry), ['https://genshin-impact-map.appsample.com/']);
});
t('nothing when all open', () => assert.deepEqual(planOpenMaps(on(5), null, ALL, registry), []));
t('flag false / missing / non-boolean -> nothing', () => {
  for (const f of [false, undefined, null, 'true', 1]) {
    assert.deepEqual(planOpenMaps({ open_maps_on_start: f, app_session_id: 5 }, null, [], registry), []);
  }
});
t('same session already handled -> nothing; new session -> again', () => {
  assert.deepEqual(planOpenMaps(on(5), 5, [], registry), []);
  assert.deepEqual(planOpenMaps(on(6), 5, [], registry), ALL);
});
t('bad session ids -> nothing', () => {
  for (const id of [undefined, 0, -1, NaN, '5', null]) assert.deepEqual(planOpenMaps(on(id), null, [], registry), []);
  assert.equal(planOpenMaps(null, null, [], registry).length, 0);
});
t('evil lookalike hosts do not count as open', () => {
  assert.deepEqual(planOpenMaps(on(5), null, ['https://evil-hoyolab.com/interactive-map/'], registry), ALL);
});

// Property checks with a seeded PRNG.
let seed = 12345;
const rnd = () => ((seed = (seed * 1664525 + 1013904223) >>> 0) / 2 ** 32);
const pool = [...ALL, 'https://example.com/', 'about:blank', 'https://v3.yuanshen.site/#/x', '', 'chrome://newtab'];
t('properties: no duplicates, subset of defaults, flag-off empty, idempotent', () => {
  for (let i = 0; i < 2000; i++) {
    const tabs = Array.from({ length: Math.floor(rnd() * 8) }, () => pool[Math.floor(rnd() * pool.length)]);
    const flag = rnd() < 0.7;
    const id = rnd() < 0.1 ? null : Math.floor(rnd() * 4) + 1;
    const last = rnd() < 0.5 ? null : Math.floor(rnd() * 4) + 1;
    const st = { open_maps_on_start: flag, app_session_id: id };
    const out = planOpenMaps(st, last, tabs, registry);
    assert.equal(new Set(out).size, out.length);
    assert.equal(new Set(out.map((u) => registry.detectProviderFromUrl(u))).size, out.length);
    out.forEach((u) => assert.ok(ALL.includes(u)));
    if (!flag) assert.equal(out.length, 0);
    // after opening the planned tabs and recording the session, the same status yields nothing
    const handled = sessionToHandle(st, last);
    if (handled !== null) {
      assert.deepEqual(planOpenMaps(st, handled, tabs.concat(out), registry), []);
      assert.deepEqual(planOpenMaps(st, null, tabs.concat(out), registry), []);
    }
  }
});

console.log(`open_maps_unit: ${pass} passed`);
