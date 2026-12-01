import test from 'node:test';
import assert from 'node:assert/strict';
import { emptyAdvice, RECENT_KINDS } from './calm-empty.js';

test('emptyAdvice warns when no scanner can fill the quarantine', () => {
  const none = emptyAdvice('quarantine', { scanner: false });
  assert.equal(none.tone, 'warn');
  assert.equal(none.href, '/sharing.html#scanner');
  assert.equal(emptyAdvice('quarantine', { scanner: true }).tone, 'ok');
  assert.equal(emptyAdvice('quarantine', null).tone, 'ok', 'without the figures it does not guess');
  assert.equal(emptyAdvice('requests', null).tone, 'ok');
});

test('each page lists its own kinds of event', () => {
  assert.deepEqual(RECENT_KINDS.quarantine, ['content.released']);
  assert.deepEqual(RECENT_KINDS.requests, ['request.approved', 'request.declined']);
});