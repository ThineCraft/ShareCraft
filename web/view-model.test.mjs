import test from 'node:test';
import assert from 'node:assert/strict';
import {
  RELATIVE_PERIODS,
  conditionsFor,
  cycleSort,
  defaultView,
  filterChips,
  fitToType,
  harvestLabels,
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
      columns: [{ column: 'title', width: null }, { column: 'secret', width: null }],
      filters: [],
      sort: [{ column: 'status', descending: true }],
    }),
    dropped: 3,
  });
});

test('fitToType keeps hidden and repeating-group filters like the server', () => {
  const saved = view({
    columns: [{ column: 'title', width: null }, { column: 'quantity', width: null }],
    filters: [
      { column: 'quantity', condition: { op: 'range', min: '2', max: null } },
      { column: 'secret', condition: { op: 'contains', text: 'x' } },
    ],
    sort: [{ column: 'secret', descending: false }],
  });

  const fitted = fitToType(saved, resolved);
  assert.equal(fitted.dropped, 0);
  assert.deepEqual(fitted.view, saved);
  // The loaded view equals the saved one, so nothing is resent as an override.
  assert.deepEqual(toQuery(fitted.view, 0, 'UTC', saved, resolved), {
    view: 'view-1',
    offset: 0,
    limit: 50,
    tz: 'UTC',
  });
});

test('fitToType refuses group sort keys and multi-value sorts, as the server does', () => {
  const tree = structuredClone(resolved);
  tree.root.fields.push(field('tags', 'Tags', { kind: 'choice', multiple: true, choices: [] }));
  const fitted = fitToType(view({
    sort: [
      { column: 'quantity', descending: false },
      { column: 'tags', descending: false },
      { column: 'order-date', descending: true },
    ],
  }), tree);
  assert.deepEqual(fitted.view.sort, [{ column: 'order-date', descending: true }]);
  assert.equal(fitted.dropped, 2);
});

test('fitToType falls back to the table when the Kanban field no longer fits', () => {
  const kanban = view({ mode: 'kanban', kanban: { column: 'status', order: [] } });
  assert.deepEqual(fitToType(kanban, resolved).view, kanban);

  const gone = view({ mode: 'kanban', kanban: { column: 'removed', order: [] } });
  const fitted = fitToType(gone, resolved);
  assert.equal(fitted.view.mode, 'table');
  assert.equal(fitted.view.kanban, null);
  assert.equal(fitted.dropped, 0);

  const notChoice = fitToType(view({ mode: 'kanban', kanban: { column: 'title', order: [] } }), resolved);
  assert.equal(notChoice.view.mode, 'table');
});

test('toQuery with the type compares with the saved view as fitted', () => {
  const saved = view({
    filters: [
      { column: 'removed', condition: { op: 'contains', text: 'old' } },
      { column: 'status', condition: { op: 'any_of', values: ['Sent'] } },
    ],
  });
  const loaded = fitToType(saved, resolved).view;
  assert.deepEqual(toQuery(loaded, 0, 'UTC', saved, resolved), {
    view: 'view-1',
    offset: 0,
    limit: 50,
    tz: 'UTC',
  });
  // Without the type the stale filter would make it look changed.
  assert.ok('filters' in toQuery(loaded, 0, 'UTC', saved));
});

test('filterChips names people and lookup items from loaded rows', () => {
  const tree = structuredClone(resolved);
  tree.root.fields.push(field('approver', 'Approved by', { kind: 'person', multiple: true }));
  tree.root.groups[0].fields.push(field('product', 'Product', { kind: 'lookup', list: 'p', shown: 's' }));
  const labels = harvestLabels([
    { id: 'i1', version: 'v', values: { approver: [{ id: 'u1', name: 'Ann <i>' }] } },
    { item: { id: 'i2', values: { approver: null }, groups: { lines: [{ values: { product: { id: 'p1', shown: 'Widget' } } }] } } },
  ]);
  assert.deepEqual([...labels], [['u1', 'Ann <i>'], ['p1', 'Widget']]);

  const filtered = view({
    filters: [
      { column: 'approver', condition: { op: 'any_of_ids', ids: ['u1', 'u2'] } },
      { column: 'product', condition: { op: 'any_of_ids', ids: ['p1'] } },
      { column: 'quantity', condition: { op: 'range', min: '1', max: null } },
    ],
  });
  assert.deepEqual(filterChips(filtered, tree, 'en-US', labels), [
    { columnId: 'approver', text: 'Approved by: Ann <i> and 1 more' },
    { columnId: 'product', text: 'Product: Widget' },
    { columnId: 'quantity', text: 'Quantity: At least 1' },
  ]);
  assert.deepEqual(filterChips(filtered, tree, 'en-US').map(({ text }) => text)[0], 'Approved by: 2 selected');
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
