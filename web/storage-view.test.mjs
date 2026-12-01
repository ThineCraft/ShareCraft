import test from 'node:test';
import assert from 'node:assert/strict';
import { KINDS, kindOf, sourceHealth, STORAGE_VIEWS, storageIn, storageSortOf, storageSummary, storageViewCounts, storageViewOf, syncTargets } from './storage-view.js';

const NOW = Date.parse('2026-12-01T12:00:00Z');
const row = (patch = {}) => ({
  kind: 'share', state: 'ok', site: { archived: false }, write_state: 'ok', writes_pending: 0, writes_failed: 0,
  files: 10, bytes: 1000, last_synced_at: '2026-12-01T11:50:00Z', ...patch,
});

test('sourceHealth: the worst thing wins, in plain words', () => {
  assert.equal(sourceHealth(row()).tone, 'ok');
  assert.equal(sourceHealth(row()).label, 'In step');
  assert.equal(sourceHealth(row({ site: { archived: true }, state: 'failed' })).label, 'Paused');
  assert.deepEqual(sourceHealth(row({ state: 'not_connected', last_error: 'Bad token.' })), { tone: 'stop', label: 'Not connected', detail: 'Bad token.' });
  assert.equal(sourceHealth(row({ state: 'failed', writes_failed: 2 })).label, 'Sync failed');
  assert.equal(sourceHealth(row({ writes_failed: 2 })).detail, '2 changes could not be written to the storage.');
  assert.equal(sourceHealth(row({ state: 'rate_limited' })).tone, 'warn');
  assert.equal(sourceHealth(row({ write_state: 'away' })).label, 'Unreachable');
  assert.equal(sourceHealth(row({ write_state: 'blocked', write_error: 'Disk full.' })).detail, 'Disk full.');
  assert.equal(sourceHealth(row({ state: 'connecting' })).tone, 'info');
  assert.match(sourceHealth(row({ writes_pending: 3 }), NOW).detail, /3 changes are on the way\.$/);
});

test('storageSummary counts kinds, size, files, problems and waiting changes', () => {
  const summary = storageSummary([
    row(),
    row({ kind: 's3', state: 'failed', bytes: 500 }),
    row({ kind: 's3', write_state: 'away', writes_pending: 4 }),
    row({ kind: 'github', files: 1 }),
  ], NOW);
  assert.deepEqual(summary, { total: 4, bytes: 3500, files: 31, problems: 1, attention: 1, writes: 4, byKind: { share: 1, s3: 2, sharepoint: 0, github: 1 } });
  assert.equal(storageSummary(null).total, 0);
});

test('every kind has a label', () => {
  for (const kind of KINDS) assert.ok(kind.label && kind.short);
  assert.equal(kindOf('ftp').label, 'ftp');
});

test('storageIn: views keep the right rows; health order puts trouble first', () => {
  const rows = [
    row({ library: { name: 'B' }, site: { name: 'Eng', archived: false }, bytes: 5, last_checked_at: '2026-12-01T11:00:00Z' }),
    row({ library: { name: 'A' }, site: { name: 'Eng', archived: false }, kind: 's3', state: 'failed', bytes: 50, mode: 'read_write', last_checked_at: '2026-12-01T10:00:00Z' }),
    row({ library: { name: 'C' }, site: { name: 'Art', archived: false }, write_state: 'away', bytes: 20 }),
  ];
  const names = (list) => list.map((r) => r.library.name);
  assert.deepEqual(names(storageIn(rows, { now: NOW })), ['A', 'C', 'B']);
  assert.deepEqual(names(storageIn(rows, { sort: 'site', now: NOW })), ['C', 'A', 'B']);
  assert.deepEqual(names(storageIn(rows, { sort: 'size', now: NOW })), ['A', 'C', 'B']);
  assert.deepEqual(names(storageIn(rows, { sort: 'checked', now: NOW })), ['C', 'A', 'B'], 'never checked first');
  assert.deepEqual(names(storageIn(rows, { view: 'attention', now: NOW })), ['A', 'C']);
  assert.deepEqual(names(storageIn(rows, { view: 's3', now: NOW })), ['A']);
  assert.deepEqual(names(storageIn(rows, { view: 'writable', now: NOW })), ['A']);
  assert.deepEqual(storageViewCounts(rows, NOW), { all: 3, attention: 2, share: 2, s3: 1, sharepoint: 0, github: 0, writable: 1 });
  assert.equal(storageViewOf('nope').key, 'all');
  assert.equal(storageSortOf('nope').key, 'health');
  assert.equal(new Set(STORAGE_VIEWS.map((v) => v.key)).size, STORAGE_VIEWS.length);
});

test('syncTargets leaves out archived, syncing and rate-limited libraries, saying why', () => {
  const { sync, skip } = syncTargets([
    row({ library: { name: 'A' } }),
    row({ library: { name: 'B' }, site: { archived: true } }),
    row({ library: { name: 'C' }, state: 'syncing' }),
    row({ library: { name: 'D' }, state: 'rate_limited' }),
    row({ library: { name: 'E' }, state: 'failed' }),
  ]);
  assert.deepEqual(sync.map((r) => r.library.name), ['A', 'E']);
  assert.deepEqual(skip.map((s) => [s.row.library.name, s.why]), [['B', 'its site is archived'], ['C', 'already syncing'], ['D', 'waiting out a rate limit']]);
});