import test from 'node:test';
import assert from 'node:assert/strict';
import { rowClick } from './row-click.js';

const NAME = { row: 'r1', column: 'name' };
const AMOUNT = { row: 'r1', column: 'amount' };
const OTHER_ROW = { row: 'r2', column: 'name' };

// Timers that run only when the test says so.
function fakeTimers() {
  const pending = new Map();
  let next = 1;
  return {
    setTimer: (fn, ms) => {
      const id = next;
      next += 1;
      pending.set(id, { fn, ms });
      return id;
    },
    clearTimer: (id) => pending.delete(id),
    waits: () => [...pending.values()].map(({ ms }) => ms),
    fire: () => {
      for (const [id, { fn }] of [...pending]) {
        pending.delete(id);
        fn();
      }
    },
  };
}

// A click on `target`, where `inside` names the elements the target is inside of.
function click(inside = []) {
  return {
    button: 0,
    target: {
      closest: (selector) => (inside.some((name) => selector.split(', ').includes(name)) ? {} : null),
    },
  };
}

function setup() {
  const timers = fakeTimers();
  const calls = [];
  const page = { selection: '' };
  const onClick = rowClick({
    open: (place) => calls.push(['open', place]),
    edit: (place) => calls.push(['edit', place]),
    setTimer: timers.setTimer,
    clearTimer: timers.clearTimer,
    selected: () => page.selection,
  });
  return { onClick, timers, calls, page };
}

test('one click opens the item after 250 ms', () => {
  const { onClick, timers, calls } = setup();
  onClick(click(), NAME);
  assert.deepEqual(calls, []);
  assert.deepEqual(timers.waits(), [250]);
  timers.fire();
  assert.deepEqual(calls, [['open', NAME]]);
});

test('two clicks edit and do not open', () => {
  const { onClick, timers, calls } = setup();
  onClick(click(), NAME);
  onClick(click(), { ...NAME });
  timers.fire();
  assert.deepEqual(calls, [['edit', NAME]]);
});

test('two clicks on text edit, although the second press selects the word', () => {
  const { onClick, timers, calls, page } = setup();
  onClick(click(), NAME);
  page.selection = 'Acme';
  onClick(click(), NAME);
  timers.fire();
  assert.deepEqual(calls, [['edit', NAME]]);
  // The third click of a triple click selects the line, and does nothing more.
  onClick(click(), NAME);
  assert.deepEqual(timers.waits(), []);
});

test('two quick clicks on different cells or rows are two single clicks', () => {
  for (const second of [AMOUNT, OTHER_ROW]) {
    const { onClick, timers, calls } = setup();
    onClick(click(), NAME);
    onClick(click(), second);
    timers.fire();
    assert.deepEqual(calls, [['open', NAME], ['open', second]]);
  }
});

test('a click on a control or on the cell being edited does nothing', () => {
  for (const inside of ['button', 'a', 'input', 'select', '[data-editing]']) {
    const { onClick, timers, calls } = setup();
    onClick(click([inside]), NAME);
    assert.deepEqual(timers.waits(), [], inside);
    assert.deepEqual(calls, [], inside);
  }
});

test('a click that ends a text selection does nothing', () => {
  const { onClick, timers, page } = setup();
  page.selection = 'Acme';
  onClick(click(), NAME);
  assert.deepEqual(timers.waits(), []);
});

test('a click that is not the main button does nothing', () => {
  const { onClick, timers } = setup();
  onClick({ ...click(), button: 2 }, NAME);
  assert.deepEqual(timers.waits(), []);
});
