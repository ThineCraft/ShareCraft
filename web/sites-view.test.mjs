import test from 'node:test';
import assert from 'node:assert/strict';
import { withConnections, SITE_VIEWS, siteViewCounts, sitesIn, usageMeter } from './sites-view.js';

const sites = [
  { id: 'a', name: 'Alpha', state: 'active', is_hub: true, owners: 2, used: 50, quota: 100 },
  { id: 'b', name: 'beta', state: 'active', is_hub: false, owners: 0, used: 95, quota: 100 },
  { id: 'c', name: 'Gamma', state: 'archived', is_hub: false, owners: 1, used: 300, quota: null },
  { id: 'd', name: 'Delta', state: 'deleted', is_hub: true, owners: 0, used: 10, quota: 5 },
];
const ids = (list) => list.map((s) => s.id);

test('site views and counts', () => {
  assert.deepEqual(siteViewCounts(sites), { all: 4, active: 2, archived: 1, deleted: 1, hubs: 1, ownerless: 1, near: 1, connected: 0 });
  assert.deepEqual(ids(sitesIn(sites, { view: 'near' })), ['b']);
  assert.deepEqual(ids(sitesIn(sites, { view: 'hubs' })), ['a']);
  assert.equal(new Set(SITE_VIEWS.map((v) => v.key)).size, SITE_VIEWS.length);
});

test('site sorts: name ignores case, largest, fullest (no quota last)', () => {
  assert.deepEqual(ids(sitesIn(sites)), ['a', 'b', 'd', 'c']);
  assert.deepEqual(ids(sitesIn(sites, { sort: 'largest' })), ['c', 'b', 'a', 'd']);
  assert.deepEqual(ids(sitesIn(sites, { sort: 'fullest' })), ['d', 'b', 'a', 'c']);
});

test('usageMeter: against the quota with tones, else against the largest', () => {
  assert.deepEqual(usageMeter(sites[0], 300), { fraction: 0.5, relative: false, tone: '', percent: 50 });
  assert.equal(usageMeter(sites[1], 300).tone, 'warn');
  assert.deepEqual(usageMeter(sites[3], 300), { fraction: 1, relative: false, tone: 'stop', percent: 200 });
  assert.deepEqual(usageMeter(sites[2], 300), { fraction: 1, relative: true, tone: '', percent: null });
  assert.equal(usageMeter({ used: 0, quota: null }, 0).fraction, 0);
});

test('withConnections counts each site’s connected libraries and the failing ones', () => {
  const sites = [{ id: 'a', name: 'A', state: 'active' }, { id: 'b', name: 'B', state: 'active' }];
  const rows = [{ site: { id: 'a' }, state: 'ok' }, { site: { id: 'a' }, state: 'failed' }];
  const out = withConnections(sites, rows, (row) => row.state === 'failed');
  assert.deepEqual(out.map((s) => [s.id, s.connected, s.failing]), [['a', 2, 1], ['b', 0, 0]]);
  assert.deepEqual(sitesIn(out, { view: 'connected' }).map((s) => s.id), ['a']);
});