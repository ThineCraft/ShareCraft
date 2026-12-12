import test from 'node:test';
import assert from 'node:assert/strict';
import { h } from './common.js';
import { dragOrder, targetIndex } from './drag-order.js';
import { keyed } from './keyed.js';
import { standInPage } from './page-stand-in.test.mjs';

const ROW = 40;
const NAMES = ['Title', 'Status', 'Owner', 'Due', 'Amount'];

// Gives `element` a place as the browser would lay it out: one row under the other.
function layOut(element) {
  Object.defineProperties(element, {
    offsetTop: { get: () => element.parentElement.children.indexOf(element) * ROW },
    offsetHeight: { get: () => ROW },
    offsetParent: { get: () => element.parentElement },
  });
  return element;
}

// A list of five rows from the top of the page, in a box that shows `height` of it.
function setup({ height = 1000, redraw = true } = {}) {
  const { body } = standInPage();
  const frames = [];
  globalThis.requestAnimationFrame = (step) => frames.push(step);
  globalThis.cancelAnimationFrame = (id) => {
    frames[id - 1] = null;
  };
  globalThis.getComputedStyle = () => ({ overflowY: 'auto' });
  const list = h('ul');
  Object.assign(list, { clientTop: 0, clientHeight: height, scrollTop: 0 });
  Object.defineProperty(list, 'scrollHeight', { get: () => list.children.length * ROW });
  list.getBoundingClientRect = () => ({ top: 0, bottom: height, height });
  const outer = h('div', { tabindex: '-1' }, list);
  body.append(outer);

  let order = [...NAMES];
  const moves = [];
  const said = [];
  const draw = () => keyed(
    list,
    order.map((key) => ({ key })),
    ({ key }) => layOut(h('li', {}, h('button', { class: 'grip', 'aria-label': key }), h('span', {}, key))),
    () => {},
  );
  draw();
  dragOrder(list, {
    handle: '.grip',
    item: 'li',
    onMove(from, to) {
      moves.push([from, to]);
      if (!redraw) return;
      order.splice(to, 0, ...order.splice(from, 1));
      draw();
    },
    announce: (text) => said.push(text),
  });
  const row = (name) => list.children.find((each) => each.dataset.key === name);
  const grip = (name) => row(name).children[0];
  const at = (clientY, more = {}) => ({ pointerId: 1, clientY, ...more });
  return {
    outer, list, moves, said, row, grip, at, frames,
    names: () => list.children.map((each) => each.dataset.key),
    shifts: () => list.children.map((each) => each.style.transform || ''),
    set(names) {
      order = names;
      draw();
    },
    frame() {
      for (const step of frames.splice(0)) step?.();
    },
  };
}

const boxes = NAMES.map((_, index) => ({ top: index * ROW, bottom: (index + 1) * ROW }));

test('the place for what is dragged: above the first, between two, below the last', () => {
  assert.equal(targetIndex(boxes, -30, 2), 0);
  assert.equal(targetIndex(boxes, 10, 2), 0);
  assert.equal(targetIndex(boxes, 50, 2), 1);
  assert.equal(targetIndex(boxes, 100, 2), 2);
  assert.equal(targetIndex(boxes, 130, 2), 3);
  assert.equal(targetIndex(boxes, 190, 2), 4);
  assert.equal(targetIndex(boxes, 900, 2), 4);
});

test('between two rows with a gap, the dragged one stays before the gap until the next row', () => {
  const apart = [{ top: 0, bottom: 40 }, { top: 50, bottom: 90 }, { top: 100, bottom: 140 }];
  assert.equal(targetIndex(apart, 45, 0), 0);
  assert.equal(targetIndex(apart, 95, 0), 1);
  assert.equal(targetIndex(apart, 95, 2), 2);
});

test('arrow keys, Home and End move the item, keep the focus on its handle and say where it is', () => {
  const { grip, names, said, moves } = setup();
  const handle = grip('Status');
  handle.focus();
  for (const [key, place] of [['ArrowDown', 3], ['ArrowUp', 2], ['End', 5], ['Home', 1]]) {
    assert.equal(handle.fire('keydown', { key }).defaultPrevented, true, key);
    assert.equal(names().indexOf('Status'), place - 1, key);
    assert.equal(said.at(-1), `Status, position ${place} of 5`);
    assert.equal(document.activeElement, handle);
  }
  assert.deepEqual(moves, [[1, 2], [2, 1], [1, 4], [4, 0]]);
});

test('a key that can move nothing moves nothing, and the page does not scroll for it', () => {
  const { grip, moves } = setup();
  assert.equal(grip('Title').fire('keydown', { key: 'ArrowUp' }).defaultPrevented, true);
  assert.equal(grip('Amount').fire('keydown', { key: 'End' }).defaultPrevented, true);
  assert.equal(grip('Amount').fire('keydown', { key: 'a' }).defaultPrevented, false);
  assert.equal(grip('Title').fire('keydown', { key: 'ArrowDown', altKey: true }).defaultPrevented, false);
  assert.deepEqual(moves, []);
});

test('a drag shows where the item goes, and moves it once when it is let go', () => {
  const { grip, at, shifts, names, moves, said } = setup();
  const handle = grip('Status');
  let captured = null;
  handle.setPointerCapture = (id) => {
    captured = id;
  };
  const down = handle.fire('pointerdown', at(60));
  assert.equal(captured, 1);
  assert.equal(down.defaultPrevented, true);
  assert.equal(document.activeElement, handle);
  handle.fire('pointermove', at(130));
  assert.deepEqual(shifts(), ['', 'translateY(70px)', 'translateY(-40px)', 'translateY(-40px)', '']);
  assert.deepEqual(moves, []);
  handle.fire('pointermove', at(95));
  assert.deepEqual(shifts(), ['', 'translateY(35px)', 'translateY(-40px)', '', '']);
  handle.fire('pointerup', at(95));
  assert.deepEqual(moves, [[1, 2]]);
  assert.deepEqual(names(), ['Title', 'Owner', 'Status', 'Due', 'Amount']);
  assert.deepEqual(shifts(), ['', '', '', '', '']);
  assert.deepEqual(said, ['Status, position 3 of 5']);
  assert.equal(document.activeElement, handle);
});

test('the item stays within the list while it is dragged beyond it', () => {
  const { grip, at, shifts } = setup();
  grip('Status').fire('pointerdown', at(60));
  grip('Status').fire('pointermove', at(-500));
  assert.deepEqual(shifts(), ['translateY(40px)', 'translateY(-40px)', '', '', '']);
  grip('Status').fire('pointermove', at(5000));
  assert.equal(shifts()[1], 'translateY(120px)');
});

test('only the handle starts a drag, with the main button', () => {
  const { grip, row, at, moves, shifts } = setup();
  for (const [start, button] of [[row('Status').children[1], 0], [grip('Status'), 2]]) {
    assert.equal(start.fire('pointerdown', at(60, { button })).defaultPrevented, false);
    start.fire('pointermove', at(130));
    assert.deepEqual(shifts(), ['', '', '', '', '']);
    start.fire('pointerup', at(130));
  }
  assert.deepEqual(moves, []);
});

test('what lies around the list does not see the press, so a sheet is not pulled down by it', () => {
  const { outer, grip, row, at } = setup();
  const seen = [];
  outer.addEventListener('pointerdown', (event) => seen.push(event.target));
  grip('Status').fire('pointerdown', at(60));
  assert.deepEqual(seen, []);
  row('Status').children[1].fire('pointerdown', at(60, { pointerId: 2 }));
  assert.equal(seen.length, 1);
});

test('Escape during a drag puts the item back and reaches nothing else', () => {
  const { outer, grip, at, shifts, moves } = setup();
  const seen = [];
  outer.addEventListener('keydown', (event) => seen.push(event.key));
  const handle = grip('Status');
  handle.fire('pointerdown', at(60));
  handle.fire('pointermove', at(130));
  assert.equal(handle.fire('keydown', { key: 'Escape' }).defaultPrevented, true);
  assert.deepEqual(shifts(), ['', '', '', '', '']);
  handle.fire('pointermove', at(150));
  handle.fire('pointerup', at(150));
  assert.deepEqual(moves, []);
  assert.deepEqual(seen, []);
  // With no drag, Escape is for the dialog.
  assert.equal(handle.fire('keydown', { key: 'Escape' }).defaultPrevented, false);
  assert.deepEqual(seen, ['Escape']);
});

test('a cancelled pointer and a lost capture put the item back', () => {
  for (const type of ['pointercancel', 'lostpointercapture']) {
    const { grip, at, shifts, moves } = setup();
    grip('Status').fire('pointerdown', at(60));
    grip('Status').fire('pointermove', at(130));
    grip('Status').fire(type, at(130));
    assert.deepEqual(shifts(), ['', '', '', '', ''], type);
    grip('Status').fire('pointerup', at(130));
    assert.deepEqual(moves, [], type);
  }
});

test('a second finger changes nothing', () => {
  const { grip, at, moves, shifts } = setup();
  grip('Status').fire('pointerdown', at(60));
  grip('Due').fire('pointerdown', at(140, { pointerId: 2 }));
  grip('Due').fire('pointermove', at(20, { pointerId: 2 }));
  assert.deepEqual(shifts(), ['', '', '', '', '']);
  grip('Due').fire('pointerup', at(20, { pointerId: 2 }));
  grip('Status').fire('pointermove', at(100));
  grip('Status').fire('pointerup', at(100));
  assert.deepEqual(moves, [[1, 2]]);
});

test('arrow keys do nothing during a drag', () => {
  const { grip, at, moves } = setup();
  grip('Status').fire('pointerdown', at(60));
  grip('Status').fire('keydown', { key: 'ArrowDown' });
  assert.deepEqual(moves, []);
});

test('a list drawn again during a drag goes on from the new order', () => {
  const { grip, at, set, names, shifts, moves } = setup();
  const handle = grip('Status');
  handle.fire('pointerdown', at(60));
  handle.fire('pointermove', at(100));
  set(['Status', 'Owner', 'Due', 'Amount']);
  handle.fire('pointermove', at(101));
  // Its own place is now the first, 40 pixels higher.
  assert.deepEqual(shifts(), ['translateY(81px)', 'translateY(-40px)', 'translateY(-40px)', '']);
  handle.fire('pointerup', at(60));
  assert.deepEqual(moves, [[0, 1]]);
  assert.deepEqual(names(), ['Owner', 'Status', 'Due', 'Amount']);
});

test('a drag ends quietly when its item is drawn no more', () => {
  const { grip, at, set, shifts, moves } = setup();
  const handle = grip('Status');
  handle.fire('pointerdown', at(60));
  handle.fire('pointermove', at(130));
  set(['Title', 'Owner', 'Due']);
  grip('Owner').fire('pointermove', at(130));
  assert.deepEqual(shifts(), ['', '', '']);
  grip('Owner').fire('pointerup', at(130));
  assert.deepEqual(moves, []);
});

test('what is said is where the item is, also when the move was not accepted', () => {
  const { grip, said } = setup({ redraw: false });
  grip('Status').fire('keydown', { key: 'End' });
  assert.deepEqual(said, ['Status, position 2 of 5']);
});

test('near an edge the list scrolls while the pointer rests there, and the item goes along', () => {
  const { list, grip, at, frame, shifts, frames } = setup({ height: 120 });
  grip('Title').fire('pointerdown', at(20));
  frame();
  // A press near the edge alone does not scroll.
  assert.equal(list.scrollTop, 0);
  grip('Title').fire('pointermove', at(115));
  frame();
  const first = list.scrollTop;
  assert.ok(first > 0);
  assert.equal(shifts()[0], `translateY(${95 + first}px)`);
  frame();
  assert.ok(list.scrollTop > first);
  grip('Title').fire('pointerup', at(115));
  assert.deepEqual(frames.filter(Boolean), []);
});

test('near an edge the list scrolls towards it, wherever the drag began', () => {
  const { list, grip, at, frame } = setup({ height: 120 });
  list.scrollTop = 40;
  // Taken near the top edge, moved down a little, and still near the top edge.
  grip('Status').fire('pointerdown', at(10));
  grip('Status').fire('pointermove', at(18));
  frame();
  const up = list.scrollTop;
  assert.ok(up < 40);
  grip('Status').fire('pointerup', at(18));
  // Taken near the bottom edge, moved up a little.
  grip('Due').fire('pointerdown', at(115));
  grip('Due').fire('pointermove', at(108));
  frame();
  assert.ok(list.scrollTop > up);
});

test('a drag ends with the list it is in, and leaves Escape to the rest of the page', () => {
  const { outer, list, grip, at, frame, frames, moves } = setup();
  const heard = [];
  outer.addEventListener('keydown', (event) => heard.push(event.key));
  grip('Status').fire('pointerdown', at(60));
  grip('Status').fire('pointermove', at(130));
  list.remove();
  const escape = outer.fire('keydown', { key: 'Escape' });
  assert.equal(escape.defaultPrevented, false);
  assert.deepEqual(heard, ['Escape']);
  assert.deepEqual(frames.filter(Boolean), []);

  const other = setup();
  other.grip('Status').fire('pointerdown', other.at(60));
  other.list.remove();
  other.frame();
  assert.deepEqual(other.frames.filter(Boolean), []);
  frame();
  assert.deepEqual([...moves, ...other.moves], []);
});

test('a capture lost because the list left the page is heard where the browser tells it: on the document', () => {
  const { outer, list, grip, at, frames, shifts } = setup();
  grip('Status').fire('pointerdown', at(60));
  grip('Status').fire('pointermove', at(130));
  list.remove();
  outer.fire('lostpointercapture', at(130));
  assert.deepEqual(frames.filter(Boolean), []);
  assert.deepEqual(shifts(), ['', '', '', '', '']);
});

test('a moved item is scrolled fully into view', () => {
  const { grip, row } = setup();
  const shown = [];
  row('Status').scrollIntoView = (options) => shown.push(options);
  grip('Status').fire('keydown', { key: 'End' });
  assert.deepEqual(shown, [{ block: 'nearest' }]);
});

test('a held key scrolls to where the item will rest, not to where it still slides', () => {
  const { grip, row, list } = setup();
  // Each row lies where its place and its running slides put it.
  const sliding = new Map();
  for (const each of list.children) {
    sliding.set(each, []);
    const shifted = () => sliding.get(each).reduce((sum, { by }) => sum + by, 0);
    each.getBoundingClientRect = () => ({ top: each.offsetTop + shifted() });
    each.getAnimations = () => [...sliding.get(each)];
    each.animate = ([{ transform }]) => {
      const slide = { by: parseFloat(transform.slice('translateY('.length)) };
      slide.cancel = () => sliding.set(each, sliding.get(each).filter((other) => other !== slide));
      sliding.get(each).push(slide);
    };
  }
  const scrolledTo = [];
  const status = row('Status');
  status.scrollIntoView = () => scrolledTo.push(status.getBoundingClientRect().top);
  for (let press = 0; press < 3; press += 1) grip('Status').fire('keydown', { key: 'ArrowDown' });
  assert.deepEqual(scrolledTo, [2 * ROW, 3 * ROW, 4 * ROW]);
  // It still slides, from where it was last seen.
  assert.deepEqual(sliding.get(status).map(({ by }) => by), [-3 * ROW]);
});

test('lists within the items of a list each move their own items', () => {
  const { body } = standInPage();
  const moves = [];
  const entry = (name, ...inside) => layOut(h('li', {}, h('button', { class: 'grip', 'aria-label': name }), ...inside));
  const inner = h('ul', {}, entry('a'), entry('b'));
  const outer = h('ul', {}, entry('One', inner), entry('Two'));
  body.append(outer);
  for (const [name, list] of [['inner', inner], ['outer', outer]]) {
    dragOrder(list, { handle: '.grip', item: 'li', onMove: (from, to) => moves.push([name, from, to]), announce() {} });
  }
  inner.children[0].children[0].fire('keydown', { key: 'ArrowDown' });
  outer.children[0].children[0].fire('keydown', { key: 'ArrowDown' });
  assert.deepEqual(moves, [['inner', 0, 1], ['outer', 0, 1]]);
});
