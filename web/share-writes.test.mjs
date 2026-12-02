import test from 'node:test';
import assert from 'node:assert/strict';
import { AWAY_WORDS, COPY_OUT, STORE_NAME, modePanel, summary } from './share-writes.js';

test('the stub offers no summary', () => {
  assert.equal(summary({ kind: 'share', mode: 'read_write' }, '', Date.now()), null);
  assert.equal(modePanel({ kind: 'share', mode: 'read_only' }, true), null);
  assert.equal(STORE_NAME, 'the file share');
  assert.deepEqual(AWAY_WORDS, {});
  assert.equal(COPY_OUT, false);
});