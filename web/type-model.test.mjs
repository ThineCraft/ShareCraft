import test from 'node:test';
import assert from 'node:assert/strict';
import {
  addField,
  addGroup,
  depth,
  diffFromParent,
  emptyType,
  moveNode,
  removeNode,
  setUse,
} from './type-model.js';

const column = (id, name = id) => ({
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

const use = (id, patch = {}) => ({
  column: id,
  required: false,
  hidden: false,
  default: null,
  read_only: false,
  indexed: false,
  unique: false,
  ...patch,
});

const group = (id, name, fields = [], groups = []) => ({ id, name, repeating: true, fields, groups });

test('emptyType makes the editable base shape', () => {
  assert.deepEqual(emptyType({ site: 'site-1' }), {
    level: { site: 'site-1' },
    name: '',
    fields: [],
    groups: [],
  });
});

test('addGroup nests to five levels and refuses the sixth', () => {
  let type = emptyType('org');
  let parentId = null;
  for (let level = 1; level <= 5; level += 1) {
    type = addGroup(type, parentId, `Level ${level}`, true);
    let nested = type.groups[0];
    while (nested.groups.length > 0) nested = nested.groups[0];
    parentId = nested.id;
  }

  assert.equal(depth(type), 5);
  assert.throws(() => addGroup(type, parentId, 'Level 6', true), {
    name: 'RangeError',
    message: 'Groups may be nested at most 5 levels deep.',
  });
});

test('addField and setUse make complete field uses at the requested level', () => {
  const withGroup = { ...emptyType('org'), groups: [group('details', 'Details')] };
  const withField = addField(withGroup, 'details', column('title', 'Title'));
  const changed = setUse(withField, 'title', { required: true, unique: true, column: 'other' });

  assert.deepEqual(withField.groups[0].fields, [use('title')]);
  assert.deepEqual(changed.groups[0].fields, [use('title', { required: true, unique: true })]);
});

test('moveNode keeps ids', () => {
  const type = {
    ...emptyType('org'),
    fields: [use('first'), use('second'), use('third')],
    groups: [group('one', 'One'), group('two', 'Two')],
  };

  const fieldsMoved = moveNode(type, 'third', -1);
  const groupsMoved = moveNode(fieldsMoved, 'one', 1);

  assert.deepEqual(groupsMoved.fields.map((field) => field.column), ['first', 'third', 'second']);
  assert.deepEqual(groupsMoved.groups.map((entry) => entry.id), ['two', 'one']);
});

test('removeNode removes children', () => {
  const type = {
    ...emptyType('org'),
    groups: [group('lines', 'Lines', [use('quantity')], [group('serials', 'Serials', [use('serial')])])],
  };

  assert.deepEqual(removeNode(type, 'lines').groups, []);
});

test('diffFromParent gives AddField, Remove and ChangeUse', () => {
  const parent = {
    ...emptyType('org'),
    fields: [use('title'), use('obsolete')],
  };
  const edited = {
    ...parent,
    fields: [use('title', { required: true }), use('amount')],
  };

  assert.deepEqual(diffFromParent(parent, edited), [
    { change: 'remove', id: 'obsolete' },
    { change: 'change_use', column: 'title', field: use('title', { required: true }) },
    { change: 'add_field', under: null, field: use('amount') },
  ]);
});

test('diffFromParent carries a newly added group as one AddGroup change', () => {
  const parent = emptyType('org');
  const added = group('lines', 'Lines', [use('quantity')], [group('serials', 'Serials', [use('serial')])]);
  const edited = { ...parent, groups: [added] };

  assert.deepEqual(diffFromParent(parent, edited), [
    { change: 'add_group', under: null, group: added },
  ]);
});

test('diffFromParent ignores sibling reorder because column order belongs to the view', () => {
  const parent = {
    ...emptyType('org'),
    fields: [use('title'), use('amount')],
  };
  const edited = {
    ...parent,
    fields: [use('amount'), use('title')],
  };

  assert.deepEqual(diffFromParent(parent, edited), []);
});

test('functions never mutate their input', () => {
  const original = {
    ...emptyType('org'),
    fields: [use('title')],
    groups: [group('details', 'Details', [use('note')])],
  };
  const snapshot = structuredClone(original);

  addField(original, null, column('amount'));
  addGroup(original, 'details', 'More', false);
  moveNode(original, 'details', -1);
  removeNode(original, 'note');
  setUse(original, 'title', { hidden: true });
  diffFromParent(original, { ...original, fields: [] });

  assert.deepEqual(original, snapshot);
});
