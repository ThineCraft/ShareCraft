import test from 'node:test';
import assert from 'node:assert/strict';
import { WIDTH_LIMITS, emptyMessage, pageNumbers, widthAfterKey } from './flex-table.js';

test('page numbers show the first, the last and the pages round the current one, with gaps as null', () => {
  assert.deepEqual(pageNumbers(2, 25), [1, 2, 3, null, 25]);
  assert.deepEqual(pageNumbers(1, 1), [1]);
  assert.deepEqual(pageNumbers(13, 25), [1, null, 12, 13, 14, null, 25]);
  assert.deepEqual(pageNumbers(25, 25), [1, null, 24, 25]);
  assert.deepEqual(pageNumbers(1, 2), [1, 2]);
});

test('an empty list says there are none, or that none match the filters', () => {
  assert.equal(emptyMessage(false), 'There are no items.');
  assert.equal(emptyMessage(true), 'No items match the filters.');
});

test('the arrow keys move a column width by 10 px within its limits', () => {
  assert.equal(widthAfterKey(100, 'ArrowRight'), 110);
  assert.equal(widthAfterKey(100, 'ArrowLeft'), 90);
  assert.equal(widthAfterKey(WIDTH_LIMITS.min, 'ArrowLeft'), WIDTH_LIMITS.min);
  assert.equal(widthAfterKey(WIDTH_LIMITS.max, 'ArrowRight'), WIDTH_LIMITS.max);
  assert.equal(widthAfterKey(100, 'ArrowUp'), null);
});
