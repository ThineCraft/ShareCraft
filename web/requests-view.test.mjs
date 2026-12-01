import test from 'node:test';
import assert from 'node:assert/strict';
import { requestsInOrder, requestsSummary, waitedDays, waitedLong } from './requests-view.js';

const NOW = Date.parse('2026-12-07T12:00:00Z');
const req = (id, name, created) => ({ id, requester: { id: name, name }, created_at: created });
const list = [req('1', 'Bea', '2026-12-06T09:00:00Z'), req('2', 'Al', '2026-12-01T09:00:00Z'), req('3', 'Bea', '2026-12-04T09:00:00Z')];

test('waitedDays and waitedLong count whole days', () => {
  assert.equal(waitedDays(list[0], NOW), 1);
  assert.equal(waitedLong(list[0], NOW), false);
  assert.equal(waitedLong(list[2], NOW), true);
  assert.equal(waitedDays({}, NOW), 0);
});

test('requestsInOrder puts the longest-waiting first', () => {
  assert.deepEqual(requestsInOrder(list).map((r) => r.id), ['2', '3', '1']);
});

test('requestsSummary counts requests, people and long waits', () => {
  assert.equal(requestsSummary(list, NOW), '3 requests from 2 people; 2 have waited 3 days or more (the longest, 6 days).');
  assert.equal(requestsSummary([list[0]], NOW), '1 request from 1 person.');
  assert.equal(requestsSummary([], NOW), '');
});