import test from 'node:test';
import assert from 'node:assert/strict';
import { arriveDelay, fleeStep, leavesForPage, motionOf, MOTIONS } from './flee.js';

test('motion follows the choice, else the device', () => {
  assert.deepEqual(MOTIONS, ['lively', 'calm', 'off']);
  assert.equal(motionOf('calm', false), 'calm');
  assert.equal(motionOf('lively', true), 'lively');
  assert.equal(motionOf(null, false), 'lively');
  assert.equal(motionOf('bouncy', true), 'off');
});

test('things flee straight away from the pick, the far ones later', () => {
  const pick = { left: 100, top: 100, width: 100, height: 20 };
  const right = fleeStep(pick, { left: 400, top: 100, width: 100, height: 20 });
  assert.deepEqual([right.x, right.y], [40, 0]);
  const above = fleeStep(pick, { left: 100, top: 0, width: 100, height: 20 });
  assert.deepEqual([above.x, above.y], [0, -40]);
  assert.ok(right.delay > above.delay);
  assert.ok(fleeStep(pick, { left: 5000, top: 0, width: 1, height: 1 }).delay <= 120);
  assert.deepEqual(fleeStep(pick, pick), { x: 0, y: 20, delay: 0 });
});

test('arrivals come 30 ms apart, 300 ms at most', () => {
  assert.equal(arriveDelay(0), 0);
  assert.equal(arriveDelay(3), 90);
  assert.equal(arriveDelay(40), 300);
  assert.equal(arriveDelay(-2), 0);
});

test('only plain clicks on links to other pages of this site scatter the page', () => {
  const here = new URL('https://share.example/library.html?id=1');
  const click = (extra = {}) => ({ defaultPrevented: false, button: 0, ctrlKey: false, metaKey: false, shiftKey: false, altKey: false, ...extra });
  const link = (href, attributes = {}) => ({ href, target: attributes.target ?? '', hasAttribute: (name) => name in attributes });
  assert.equal(leavesForPage(click(), link('/site.html?id=2'), here), true);
  assert.equal(leavesForPage(click(), link('/library.html?id=2'), here), true);
  assert.equal(leavesForPage(click(), link('/library.html?id=1#top'), here), false);
  assert.equal(leavesForPage(click({ ctrlKey: true }), link('/site.html'), here), false);
  assert.equal(leavesForPage(click({ button: 1 }), link('/site.html'), here), false);
  assert.equal(leavesForPage(click({ defaultPrevented: true }), link('/site.html'), here), false);
  assert.equal(leavesForPage(click(), link('/site.html', { target: '_blank' }), here), false);
  assert.equal(leavesForPage(click(), link('/api/nodes/1/content', {}), here), false);
  assert.equal(leavesForPage(click(), link('/file.html', { download: '' }), here), false);
  assert.equal(leavesForPage(click(), link('/file.html', { 'data-no-flee': '' }), here), false);
  assert.equal(leavesForPage(click(), link('https://elsewhere.example/'), here), false);
  assert.equal(leavesForPage(click(), link('mailto:a@b.c'), here), false);
  assert.equal(leavesForPage(click(), null, here), false);
});

test('a new page comes in from the side its depth says', async () => {
  const { directionOf } = await import('./flee.js');
  assert.equal(directionOf('/', '/site.html'), 'deeper');
  assert.equal(directionOf('/site.html', '/library.html'), 'deeper');
  assert.equal(directionOf('/file.html', '/library.html'), 'up');
  assert.equal(directionOf('/library.html', '/library.html'), 'across');
  assert.equal(directionOf('/library.html', '/library.html', { up: true }), 'up');
  assert.equal(directionOf('/', '/admin.html'), 'across');
});

test('a flight ends on the target, shrunk to its size within bounds', async () => {
  const { flightPath } = await import('./flee.js');
  const row = { left: 0, top: 100, width: 600, height: 40 };
  const bin = { left: 700, top: 20, width: 60, height: 30 };
  assert.deepEqual(flightPath(row, bin), { x: 430, y: -85, scale: 0.1 });
  assert.equal(flightPath({ left: 0, top: 0, width: 100, height: 10 }, bin).scale, 0.2);
  assert.equal(flightPath({ left: 0, top: 0, width: 5000, height: 10 }, bin).scale, 0.05);
});
