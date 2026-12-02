import test from 'node:test';
import assert from 'node:assert/strict';
import { createLiveLibrary } from './live-library.js';

class FakeEventSource {
  static all = [];
  constructor(url) {
    this.url = url;
    this.closed = false;
    this.listeners = {};
    FakeEventSource.all.push(this);
  }
  addEventListener(type, fn) {
    (this.listeners[type] ??= []).push(fn);
  }
  close() {
    this.closed = true;
  }
  emit(type, data) {
    for (const fn of this.listeners[type] ?? []) fn(data === undefined ? {} : { data: JSON.stringify(data) });
  }
}

function fakeDoc(state = 'visible') {
  const listeners = [];
  return {
    visibilityState: state,
    addEventListener: (type, fn) => listeners.push({ type, fn }),
    removeEventListener: (type, fn) => {
      const at = listeners.findIndex((l) => l.type === type && l.fn === fn);
      if (at >= 0) listeners.splice(at, 1);
    },
    count: () => listeners.length,
    show(next) {
      this.visibilityState = next;
      for (const l of [...listeners]) if (l.type === 'visibilitychange') l.fn();
    },
  };
}

function fakeTimers() {
  const timers = [];
  return {
    setTimer: (fn, ms) => {
      timers.push({ fn, ms, live: true });
      return timers.length - 1;
    },
    clearTimer: (id) => {
      if (timers[id]) timers[id].live = false;
    },
    live: () => timers.filter((t) => t.live),
    fire() {
      const due = this.live();
      for (const t of due) t.live = false;
      for (const t of due) t.fn();
    },
  };
}

function setup(over = {}) {
  FakeEventSource.all = [];
  const doc = over.doc ?? fakeDoc();
  const timers = fakeTimers();
  const calls = { changed: 0, updating: [] };
  const live = createLiveLibrary({
    libraryId: 'lib 1',
    onChanged: () => calls.changed++,
    onUpdating: (state) => calls.updating.push(state),
    isBusy: over.isBusy ?? (() => false),
    EventSourceImpl: FakeEventSource,
    doc,
    setTimer: timers.setTimer,
    clearTimer: timers.clearTimer,
  });
  return { doc, timers, calls, live, sources: FakeEventSource.all };
}

test('opens_while_visible_closes_when_hidden', () => {
  const { doc, sources } = setup();
  assert.equal(sources.length, 1);
  assert.equal(sources[0].url, '/api/libraries/lib%201/events');
  doc.show('hidden');
  assert.equal(sources[0].closed, true);
});

test('does_not_open_while_hidden', () => {
  const { sources } = setup({ doc: fakeDoc('hidden') });
  assert.equal(sources.length, 0);
});

test('reopens_and_refreshes_once_when_visible_again', () => {
  const { doc, calls, sources } = setup();
  doc.show('hidden');
  doc.show('visible');
  assert.equal(sources.length, 2);
  assert.equal(sources[1].closed, false);
  assert.equal(calls.changed, 1);
  sources[1].emit('open');
  assert.equal(calls.changed, 1);
});

test('refreshes_once_after_a_reconnect', () => {
  const { calls, sources } = setup();
  sources[0].emit('open');
  assert.equal(calls.changed, 0);
  sources[0].emit('error');
  assert.equal(calls.changed, 0);
  sources[0].emit('open');
  assert.equal(calls.changed, 1);
  sources[0].emit('open');
  assert.equal(calls.changed, 1);
});

test('a_changed_event_refreshes', () => {
  const { calls, sources } = setup();
  sources[0].emit('changed', { library: 'x' });
  assert.equal(calls.changed, 1);
});

test('defers_while_busy_and_runs_once_after', () => {
  let busy = true;
  const { calls, sources, timers } = setup({ isBusy: () => busy });
  sources[0].emit('changed', { library: 'x' });
  sources[0].emit('changed', { library: 'x' });
  sources[0].emit('changed', { library: 'x' });
  assert.equal(calls.changed, 0);
  assert.equal(timers.live().length, 1);
  assert.equal(timers.live()[0].ms, 250);
  timers.fire();
  assert.equal(calls.changed, 0);
  assert.equal(timers.live().length, 1);
  busy = false;
  timers.fire();
  assert.equal(calls.changed, 1);
  assert.equal(timers.live().length, 0);
  timers.fire();
  assert.equal(calls.changed, 1);
});

test('passes_updating_through', () => {
  const { calls, sources } = setup();
  sources[0].emit('updating', { library: 'x', on: true });
  sources[0].emit('updating', { library: 'x', on: false });
  assert.deepEqual(calls.updating, [true, false]);
});

test('ignores_a_malformed_event', () => {
  const { calls, sources } = setup();
  for (const fn of sources[0].listeners.updating) fn({ data: 'not json' });
  assert.deepEqual(calls.updating, []);
});

test('stop_closes_everything', () => {
  const { doc, calls, sources, timers, live } = setup({ isBusy: () => true });
  sources[0].emit('changed', { library: 'x' });
  assert.equal(timers.live().length, 1);
  live.stop();
  assert.equal(sources[0].closed, true);
  assert.equal(timers.live().length, 0);
  assert.equal(doc.count(), 0);
  doc.show('hidden');
  doc.show('visible');
  assert.equal(sources.length, 1);
  assert.equal(calls.changed, 0);
});
