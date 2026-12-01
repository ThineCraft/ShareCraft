import test from 'node:test';
import assert from 'node:assert/strict';
import { changedSince } from './files.js';

test('a file counts as changed only if revised after the last visit', () => {
  assert.equal(changedSince('2026-12-01T10:00:00Z', '2026-12-01T09:00:00Z'), true);
  assert.equal(changedSince('2026-12-01T08:00:00Z', '2026-12-01T09:00:00Z'), false);
  assert.equal(changedSince('2026-12-01T08:00:00Z', null), false);
  assert.equal(changedSince(null, '2026-12-01T09:00:00Z'), false);
  assert.equal(changedSince('soon', '2026-12-01T09:00:00Z'), false);
});