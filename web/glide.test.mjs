import test from 'node:test';
import assert from 'node:assert/strict';
import { ringBox } from './glide.js';

test('the ring sits a little outside the card, in page coordinates', () => {
  assert.deepEqual(ringBox({ left: 100, top: 50, width: 200, height: 120 }), { left: 96, top: 46, width: 208, height: 128 });
  assert.deepEqual(ringBox({ left: 100, top: 50, width: 200, height: 120 }, { x: 0, y: 300 }, 0), { left: 100, top: 350, width: 200, height: 120 });
});
test('a card leans towards the pointer, at most four degrees', async () => {
  const { tiltFor } = await import('./glide.js');
  const card = { left: 0, top: 0, width: 200, height: 100 };
  assert.deepEqual(tiltFor(100, 50, card), { x: 0, y: 0 });
  assert.deepEqual(tiltFor(200, 50, card), { x: 0, y: 4 });
  assert.deepEqual(tiltFor(0, 0, card), { x: 4, y: -4 });
  assert.deepEqual(tiltFor(500, 500, card), { x: -4, y: 4 });
  assert.deepEqual(tiltFor(1, 1, { left: 0, top: 0, width: 0, height: 0 }), { x: 0, y: 0 });
});
