import test from 'node:test';
import assert from 'node:assert/strict';
import { createLabels } from './filter-labels.js';

const OWNER = { id: 'owner', kind: { kind: 'person' } };
const APPROVER = { id: 'approver', kind: { kind: 'person' } };
// Two columns on the same list that show different fields of its items.
const PRODUCT = { id: 'product', kind: { kind: 'lookup', list: 'products', shown: 'title' } };
const CODE = { id: 'code', kind: { kind: 'lookup', list: 'products', shown: 'number' } };

test('rows bring the names of people and lookup items, also from entries of groups', () => {
  const labels = createLabels({ source: {} });
  labels.learn([
    { id: 'i1', version: 'v', values: { approver: [{ id: 'u1', name: 'Ann <i>' }] } },
    { item: { id: 'i2', values: { approver: null }, groups: { lines: [{ values: { product: { id: 'p1', shown: 'Widget' } } }] } } },
  ]);
  assert.equal(labels.of(APPROVER).get('u1'), 'Ann <i>');
  assert.equal(labels.of(PRODUCT).get('p1'), 'Widget');
  assert.equal(labels.of(PRODUCT).get('p2'), undefined);
});

test('a person has the same name in every column', () => {
  const labels = createLabels({ source: {} });
  labels.learn([{ id: 'i1', values: { owner: { id: 'u1', name: 'Ann' } } }]);
  assert.equal(labels.of(APPROVER).get('u1'), 'Ann');
});

test('two lookup columns on one list each have their own name for an item', async () => {
  const asked = [];
  const labels = createLabels({
    source: {
      items: async (list, ids) => {
        asked.push([list, ids]);
        return { status: 200, body: { pinned: [{ id: 'p2', values: { title: 'Bolt', number: 'B-2' } }] } };
      },
      lookup: async (column) => ({ status: 200, body: { items: [{ id: 'p3', shown: column === 'code' ? 'N-3' : 'Nut' }] } }),
    },
  });
  const names = (id) => [PRODUCT, CODE].map((column) => labels.of(column).get(id));

  labels.learn([{ id: 'i1', values: { product: { id: 'p1', shown: 'Widget' }, code: { id: 'p1', shown: 'W-1' } } }]);
  assert.deepEqual(names('p1'), ['Widget', 'W-1']);

  await labels.find(PRODUCT, ['p2', 'gone']);
  assert.deepEqual(names('p2'), ['Bolt', undefined]);
  assert.deepEqual(names('gone'), [null, undefined]);
  await labels.find(CODE, ['p2']);
  assert.deepEqual(names('p2'), ['Bolt', 'B-2']);
  assert.deepEqual(asked, [['products', ['p2', 'gone']], ['products', ['p2']]]);

  await labels.search(PRODUCT, 'n');
  await labels.search(CODE, 'n');
  assert.deepEqual(names('p3'), ['Nut', 'N-3']);
});

test('after rows named a person, find asks for nobody', async () => {
  const labels = createLabels({ source: {} });
  labels.learn([{ id: 'i1', values: { owner: { id: 'u1', name: 'Ann' } } }]);
  await labels.find(OWNER, ['u1']);
  assert.equal(labels.of(OWNER).get('u1'), 'Ann');
});
