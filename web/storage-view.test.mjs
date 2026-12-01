import test from 'node:test';
import assert from 'node:assert/strict';
import { KINDS, kindOf, sourceHealth, storageSummary } from './storage-view.js';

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
