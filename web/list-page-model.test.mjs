import test from 'node:test';
import assert from 'node:assert/strict';
import { formModel } from './list-form.js';
import { conflictReloadOptions, hydrateResolved, visibleRootFields } from './list-page-model.js';

const column = (id, name) => ({
  schema: 1,
  id,
  name,
  kind: { kind: 'text', multiline: false, max_length: 255 },
});
const uses = (columnId, hidden = false) => ({
  column: columnId,
  required: false,
  hidden,
  default: null,
  read_only: false,
  indexed: false,
  unique: false,
});

test('real resolved route shape keeps full columns through nested groups', () => {
  const title = column('title', 'Title');
  const secret = column('secret', 'Secret');
  const line = column('line', 'Line');
  const serial = column('serial', 'Serial');
  const fixture = {
    id: 'type',
    version: 3,
    root: {
      id: 'type',
      name: 'Item',
      repeating: false,
      fields: [{ column: title, uses: uses(title.id) }, { column: secret, uses: uses(secret.id, true) }],
      groups: [{
        id: 'lines',
        name: 'Lines',
        repeating: true,
        fields: [{ column: line, uses: uses(line.id) }],
        groups: [{
          id: 'serials',
          name: 'Serials',
          repeating: true,
          fields: [{ column: serial, uses: uses(serial.id) }],
          groups: [],
        }],
      }],
    },
  };

  const resolved = hydrateResolved(fixture, new Map());
  const model = formModel(resolved);

  assert.deepEqual(model.fields[0].column, title);
  assert.deepEqual(model.groups[0].definition.fields[0].column, line);
  assert.deepEqual(model.groups[0].definition.groups[0].fields[0].column, serial);
  assert.deepEqual(visibleRootFields(resolved).map((field) => field.column.id), ['title']);
});

test('legacy id-only fields still hydrate from the column map', () => {
  const title = column('title', 'Title');
  const resolved = hydrateResolved({
    id: 'type', version: 1,
    root: { id: 'type', name: 'Item', repeating: false, fields: [{ column: title.id, uses: uses(title.id) }], groups: [] },
  }, new Map([[title.id, title]]));
  assert.equal(resolved.root.fields[0].column, title);
});

test('conflict reload does not ask to discard the same changes twice', () => {
  assert.deepEqual(conflictReloadOptions(), { discard: false });
});
