import test from 'node:test';
import assert from 'node:assert/strict';
import { AWAY_WORDS, COPY_OUT, STORE_NAME, modePanel, summary } from './github-writes.js';

test('the stub offers no summary', () => {
  assert.equal(summary({ repository: 'o/r', mode: 'read_write' }, '', Date.now()), null);
  assert.equal(modePanel({ repository: 'o/r', mode: 'read_only' }, true), null);
  assert.equal(STORE_NAME, 'GitHub');
  assert.deepEqual(AWAY_WORDS, {});
  assert.equal(COPY_OUT, true);
});