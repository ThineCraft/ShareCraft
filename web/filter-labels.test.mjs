import test from 'node:test';
import assert from 'node:assert/strict';
import { harvestLabels } from './filter-labels.js';

test('rows bring the names of people and lookup items, also from entries of groups', () => {
  const labels = harvestLabels([
    { id: 'i1', version: 'v', values: { approver: [{ id: 'u1', name: 'Ann <i>' }] } },
    { item: { id: 'i2', values: { approver: null }, groups: { lines: [{ values: { product: { id: 'p1', shown: 'Widget' } } }] } } },
  ]);
  assert.deepEqual([...labels], [['u1', 'Ann <i>'], ['p1', 'Widget']]);
});
