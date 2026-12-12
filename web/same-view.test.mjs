import test from 'node:test';
import assert from 'node:assert/strict';
import { followView } from './same-view.js';

const shared = (id) => ({ id, parent: null, auto: false });
const copy = (id, parent) => ({ id, parent, auto: true });

// Whether the person still sees the same view after each of `views`, the first left out.
function stays(...views) {
  const opened = followView();
  return views.map(opened).map((number, index, all) => index === 0 || number === all[index - 1]).slice(1);
}

test('a view and the person’s copy of it are the same view', () => {
  assert.deepEqual(stays(shared('s'), copy('c', 's'), copy('c', 's'), shared('s')), [true, true, true]);
});

test('a copy that becomes the person’s own view, because the shared one was deleted, is still the same view', () => {
  assert.deepEqual(stays(shared('s'), copy('c', 's'), shared('c')), [true, true]);
});

test('another view is another view, also when the first one comes back', () => {
  assert.deepEqual(stays(shared('s'), shared('t'), copy('c', 't'), shared('u')), [false, true, false]);
  const opened = followView();
  const first = opened(shared('s'));
  opened(shared('t'));
  assert.notEqual(opened(shared('s')), first);
});
