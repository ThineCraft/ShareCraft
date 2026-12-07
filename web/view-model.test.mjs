import test from 'node:test';
import assert from 'node:assert/strict';
import {
  RELATIVE_PERIODS,
  conditionsFor,
  cycleSort,
  defaultView,
  filterChips,
  fitToType,
  moveColumn,
  resetToParent,
  setFilter,
  setWidth,
  toQuery,
  toggleColumn,
  togglePin,
} from './view-model.js';

const field = (id, name, kind, hidden = false) => ({
  column: { id, name, kind },
  uses: { column: id, hidden },
});

const resolved = {
  id: 'type-1',
  version: 1,
  root: {
    id: 'type-1',
    name: 'Order',
    repeating: false,
    fields: [
      field('title', 'Title', { kind: 'text', multiline: false, max_length: 255 }),
      field('status', 'Status', {
        kind: 'choice',
        multiple: false,
        choices: [{ value: 'Approved', colour: null }, { value: 'Sent', colour: null }],
      }),
      field('order-date', 'Order date', { kind: 'date', time: false }),
      field('secret', 'Secret', { kind: 'text', multiline: false, max_length: 255 }, true),
    ],
    groups: [{
      id: 'lines',
      name: 'Lines',
      repeating: true,
      fields: [field('quantity', 'Quantity', { kind: 'number', decimals: 0, min: null, max: null })],
      groups: [],
    }],
  },
};

const view = (changes = {}) => ({
  id: 'view-1',
  name: 'Orders',
  parent: null,
  columns: [{ column: 'title', width: null }, { column: 'status', width: 160 }],
  filters: [],
  sort: [],
  page_size: 50,
  mode: 'table',
  kanban: null,
  pinned: [],
  ...changes,
});

test('defaultView uses visible item-level fields in type order', () => {
  assert.deepEqual(defaultView(resolved), {
    id: null,
    name: 'All items',
    parent: null,
    columns: [
      { column: 'title', width: null },
      { column: 'status', width: null },
      { column: 'order-date', width: null },
    ],
    filters: [],
    sort: [],
    page_size: 50,
    mode: 'table',
    kanban: null,
    pinned: [],
  });
});

test('cycleSort goes ascending, descending, off', () => {
  const ascending = cycleSort(view(), 'title', false);
  const descending = cycleSort(ascending, 'title', false);
  const off = cycleSort(descending, 'title', false);

  assert.deepEqual(ascending.sort, [{ column: 'title', descending: false }]);
  assert.deepEqual(descending.sort, [{ column: 'title', descending: true }]);
  assert.deepEqual(off.sort, []);
});

test('shift adds a second key and keeps priority', () => {
  const original = view({ sort: [{ column: 'status', descending: false }] });

  assert.deepEqual(cycleSort(original, 'order-date', true).sort, [
    { column: 'status', descending: false },
    { column: 'order-date', descending: false },
  ]);
});

test('sixth sort key is refused', () => {
  const original = view({
    sort: ['one', 'two', 'three', 'four', 'five'].map((column) => ({ column, descending: false })),
  });

  assert.deepEqual(cycleSort(original, 'six', true), original);
});

test('range of exactly zero is kept', () => {
  const filtered = setFilter(view(), 'amount', { op: 'range', min: '0', max: '0' });

  assert.deepEqual(filtered.filters, [{
    column: 'amount',
    condition: { op: 'range', min: '0', max: '0' },
  }]);
  assert.deepEqual(toQuery(filtered, 0, 'America/Port_of_Spain'), {
    view: 'view-1',
    filters: filtered.filters,
    sort: [],
    offset: 0,
    limit: 50,
    tz: 'America/Port_of_Spain',
  });
});

test('toQuery leaves out unchanged filters and sort', () => {
  const saved = view({
    filters: [{ column: 'status', condition: { op: 'any_of', values: ['Approved'] } }],
    sort: [{ column: 'order-date', descending: true }],
  });

  assert.deepEqual(toQuery(structuredClone(saved), 25, 'UTC', saved), {
    view: 'view-1',
    offset: 25,
    limit: 50,
    tz: 'UTC',
  });
});

test('toQuery sends a cleared filter list', () => {
  const saved = view({
    filters: [{ column: 'status', condition: { op: 'any_of', values: ['Approved'] } }],
    sort: [{ column: 'order-date', descending: true }],
  });
  const cleared = view({ filters: [], sort: structuredClone(saved.sort) });

  assert.deepEqual(toQuery(cleared, 0, 'UTC', saved), {
    view: 'view-1',
    filters: [],
    offset: 0,
    limit: 50,
    tz: 'UTC',
  });
});

test('fitToType drops a removed column and counts it', () => {
  const original = view({
    columns: [
      { column: 'title', width: null },
      { column: 'removed', width: 200 },
      { column: 'secret', width: null },
    ],
    filters: [
      { column: 'removed', condition: { op: 'contains', text: 'old' } },
      { column: 'title', condition: { op: 'range', min: '1', max: '2' } },
    ],
    sort: [
      { column: 'removed', descending: false },
      { column: 'status', descending: true },
    ],
  });

  assert.deepEqual(fitToType(original, resolved), {
    view: view({
      columns: [{ column: 'title', width: null }],
      filters: [],
      sort: [{ column: 'status', descending: true }],
    }),
    dropped: 3,
  });
});

test('setFilter replaces and removes one column', () => {
  const original = view({
    filters: [
      { column: 'status', condition: { op: 'any_of', values: ['Approved'] } },
      { column: 'order-date', condition: { op: 'relative', period: 'this_month' } },
    ],
  });
  const replaced = setFilter(original, 'status', { op: 'any_of', values: ['Sent'] });

  assert.deepEqual(replaced.filters, [
    { column: 'status', condition: { op: 'any_of', values: ['Sent'] } },
    { column: 'order-date', condition: { op: 'relative', period: 'this_month' } },
  ]);
  assert.deepEqual(setFilter(replaced, 'status', null).filters, [
    { column: 'order-date', condition: { op: 'relative', period: 'this_month' } },
  ]);
});

test('setWidth clamps', () => {
  assert.equal(setWidth(view(), 'title', 20).columns[0].width, 60);
  assert.equal(setWidth(view(), 'title', 900).columns[0].width, 800);
  assert.equal(setWidth(view(), 'title', 123.6).columns[0].width, 124);
});

test('resetToParent keeps id, name and parent', () => {
  const personal = view({
    id: 'personal-1',
    name: 'My orders',
    parent: 'shared-1',
    filters: [{ column: 'status', condition: { op: 'any_of', values: ['Sent'] } }],
    pinned: ['item-mine'],
  });
  const parent = view({
    id: 'shared-1',
    name: 'Team orders',
    columns: [{ column: 'status', width: 240 }],
    filters: [{ column: 'status', condition: { op: 'any_of', values: ['Approved'] } }],
    sort: [{ column: 'status', descending: true }],
    page_size: 100,
    mode: 'kanban',
    kanban: { column: 'status', order: ['Approved', 'Sent'] },
    pinned: ['item-team'],
  });

  assert.deepEqual(resetToParent(personal, parent), {
    id: 'personal-1',
    name: 'My orders',
    parent: 'shared-1',
    columns: [{ column: 'status', width: 240 }],
    filters: [{ column: 'status', condition: { op: 'any_of', values: ['Approved'] } }],
    sort: [{ column: 'status', descending: true }],
    page_size: 100,
    mode: 'kanban',
    kanban: { column: 'status', order: ['Approved', 'Sent'] },
    pinned: ['item-team'],
  });
});

test('conditionsFor matches each kind', () => {
  const cases = [
    [{ kind: 'text' }, ['contains']],
    [{ kind: 'number' }, ['range']],
    [{ kind: 'currency' }, ['range']],
    [{ kind: 'date' }, ['between', 'relative']],
    [{ kind: 'yes_no' }, ['is']],
    [{ kind: 'choice' }, ['any_of']],
    [{ kind: 'person' }, ['any_of_ids']],
    [{ kind: 'lookup' }, ['any_of_ids']],
    [{ kind: 'unknown' }, []],
  ];

  for (const [kind, expected] of cases) {
    assert.deepEqual(conditionsFor({ id: kind.kind, name: kind.kind, kind }), expected);
  }
});

test('filterChips names relative periods', () => {
  const filtered = view({
    filters: [
      { column: 'status', condition: { op: 'any_of', values: ['Approved', 'Sent'] } },
      { column: 'order-date', condition: { op: 'relative', period: 'last_month' } },
    ],
  });

  assert.deepEqual(RELATIVE_PERIODS, [
    { id: 'today', label: 'Today' },
    { id: 'yesterday', label: 'Yesterday' },
    { id: 'this_week', label: 'This week' },
    { id: 'last_week', label: 'Last week' },
    { id: 'this_month', label: 'This month' },
    { id: 'last_month', label: 'Last month' },
    { id: 'this_year', label: 'This year' },
    { id: 'last_year', label: 'Last year' },
  ]);
  assert.deepEqual(filterChips(filtered, resolved, 'en-US'), [
    { columnId: 'status', text: 'Status: Approved, Sent' },
    { columnId: 'order-date', text: 'Order date: Last month' },
  ]);
});

test('functions never mutate their input', () => {
  const originalResolved = structuredClone(resolved);
  const original = view({
    filters: [{ column: 'status', condition: { op: 'any_of', values: ['Approved'] } }],
    sort: [{ column: 'status', descending: false }],
    pinned: ['item-1'],
  });
  const snapshot = structuredClone(original);
  const parent = view({ id: 'parent', name: 'Parent', pinned: ['item-2'] });
  const parentSnapshot = structuredClone(parent);

  defaultView(resolved);
  setFilter(original, 'status', null);
  cycleSort(original, 'status', true);
  moveColumn(original, 'title', 1);
  toggleColumn(original, 'status');
  setWidth(original, 'title', 300);
  togglePin(original, 'item-2');
  resetToParent(original, parent);
  toQuery(original, 25, 'UTC');
  fitToType(original, resolved);
  filterChips(original, resolved, 'en-US');

  assert.deepEqual(resolved, originalResolved);
  assert.deepEqual(original, snapshot);
  assert.deepEqual(parent, parentSnapshot);
});

test('column and pin helpers update their JSON settings', () => {
  const moved = moveColumn(view(), 'title', 1);
  assert.deepEqual(moved.columns.map(({ column }) => column), ['status', 'title']);

  const hidden = toggleColumn(moved, 'status');
  assert.deepEqual(hidden.columns, [{ column: 'title', width: null }]);
  assert.deepEqual(toggleColumn(hidden, 'status').columns, [
    { column: 'title', width: null },
    { column: 'status', width: null },
  ]);

  const pinned = togglePin(view(), 'item-1');
  assert.deepEqual(pinned.pinned, ['item-1']);
  assert.deepEqual(togglePin(pinned, 'item-1').pinned, []);
  const full = view({ pinned: Array.from({ length: 50 }, (_, index) => `item-${index}`) });
  assert.deepEqual(togglePin(full, 'item-50'), full);
});
