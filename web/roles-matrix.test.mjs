import test from 'node:test';
import assert from 'node:assert/strict';
import { PERMS } from './common.js';
import { copyName, PERM_HELP, roleMatrix } from './roles-matrix.js';

test('roleMatrix: built-in roles first as given, custom ones by how much they allow', () => {
  const rows = roleMatrix([
    { id: 'c1', name: 'Uploader', builtin: false, perms: ['view', 'add'] },
    { id: 'v', name: 'Viewer', builtin: true, perms: ['view'] },
    { id: 'c2', name: 'Curator', builtin: false, perms: ['view', 'add', 'edit', 'unknown'] },
    { id: 'o', name: 'Owner', builtin: true, perms: PERMS },
    { id: 'c3', name: 'Adder', builtin: false, perms: ['view', 'add'] },
  ], PERMS);
  assert.deepEqual(rows.map((row) => row.name), ['Viewer', 'Owner', 'Curator', 'Adder', 'Uploader']);
  assert.deepEqual(rows[2].held, [true, true, true, false, false, false]);
  assert.equal(rows[2].count, 3);
  assert.equal(rows[1].count, PERMS.length);
  assert.deepEqual(roleMatrix(null, PERMS), []);
});

test('every permission has help words', () => {
  for (const perm of PERMS) assert.ok(PERM_HELP[perm], perm);
});

test('copyName finds a free name for a copy, within the length limit', () => {
  assert.equal(copyName('Editor', [{ name: 'Editor' }]), 'Editor (copy)');
  assert.equal(copyName('Editor', [{ name: 'Editor' }, { name: 'editor (COPY)' }]), 'Editor (copy 2)');
  const long = 'x'.repeat(60);
  assert.equal(copyName(long, []).length, 60);
  assert.match(copyName(long, []), / \(copy\)$/);
});