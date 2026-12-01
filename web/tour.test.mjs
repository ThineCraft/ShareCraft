import test from 'node:test';
import assert from 'node:assert/strict';
import { bubbleSpot, stepText, TOURS, tourFor } from './tour.js';

test('the library and site pages have tours of a few steps', () => {
  assert.equal(tourFor('/library.html'), 'library');
  assert.equal(tourFor('/site.html'), 'site');
  assert.equal(tourFor('/'), null);
  for (const steps of Object.values(TOURS)) {
    assert.ok(steps.length >= 2 && steps.length <= 6);
    for (const step of steps) assert.ok(step.target && step.title && step.text.endsWith('.'));
  }
});

test('the bubble counts its steps', () => {
  assert.equal(stepText(0, 5), 'Step 1 of 5');
  assert.equal(stepText(4, 5), 'Step 5 of 5');
});

test('the bubble goes below, else above, else beside, and stays on screen', () => {
  const view = { width: 1000, height: 800 };
  const bubble = { width: 300, height: 150 };
  assert.deepEqual(bubbleSpot({ left: 100, top: 100, width: 80, height: 30 }, bubble, view), { left: 100, top: 142, side: 'below' });
  assert.deepEqual(bubbleSpot({ left: 100, top: 700, width: 80, height: 30 }, bubble, view), { left: 100, top: 538, side: 'above' });
  assert.equal(bubbleSpot({ left: 100, top: 0, width: 80, height: 800 }, bubble, view).side, 'right');
  assert.equal(bubbleSpot({ left: 900, top: 100, width: 80, height: 30 }, bubble, view).left, 688);
});
