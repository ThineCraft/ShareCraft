import test from 'node:test';
import assert from 'node:assert/strict';
import { ringBox } from './glide.js';

test('the ring sits a little outside the card, in page coordinates', () => {
  assert.deepEqual(ringBox({ left: 100, top: 50, width: 200, height: 120 }), { left: 96, top: 46, width: 208, height: 128 });
  assert.deepEqual(ringBox({ left: 100, top: 50, width: 200, height: 120 }, { x: 0, y: 300 }, 0), { left: 100, top: 350, width: 200, height: 120 });
});