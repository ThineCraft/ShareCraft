import test from 'node:test';
import assert from 'node:assert/strict';

import { editable, finishEdit, primarySortAria, startEdit } from './grid-model.js';

const field = (kind, patch = {}) => ({
  column: { id: `${kind.kind}-column`, name: kind.kind, kind },
  uses: { hidden: false, read_only: false, ...patch },
});

test('lookups and people are not editable in the grid', () => {
  assert.equal(editable(field({ kind: 'lookup', list: 'products', multiple: false })), false);
  assert.equal(editable(field({ kind: 'person', multiple: false })), false);
});

test('multiline text is not editable in the grid', () => {
  assert.equal(editable(field({ kind: 'text', multiline: true, max_length: 2000 })), false);
  assert.equal(editable(field({ kind: 'text', multiline: false, max_length: 255 })), true);
});

test('date-time fields open the form instead of a raw UTC grid input', () => {
  assert.equal(editable(field({ kind: 'date', time: true })), false);
  assert.equal(editable(field({ kind: 'date', time: false })), true);
});

test('finishEdit refuses 2026-02-30', () => {
  const date = field({ kind: 'date', time: false });
  const edit = startEdit({ item: { id: 'item-1', values: { 'date-column': '2026-02-28' } }, version: 'v1' }, date);

  assert.deepEqual(finishEdit(edit, '2026-02-30'), {
    ok: false,
    reason: 'Enter a real date as YYYY-MM-DD.',
  });
});

test('startEdit returns the documented edit shape', () => {
  const title = field({ kind: 'text', multiline: false, max_length: 100 });

  assert.deepEqual(startEdit({ item: { id: 'item-1', values: { 'text-column': 'Draft' } }, version: 'v2' }, title), {
    itemId: 'item-1',
    columnId: 'text-column',
    version: 'v2',
    text: 'Draft',
  });
});

test('finishEdit keeps decimal values as strings', () => {
  const amount = field({ kind: 'number', decimals: 2, min: null, max: null });
  const edit = startEdit({ item: { id: 'item-1', values: { 'number-column': '4.00' } }, version: 'v7' }, amount);

  assert.deepEqual(finishEdit(edit, '+007.5'), {
    ok: true,
    patch: { values: { 'number-column': '7.50' }, version: 'v7' },
  });
});

test('only the main sort header gets aria-sort', () => {
  const view = {
    sort: [
      { column: 'title', descending: true },
      { column: 'status', descending: false },
    ],
  };

  assert.equal(primarySortAria(view, 'title'), 'descending');
  assert.equal(primarySortAria(view, 'status'), null);
  assert.equal(primarySortAria(view, 'amount'), null);
});
