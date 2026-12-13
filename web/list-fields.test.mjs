import test from 'node:test';
import assert from 'node:assert/strict';
import { collectColumns, hydrateResolved, visibleRootFields } from './list-fields.js';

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

  assert.deepEqual(resolved, fixture);
  assert.deepEqual(visibleRootFields(resolved).map((field) => field.column.id), ['title']);
  // Filters can name hidden fields and fields in groups.
  assert.deepEqual([...collectColumns(resolved.root, new Map())], [
    ['title', title], ['secret', secret], ['line', line], ['serial', serial],
  ]);
});

test('legacy id-only fields still hydrate from the column map', () => {
  const title = column('title', 'Title');
  const resolved = hydrateResolved({
    id: 'type', version: 1,
    root: { id: 'type', name: 'Item', repeating: false, fields: [{ column: title.id, uses: uses(title.id) }], groups: [] },
  }, new Map([[title.id, title]]));
  assert.equal(resolved.root.fields[0].column, title);
});

test('a field whose column is not known is left out', () => {
  const resolved = hydrateResolved({
    id: 'type', version: 1,
    root: { id: 'type', name: 'Item', repeating: false, fields: [{ column: 'gone', uses: uses('gone') }], groups: [] },
  }, new Map());
  assert.deepEqual(visibleRootFields(resolved), []);
  assert.equal(collectColumns(resolved.root, new Map()).size, 0);
});
