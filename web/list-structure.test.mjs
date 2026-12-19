import test from 'node:test';
import assert from 'node:assert/strict';
import { editsFromTreeChanges, kindFromChoice } from './list-structure.js';
import { fromResolved } from './type-model.js';

const id = (n) => `00000000-0000-4000-8000-${String(n).padStart(12, '0')}`;
const use = (column, patch = {}) => ({
  column, required: false, hidden: false, default: null, read_only: false, indexed: false, unique: false, ...patch,
});

const A = id(1);
const B = id(2);
const C = id(3);
const G = id(10);
const NEW = id(20);

const original = () => ({
  fields: [use(A), use(B)],
  groups: [{ id: G, name: 'Delivery', repeating: false, fields: [use(C)], groups: [] }],
});

test('edits_from_tree_changes: add, remove, change use, change kind', () => {
  const edited = original();
  // Remove B, change how A is used, add an existing column to the group, add a new column to the item.
  edited.fields = [use(A, { required: true }), use(NEW)];
  edited.groups[0].fields.push(use(id(4)));
  const newColumns = new Map([[NEW, { name: 'Notes', description: '', group: 'General', kind: { kind: 'text', multiline: false, max_length: 255 } }]]);
  const kinds = new Map([[C, { kind: { kind: 'currency', code: 'USD', decimals: 2 }, name: null, choice_renames: {} }]]);
  const edits = editsFromTreeChanges({ original: original(), edited, newColumns, kinds });
  assert.deepEqual(edits, [
    { edit: 'remove', id: B },
    { edit: 'change_use', column: A, uses: use(A, { required: true }) },
    { edit: 'add_field', under: null, column: { source: 'new', ...newColumns.get(NEW) }, uses: use(NEW) },
    { edit: 'add_field', under: G, column: { source: 'existing', id: id(4) }, uses: use(id(4)) },
    { edit: 'change_kind', column: C, kind: { kind: 'currency', code: 'USD', decimals: 2 }, name: null, choice_renames: {} },
  ]);
});

test('edits_from_tree_changes: a new group brings its fields one by one', () => {
  const edited = original();
  const H = id(11);
  edited.groups.push({ id: H, name: 'Billing', repeating: true, fields: [use(NEW)], groups: [] });
  const newColumns = new Map([[NEW, { name: 'Total', description: '', group: 'General', kind: { kind: 'number', decimals: null, min: null, max: null } }]]);
  const edits = editsFromTreeChanges({ original: original(), edited, newColumns });
  assert.deepEqual(edits, [
    { edit: 'add_group', under: null, group: { id: H, name: 'Billing', repeating: true, fields: [], groups: [] } },
    { edit: 'add_field', under: H, column: { source: 'new', ...newColumns.get(NEW) }, uses: use(NEW) },
  ]);
});

test('edits_from_tree_changes: nothing changed, nothing sent; a removed column drops its kind change', () => {
  assert.deepEqual(editsFromTreeChanges({ original: original(), edited: original() }), []);
  const edited = original();
  edited.fields = [use(A)];
  const kinds = new Map([[B, { kind: { kind: 'date', time: false }, name: null, choice_renames: {} }]]);
  assert.deepEqual(editsFromTreeChanges({ original: original(), edited, kinds }), [{ edit: 'remove', id: B }]);
});

test('edits_from_tree_changes: a field taken out of one place and put in another is one move_field edit', () => {
  const edited = original();
  edited.fields = edited.fields.filter((field) => field.column !== B);
  edited.groups[0].fields.push(use(B));
  assert.deepEqual(editsFromTreeChanges({ original: original(), edited }), [
    { edit: 'move_field', column: B, to: G },
  ]);
  // And back out to the item.
  const inside = original();
  inside.fields = inside.fields.filter((field) => field.column !== B);
  inside.groups[0].fields.push(use(B));
  const out = original();
  assert.deepEqual(editsFromTreeChanges({ original: inside, edited: out }), [
    { edit: 'move_field', column: B, to: null },
  ]);
});

test('edits_from_tree_changes: a group switched between single and repeating is one set_repeating edit', () => {
  const edited = original();
  edited.groups[0].repeating = true;
  assert.deepEqual(editsFromTreeChanges({ original: original(), edited }), [
    { edit: 'set_repeating', group: G, repeating: true },
  ]);
  // Switched back to what it was: nothing to send.
  edited.groups[0].repeating = false;
  assert.deepEqual(editsFromTreeChanges({ original: original(), edited }), []);
});

test('fromResolved reads the uses of a resolved root', () => {
  const root = { fields: [{ column: { id: A }, uses: use(A) }], groups: [{ id: G, name: 'Delivery', repeating: false, fields: [{ column: { id: C }, uses: use(C) }], groups: [] }] };
  assert.deepEqual(fromResolved(root), { fields: [use(A)], groups: [{ id: G, name: 'Delivery', repeating: false, fields: [use(C)], groups: [] }] });
  assert.notEqual(fromResolved(root).fields[0], root.fields[0].uses);
});

test('kindFromChoice builds the kinds a person can ask for', () => {
  assert.deepEqual(kindFromChoice('text'), { kind: 'text', multiline: false, max_length: 255 });
  assert.deepEqual(kindFromChoice('date_time'), { kind: 'date', time: true });
  assert.deepEqual(kindFromChoice('currency', { code: 'eur' }), { kind: 'currency', code: 'EUR', decimals: 2 });
  assert.deepEqual(
    kindFromChoice('choice', { choices: 'Open\n\n Done \n', multiple: true }),
    { kind: 'choice', choices: [{ value: 'Open', colour: null }, { value: 'Done', colour: null }], multiple: true },
  );
});
