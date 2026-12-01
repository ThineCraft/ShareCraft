import test from 'node:test';
import assert from 'node:assert/strict';
import { afterUse, keyWords, tipText } from './tips.js';

test('shortcuts are said the way the keys are labelled', () => {
  assert.equal(keyWords('Control+K /'), 'Ctrl+K');
  assert.equal(keyWords('Meta+K /'), '⌘K');
  assert.equal(keyWords('Control+Shift+F'), 'Ctrl+Shift+F');
  assert.equal(keyWords('ArrowLeft'), '←');
  assert.equal(keyWords('F2'), 'F2');
  assert.equal(keyWords('?'), '?');
  assert.equal(keyWords(''), null);
  assert.equal(keyWords(null), null);
});

test('the tip comes on the second mouse use, once', () => {
  let step = afterUse({}, 'F2');
  assert.equal(step.tip, false);
  step = afterUse(step.state, 'F2');
  assert.equal(step.tip, true);
  step = afterUse(step.state, 'F2');
  assert.equal(step.tip, false);
  assert.equal(afterUse(null, 'X').state.X, 1);
});

test('the tip names the control, briefly', () => {
  assert.equal(tipText('Ctrl+K', 'Search or jump to'), 'Tip: Ctrl+K does that too (Search or jump to).');
  assert.equal(tipText('F2', ''), 'Tip: F2 does that too.');
});
