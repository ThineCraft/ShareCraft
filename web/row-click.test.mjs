import test from 'node:test';
import assert from 'node:assert/strict';
import { rowClick } from './row-click.js';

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
    count: () => pending.size,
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
      closest: (selector) => (inside.some((name) => selector.includes(name)) ? {} : null),
    },
  };
}

function setup({ selection = '' } = {}) {
  const timers = fakeTimers();
  const calls = [];
  const onClick = rowClick({
    open: () => calls.push('open'),
    edit: () => calls.push('edit'),
    setTimer: timers.setTimer,
    clearTimer: timers.clearTimer,
    selected: () => selection,
  });
  return { onClick, timers, calls };
}

test('one click opens the item after 250 ms', () => {
  const { onClick, timers, calls } = setup();
  onClick(click());
  assert.deepEqual(calls, []);
  timers.fire();
  assert.deepEqual(calls, ['open']);
});

test('the wait is 250 ms unless another is given', () => {
  const waits = [];
  const onClick = rowClick({
    open: () => {},
    edit: () => {},
    setTimer: (fn, ms) => waits.push(ms),
    clearTimer: () => {},
    selected: () => '',
  });
  onClick(click());
  assert.deepEqual(waits, [250]);
});

test('two clicks edit and do not open', () => {
  const { onClick, timers, calls } = setup();
  onClick(click());
  onClick(click());
  timers.fire();
  assert.deepEqual(calls, ['edit']);
});

test('a click on a button, link or input does nothing', () => {
  for (const inside of [['button'], ['a'], ['input']]) {
    const { onClick, timers, calls } = setup();
    onClick(click(inside));
    assert.equal(timers.count(), 0);
    assert.deepEqual(calls, []);
  }
});

test('a click that ends a text selection does nothing', () => {
  const { onClick, timers, calls } = setup({ selection: 'Acme' });
  onClick(click());
  assert.equal(timers.count(), 0);
  assert.deepEqual(calls, []);
});

test('a click that is not the main button does nothing', () => {
  const { onClick, timers } = setup();
  onClick({ ...click(), button: 2 });
  assert.equal(timers.count(), 0);
});
