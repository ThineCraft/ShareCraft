import test from 'node:test';
import assert from 'node:assert/strict';

import { createPickerSearch } from './picker-search.js';

test('a stale answer arriving after a newer answer is not drawn', async () => {
  const pending = new Map();
  const fakeFetch = (query) => new Promise((resolve) => pending.set(query, resolve));
  const drawn = [];
  const search = createPickerSearch({
    find: fakeFetch,
    draw: (matches) => drawn.push(matches),
  });

  const older = search.now('al');
  const newer = search.now('alice');
  pending.get('alice')([{ id: 'alice', name: 'Alice' }]);
  await newer;
  pending.get('al')([{ id: 'alan', name: 'Alan' }]);
  await older;

  assert.deepEqual(drawn, [[{ id: 'alice', name: 'Alice' }]]);
});

test('typing waits 200 ms and only searches the latest text', async () => {
  const timers = new Map();
  let nextTimer = 1;
  const calls = [];
  const drawn = [];
  const search = createPickerSearch({
    find: async (query) => {
      calls.push(query);
      return [query];
    },
    draw: (matches) => drawn.push(matches),
    setTimer: (callback, delay) => {
      const id = nextTimer++;
      timers.set(id, { callback, delay });
      return id;
    },
    clearTimer: (id) => timers.delete(id),
  });

  search.debounce('a');
  search.debounce('alice');

  assert.equal(timers.size, 1);
  const [{ callback, delay }] = timers.values();
  assert.equal(delay, 200);
  await callback();
  assert.deepEqual(calls, ['alice']);
  assert.deepEqual(drawn, [['alice']]);
});

test('an answer arriving after cancel is not drawn', async () => {
  let resolve;
  const drawn = [];
  const search = createPickerSearch({
    find: () => new Promise((done) => { resolve = done; }),
    draw: (matches) => drawn.push(matches),
  });

  const pending = search.now('alice');
  search.cancel();
  resolve([{ id: 'alice', name: 'Alice' }]);
  await pending;

  assert.deepEqual(drawn, []);
});
