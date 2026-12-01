import test from 'node:test';
import assert from 'node:assert/strict';
import { quarantineCounts, quarantineIn, quarantineSortOf, quarantineSummary, QUARANTINE_VIEWS } from './quarantine-view.js';

const entries = [
  { sha256: 'a', scan: 'infected', threat: 'Eicar', size: 68, scanned_at: '2026-11-30T10:00:00Z', documents: [{ path: 'A/x.txt' }, { path: 'B/y.txt', deleted: true }] },
  { sha256: 'b', scan: 'failed', size: 9000, scanned_at: '2026-12-01T09:00:00Z', documents: [{ path: 'C/z.zip' }] },
  { sha256: 'c', scan: 'too_large', size: 500, scanned_at: '2026-11-20T09:00:00Z', documents: [] },
];

test('quarantineSummary sums what is held', () => {
  assert.deepEqual(quarantineSummary(entries), { held: 3, threats: 1, bytes: 9568, files: 3, live: 2, oldest: '2026-11-20T09:00:00Z' });
  assert.deepEqual(quarantineSummary(null), { held: 0, threats: 0, bytes: 0, files: 0, live: 0, oldest: null });
});

test('quarantineIn: views and orders', () => {
  const keys = (list) => list.map((e) => e.sha256);
  assert.deepEqual(keys(quarantineIn(entries)), ['b', 'a', 'c']);
  assert.deepEqual(keys(quarantineIn(entries, { sort: 'largest' })), ['b', 'c', 'a']);
  assert.deepEqual(keys(quarantineIn(entries, { sort: 'files' })), ['a', 'b', 'c']);
  assert.deepEqual(keys(quarantineIn(entries, { view: 'threats' })), ['a']);
  assert.deepEqual(keys(quarantineIn(entries, { view: 'unchecked' })), ['b', 'c']);
  assert.deepEqual(keys(quarantineIn(entries, { view: 'orphans' })), ['c']);
  assert.deepEqual(quarantineCounts(entries), { all: 3, threats: 1, unchecked: 2, orphans: 1 });
  assert.equal(quarantineSortOf('nope').key, 'newest');
  assert.equal(new Set(QUARANTINE_VIEWS.map((v) => v.key)).size, QUARANTINE_VIEWS.length);
});