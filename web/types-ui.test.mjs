import test from 'node:test';
import assert from 'node:assert/strict';
import { addLocationLabel, currencyCodeProblem, movedFocusAction, typeSavedMessage } from './types-ui.js';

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
