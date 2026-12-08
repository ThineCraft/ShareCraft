import test from 'node:test';
import assert from 'node:assert/strict';

import { drop, dropRefusal, kanbanColumns, lanes, replaceItem } from './kanban-model.js';

test('a refused drop says the server reason and names its field', () => {
  const names = (id) => (id === 'approver' ? 'Approved by' : null);
  assert.equal(
    dropRefusal({ error: 'invalid_value', data: { column: 'approver', reason: 'A value is required.' } }, names),
    'The card was not moved. Approved by: A value is required.',
  );
  assert.equal(
    dropRefusal({ error: 'invalid_value', data: { column: 'gone', reason: 'A value is required.' } }, names),
    'The card was not moved. A value is required.',
  );
  assert.equal(dropRefusal({ error: 'invalid_value', data: {} }), 'The card was not moved. Check this item’s values.');
  assert.equal(dropRefusal({ error: 'unavailable', data: {} }), null);
});

const statusField = {
  column: {
    id: 'status',
    name: 'Status',
    kind: {
      kind: 'choice',
      multiple: false,
      choices: [
        { value: 'New', colour: '#3355aa' },
        { value: 'Working', colour: '#aa7733' },
        { value: 'Done', colour: '#338855' },
      ],
    },
  },
  uses: { hidden: false, read_only: false },
};

const card = (id, status, version = `v-${id}`) => ({
  item: { id, values: { status } },
  version,
});

test('kanbanColumns returns writable single-choice item fields only', () => {
  const resolved = {
    root: {
      fields: [
        statusField,
        { ...statusField, column: { ...statusField.column, id: 'tags', kind: { ...statusField.column.kind, multiple: true } } },
        { ...statusField, column: { ...statusField.column, id: 'locked' }, uses: { hidden: false, read_only: true } },
      ],
    },
  };

  assert.deepEqual(kanbanColumns(resolved), [statusField]);
});

test('lanes follow view order then choices then No value', () => {
  const view = { kanban: { column: 'status', order: ['Done', 'New', 'Done', 'Removed'] } };
  const items = [card('1', 'Working'), card('2', null), card('3', 'Done')];

  const result = lanes(view, statusField, items);

  assert.deepEqual(result.map(({ value, label, colour }) => ({ value, label, colour })), [
    { value: 'Done', label: 'Done', colour: '#338855' },
    { value: 'New', label: 'New', colour: '#3355aa' },
    { value: 'Working', label: 'Working', colour: '#aa7733' },
    { value: null, label: 'No value', colour: null },
  ]);
  assert.deepEqual(result.map((lane) => lane.items.map((row) => row.item.id)), [['3'], [], ['1'], ['2']]);
});

test('drop on its own lane does nothing', () => {
  assert.equal(drop(card('1', 'Working'), statusField, 'Working'), null);
  assert.equal(drop(card('2', null), statusField, null), null);
});

test('drop builds the one-field optimistic patch', () => {
  assert.deepEqual(drop(card('1', 'Working', 'v1'), statusField, 'Done'), {
    values: { status: 'Done' },
    version: 'v1',
  });
});

test('a stale drop reloads the card', () => {
  const view = { kanban: { column: 'status', order: [] } };
  const before = [card('1', 'Working', 'old-version')];
  const conflict = { item: { id: '1', values: { status: 'Done' } }, version: 'current-version' };

  const current = replaceItem(before, conflict);
  const result = lanes(view, statusField, current);

  assert.equal(result.find((lane) => lane.value === 'Working').items.length, 0);
  assert.equal(result.find((lane) => lane.value === 'Done').items[0].version, 'current-version');
  assert.equal(result.find((lane) => lane.value === 'Done').items[0].item.values.status, 'Done');
  assert.equal(before[0].item.values.status, 'Working');
});

