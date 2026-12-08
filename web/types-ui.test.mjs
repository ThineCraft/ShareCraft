import test from 'node:test';
import assert from 'node:assert/strict';
import {
  addLocationLabel,
  currencyCodeProblem,
  lookupDefaultMatches,
  lookupDefaultQuery,
  movedFocusAction,
  typeSavedMessage,
} from './types-ui.js';

test('lookup defaults search the target list by its shown column', () => {
  const kind = { kind: 'lookup', list: 'target-list', shown: 'shown-col' };
  assert.deepEqual(lookupDefaultQuery(kind, '  acme '), {
    filters: [{ column: 'shown-col', condition: { op: 'contains', text: 'acme' } }],
    offset: 0,
    limit: 100,
    tz: 'UTC',
  });
  assert.deepEqual(lookupDefaultQuery(kind, '').filters, []);
  const answer = {
    items: [
      { id: 'a', version: 'v1', values: { 'shown-col': 'Acme <b>Ltd</b>' } },
      { id: 'b', values: { 'shown-col': null } },
      { item: { id: 'c', values: { 'shown-col': 'Corp' } }, version: 'v2' },
    ],
  };
  assert.deepEqual(lookupDefaultMatches(answer, kind), [
    { id: 'a', shown: 'Acme <b>Ltd</b>', list: 'target-list' },
    { id: 'c', shown: 'Corp', list: 'target-list' },
  ]);
  assert.deepEqual(lookupDefaultMatches(null, kind), []);
});

test('type status names additions and edits', () => {
  assert.equal(typeSavedMessage(false), 'The content type was saved.');
  assert.equal(typeSavedMessage(true), 'The content type was saved.');
});

test('currency codes are three capital letters', () => {
  assert.equal(currencyCodeProblem('USD'), '');
  for (const code of ['US', 'usd', 'US1', 'EURO', '\u{20ac}EU']) assert.match(currencyCodeProblem(code), /three capital letters/);
});

test('structure controls name their destination and keep a usable move button focused', () => {
  assert.equal(addLocationLabel('Lines'), 'Add to Lines');
  assert.equal(movedFocusAction('up', false), 'up');
  assert.equal(movedFocusAction('up', true), 'down');
  assert.equal(movedFocusAction('down', true), 'up');
});
