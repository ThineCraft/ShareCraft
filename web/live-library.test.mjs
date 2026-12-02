import test from 'node:test';
import assert from 'node:assert/strict';
import { createLiveLibrary, createUpdatingIndicator } from './live-library.js';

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

test('a_rejecting_onChanged_does_not_stop_later_refreshes', async () => {
  FakeEventSource.all = [];
  let calls = 0;
  const unhandled = [];
  const onUnhandled = (reason) => unhandled.push(reason);
  process.on('unhandledRejection', onUnhandled);
  createLiveLibrary({
    libraryId: 'lib',
    onChanged: () => {
      calls++;
      return Promise.reject(new Error('offline'));
    },
    EventSourceImpl: FakeEventSource,
    doc: fakeDoc(),
  });
  const [stream] = FakeEventSource.all;
  stream.emit('changed');
  stream.emit('changed');
  await new Promise((resolve) => setTimeout(resolve, 20));
  process.off('unhandledRejection', onUnhandled);
  assert.equal(calls, 2);
  assert.deepEqual(unhandled, []);
});

function indicatorSetup() {
  const timers = fakeTimers();
  const log = [];
  const indicator = createUpdatingIndicator({
    show: () => log.push('show'),
    hide: () => log.push('hide'),
    announce: (text) => log.push(`announce:${text}`),
    setTimer: timers.setTimer,
    clearTimer: timers.clearTimer,
  });
  return { indicator, timers, log };
}

test('an_update_shorter_than_half_a_second_shows_nothing', () => {
  const { indicator, timers, log } = indicatorSetup();
  indicator.start();
  assert.equal(timers.live()[0].ms, 500);
  indicator.end();
  timers.fire();
  assert.deepEqual(log, []);
});

test('a_longer_update_shows_then_hides', () => {
  const { indicator, timers, log } = indicatorSetup();
  indicator.start();
  timers.fire();
  assert.deepEqual(log, ['show', 'announce:Updating']);
  indicator.end();
  assert.deepEqual(log, ['show', 'announce:Updating', 'hide']);
});

test('announces_updating_once_per_update', () => {
  const { indicator, timers, log } = indicatorSetup();
  indicator.start();
  indicator.start();
  timers.fire();
  timers.fire();
  assert.equal(log.filter((entry) => entry === 'announce:Updating').length, 1);
  indicator.end();
  indicator.start();
  timers.fire();
  assert.equal(log.filter((entry) => entry === 'announce:Updating').length, 2);
});

test('overlapping_starts_need_one_end', () => {
  const { indicator, timers, log } = indicatorSetup();
  indicator.start();
  indicator.start();
  assert.equal(timers.live().length, 1);
  timers.fire();
  indicator.end();
  assert.equal(log.at(-1), 'hide');
  indicator.end();
  assert.equal(log.filter((entry) => entry === 'hide').length, 1);
});