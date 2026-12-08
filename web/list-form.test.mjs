import test from 'node:test';
import assert from 'node:assert/strict';
import { addButtonName, addEntry, entryLabel, formModel, moveEntry, removeEntry, toInput } from './list-form.js';

const textColumn = (id, name) => ({
  schema: 1,
  id,
  level: 'org',
  name,
  description: '',
  group: '',
  kind: { kind: 'text', multiline: false, max_length: 255 },
  created: { at: '2026-12-03T12:00:00Z', by: { id: 'author', name: 'Ann Tester' } },
  changed: null,
});

const field = (id, name, patch = {}) => ({
  column: textColumn(id, name),
  uses: {
    column: id,
    required: false,
    hidden: false,
    default: null,
    read_only: false,
    indexed: false,
    unique: false,
    ...patch,
  },
});

const resolved = {
  id: 'purchase-order',
  version: 7,
  root: {
    id: 'purchase-order',
    name: 'Purchase order',
    repeating: false,
    fields: [field('title', 'Title')],
    groups: [
      {
        id: 'lines',
        name: 'Lines',
        repeating: true,
        fields: [field('product', 'Product')],
        groups: [
          {
            id: 'serials',
            name: 'Serial numbers',
            repeating: true,
            fields: [field('serial', 'Serial')],
            groups: [],
          },
        ],
      },
    ],
  },
};

const resolvedWithDelivery = {
  ...resolved,
  root: {
    ...resolved.root,
    groups: [{ id: 'delivery', name: 'Delivery', repeating: false, fields: [field('address', 'Address')], groups: [] }],
  },
};

const resolvedWithLineDeliveryPackages = {
  ...resolved,
  root: {
    ...resolved.root,
    groups: [{
      id: 'lines',
      name: 'Lines',
      repeating: true,
      fields: [field('product', 'Product')],
      groups: [{
        id: 'delivery',
        name: 'Delivery',
        repeating: false,
        fields: [field('address', 'Address')],
        groups: [{
          id: 'packages',
          name: 'Packages',
          repeating: true,
          fields: [field('label', 'Label')],
          groups: [],
        }],
      }],
    }],
  },
};

const item = {
  schema: 1,
  id: 'po-1',
  list: 'orders',
  type: { id: 'purchase-order', version: 7 },
  values: { title: 'PO-1042' },
  groups: {
    lines: [
      {
        id: 'line-1',
        values: { product: 'Chair' },
        groups: { serials: [{ id: 'serial-1', values: { serial: 'A1' }, groups: {} }] },
      },
      { id: 'line-2', values: { product: 'Desk' }, groups: { serials: [] } },
    ],
  },
  created: { at: '2026-12-03T12:00:00Z', by: { id: 'author', name: 'Ann Tester' } },
  deleted: null,
};

const entryIds = (model) => {
  const ids = [];
  const visitGroups = (groups) => {
    for (const group of groups) {
      for (const entry of group.entries) {
        ids.push(entry.id);
        visitGroups(entry.groups);
      }
    }
  };
  visitGroups(model.groups);
  return ids;
};

test('formModel makes fields and nested entries ready to draw', () => {
  const model = formModel(resolved, item);

  assert.equal(model.type.id, 'purchase-order');
  assert.equal(model.type.version, 7);
  assert.equal(model.fields[0].value, 'PO-1042');
  assert.equal(model.groups[0].entries[0].fields[0].value, 'Chair');
  assert.equal(model.groups[0].entries[0].groups[0].entries[0].parentEntryId, 'line-1');
});

test('add buttons have distinct names', () => {
  const model = formModel(resolved, item);
  const lines = model.groups[0];

  assert.deepEqual(
    lines.entries.map((entry, index) => addButtonName(entry.groups[0].name, lines.name, index)),
    [
      'Add Serial numbers to Lines 1',
      'Add Serial numbers to Lines 2',
    ],
  );
  assert.equal(entryLabel('Series', 1), 'Series 2');
});

test('formModel creates the one entry a missing non-repeating group needs', () => {
  const model = formModel(resolvedWithDelivery, null);

  assert.equal(model.groups[0].entries.length, 1);
  assert.equal(model.groups[0].entries[0].parentEntryId, null);
  assert.equal(model.groups[0].entries[0].fields[0].value, null);
  assert.equal(model.groups[0].entries[0].id, null);
});

test('formModel is stable when a stored item omits a non-repeating group', () => {
  const first = formModel(resolvedWithDelivery, item);
  const second = formModel(resolvedWithDelivery, item);

  assert.deepEqual(second, first);
  assert.equal(first.groups[0].entries[0].id, null);
});

test('non-repeating groups refuse entry edits', () => {
  const stored = {
    ...item,
    groups: {
      delivery: [{ id: 'delivery-1', values: { address: 'Main Street' }, groups: {} }],
    },
  };
  const model = formModel(resolvedWithDelivery, stored);

  assert.strictEqual(addEntry(model, 'delivery', null), model);
  assert.strictEqual(moveEntry(model, 'delivery-1', 1), model);
  assert.strictEqual(removeEntry(model, 'delivery-1'), model);
  assert.equal(model.groups[0].entries.length, 1);
});

test('toInput omits the id of a new non-repeating entry', () => {
  const model = formModel(resolvedWithDelivery, item);

  assert.deepEqual(toInput(model).groups.delivery, [
    { values: { address: null }, groups: {} },
  ]);
});

test('a nested entry under a null-id single entry needs no invented parent id', () => {
  const nested = {
    ...resolved,
    root: {
      ...resolved.root,
      groups: [{
        id: 'delivery',
        name: 'Delivery',
        repeating: false,
        fields: [],
        groups: [{ id: 'packages', name: 'Packages', repeating: true, fields: [field('label', 'Label')], groups: [] }],
      }],
    },
  };
  const model = formModel(nested, null);
  const changed = addEntry(model, 'packages', null);

  assert.equal(changed.groups[0].entries[0].id, null);
  assert.equal(changed.groups[0].entries[0].groups[0].entries[0].parentEntryId, null);
  assert.deepEqual(toInput(changed).groups.delivery[0].groups.packages[0], {
    id: changed.groups[0].entries[0].groups[0].entries[0].id,
    values: { label: null },
    groups: {},
  });
});

test('add_under_second_lines_single_child_lands_in_second_line', () => {
  let model = formModel(resolvedWithLineDeliveryPackages, null);
  model = addEntry(model, 'lines', null);
  model = addEntry(model, 'lines', null);
  const [firstLine, secondLine] = model.groups[0].entries;
  const secondDelivery = secondLine.groups[0].entries[0];

  const changed = addEntry(model, 'packages', secondDelivery.key);

  assert.equal(firstLine.groups[0].entries[0].groups[0].entries.length, 0);
  assert.equal(changed.groups[0].entries[0].groups[0].entries[0].groups[0].entries.length, 0);
  assert.equal(changed.groups[0].entries[1].groups[0].entries[0].groups[0].entries.length, 1);
});

test('moveEntry under nested null-id single entries targets its local parent', () => {
  let model = formModel(resolvedWithLineDeliveryPackages, null);
  model = addEntry(model, 'lines', null);
  model = addEntry(model, 'lines', null);
  const secondDelivery = model.groups[0].entries[1].groups[0].entries[0];
  model = addEntry(model, 'packages', secondDelivery.key);
  model = addEntry(model, 'packages', secondDelivery.key);
  const packages = model.groups[0].entries[1].groups[0].entries[0].groups[0].entries;

  const changed = moveEntry(model, packages[1].key, -1);

  assert.deepEqual(
    changed.groups[0].entries[1].groups[0].entries[0].groups[0].entries.map((entry) => entry.id),
    [packages[1].id, packages[0].id],
  );
  assert.equal(changed.groups[0].entries[0].groups[0].entries[0].groups[0].entries.length, 0);
});

test('removeEntry under nested null-id single entries targets its local parent', () => {
  let model = formModel(resolvedWithLineDeliveryPackages, null);
  model = addEntry(model, 'lines', null);
  model = addEntry(model, 'lines', null);
  const firstDelivery = model.groups[0].entries[0].groups[0].entries[0];
  const secondDelivery = model.groups[0].entries[1].groups[0].entries[0];
  model = addEntry(model, 'packages', firstDelivery.key);
  model = addEntry(model, 'packages', secondDelivery.key);
  const secondPackage = model.groups[0].entries[1].groups[0].entries[0].groups[0].entries[0];

  const changed = removeEntry(model, secondPackage.key);

  assert.equal(changed.groups[0].entries[0].groups[0].entries[0].groups[0].entries.length, 1);
  assert.equal(changed.groups[0].entries[1].groups[0].entries[0].groups[0].entries.length, 0);
});

test('addEntry under a nested entry sets its parent', () => {
  const model = formModel(resolved, item);
  const changed = addEntry(model, 'serials', 'line-1');
  const serials = changed.groups[0].entries[0].groups[0].entries;

  assert.equal(serials.length, 2);
  assert.equal(serials[1].parentEntryId, 'line-1');
  assert.match(serials[1].id, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i);
  assert.equal(model.groups[0].entries[0].groups[0].entries.length, 1);
});

test('moveEntry keeps ids', () => {
  const model = formModel(resolved, item);
  const moved = moveEntry(model, 'line-2', -1);

  assert.deepEqual(moved.groups[0].entries.map((entry) => entry.id), ['line-2', 'line-1']);
  assert.deepEqual(model.groups[0].entries.map((entry) => entry.id), ['line-1', 'line-2']);
});

test('removeEntry drops its children', () => {
  const model = formModel(resolved, item);
  const changed = removeEntry(model, 'line-1');

  assert.deepEqual(entryIds(changed), ['line-2']);
  assert.deepEqual(entryIds(model), ['line-1', 'serial-1', 'line-2']);
});

test('toInput matches the item JSON shape', () => {
  const model = formModel(resolved, item);

  assert.deepEqual(toInput(model), {
    values: { title: 'PO-1042' },
    groups: {
      lines: [
        {
          id: 'line-1',
          values: { product: 'Chair' },
          groups: { serials: [{ id: 'serial-1', values: { serial: 'A1' }, groups: {} }] },
        },
        { id: 'line-2', values: { product: 'Desk' }, groups: { serials: [] } },
      ],
    },
  });
});

test('form operations never mutate their input', () => {
  const model = formModel(resolved, item);
  const snapshot = structuredClone(model);

  addEntry(model, 'lines', null);
  moveEntry(model, 'line-2', -1);
  removeEntry(model, 'serial-1');
  toInput(model);

  assert.deepEqual(model, snapshot);
  assert.deepEqual(item.values, { title: 'PO-1042' });
});
