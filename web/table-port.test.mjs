import test from 'node:test';
import assert from 'node:assert/strict';
import { createPort } from './table-port.js';

const ROW = 'row-1';
const COLUMN = 'col-1';

// A client that records each event and answers with the update `respond(event)` returns.
function fakeClient(respond = () => ({ screen: null, effects: [] })) {
  const seen = [];
  return {
    seen,
    handle(text) {
      const event = JSON.parse(text);
      seen.push(event);
      return JSON.stringify(respond(event));
    },
  };
}

// A source whose requests wait until the test answers them.
function fakeSource() {
  const requests = [];
  return {
    requests,
    send(request, options) {
      return new Promise((resolve) => requests.push({ request, options, resolve }));
    },
  };
}

// The open cell as cell-editor.js gives it: `open` is its state, and `value` what was typed, which
// is handed over once.
function openCell({ value = 'typed', ...state } = {}) {
  const open = { row: ROW, column: COLUMN, name: 'Amount', changed: true, refused: false, ...state };
  let given = false;
  const cell = {
    open,
    state: () => cell.open,
    leave() {
      if (!cell.open || given) return null;
      given = true;
      return { event: 'finish_cell', value, by: 'leave' };
    },
  };
  return cell;
}

const NO_CELL = { state: () => null, leave: () => null };

function port({ client = fakeClient(), source = fakeSource(), cell = NO_CELL, hooks = {}, draw = () => {} } = {}) {
  let next = 0;
  const timers = [];
  const built = createPort({
    client,
    source,
    draw,
    cell,
    newId: () => `id-${(next += 1)}`,
    setTimer: (fn, ms) => {
      timers.push({ fn, ms });
      return timers.length;
    },
    clearTimer: (id) => {
      timers[id - 1] = null;
    },
    hooks: {
      ask: async () => false,
      say() {},
      focus() {},
      highlight() {},
      ...hooks,
    },
  });
  return { ...built, timers, client, source };
}

const flush = () => new Promise((resolve) => setImmediate(resolve));

test('every event carries a new identifier of its own', () => {
  const { send, client } = port();
  send({ event: 'refresh' });
  send({ event: 'go_to_page', page: 2 });
  send({ event: 'leaving' });
  const ids = client.seen.map((event) => event.new_id);
  assert.equal(ids.every((id) => typeof id === 'string' && id !== ''), true);
  assert.equal(new Set(ids).size, ids.length);
});

test('an open cell is finished by leave before another event of the person', () => {
  const { send, client } = port({ cell: openCell() });
  send({ event: 'cycle_sort', column: COLUMN });
  assert.deepEqual(
    client.seen.map((event) => [event.event, event.by ?? null, event.value ?? null]),
    [['finish_cell', 'leave', 'typed'], ['cycle_sort', null, null]],
  );
  assert.equal(client.seen[0].new_id !== undefined, true);
});

test('the open cell is not finished again before its own finish or cancel, or the start of the same cell', () => {
  const { send, client } = port({ cell: openCell() });
  send({ event: 'finish_cell', value: 'typed', by: 'enter' });
  send({ event: 'cancel_cell' });
  send({ event: 'start_cell', row: ROW, column: COLUMN });
  assert.deepEqual(client.seen.map((event) => event.event), ['finish_cell', 'cancel_cell', 'start_cell']);
});

test('an event that follows a late answer leaves the open cell alone, when it is sent that way', () => {
  const { send, client } = port({ cell: openCell() });
  send({ event: 'refresh' }, { late: true });
  assert.deepEqual(client.seen.map((event) => event.event), ['refresh']);
  send({ event: 'refresh' });
  assert.deepEqual(client.seen.map((event) => event.event), ['refresh', 'finish_cell', 'refresh']);
});

test('a start of another cell finishes the open one first', () => {
  const { send, client } = port({ cell: openCell() });
  send({ event: 'start_cell', row: 'row-2', column: COLUMN });
  assert.deepEqual(client.seen.map((event) => event.event), ['finish_cell', 'start_cell']);
});

test('an event the person did not cause leaves half-typed text alone', async () => {
  const source = fakeSource();
  const client = fakeClient((event) => ({
    screen: null,
    effects: event.event === 'started'
      ? [
        { effect: 'send', number: 1, request: { request: 'run_query' }, keepalive: false },
        { effect: 'start_save_timer', ms: 800 },
        { effect: 'ask', question: 'discard' },
      ]
      : [],
  }));
  const { send, timers } = port({ client, source, cell: openCell(), hooks: { ask: async () => true } });
  send({ event: 'started', remembered: null });
  source.requests[0].resolve({ status: 200, body: {} });
  await flush();
  timers[0].fn();
  send({ event: 'leaving' });
  assert.deepEqual(client.seen.map((event) => event.event).sort(), ['answered', 'confirmed', 'leaving', 'save_timer', 'started']);
});

// What is said when `event` makes the cell go, as a late answer does that removes its row.
async function saidWhenGone(state, event = { event: 'answered', number: 9, status: 200, body: null }) {
  const said = [];
  const cell = openCell(state);
  const { send } = port({
    cell,
    client: fakeClient(() => ({ screen: {}, effects: [] })),
    draw: () => {
      cell.open = null;
    },
    hooks: { say: (text) => said.push(text) },
  });
  send(event);
  await flush();
  return said;
}

test('when an answer takes away a cell with changed text, the page says it was not saved', async () => {
  assert.deepEqual(await saidWhenGone({}), ['Amount was not saved.']);
});

test('nothing is said of a cell that lost nothing, or of which Rust already speaks', async () => {
  assert.deepEqual(await saidWhenGone({ changed: false }), []);
  assert.deepEqual(await saidWhenGone({ refused: true }), []);
  assert.deepEqual(await saidWhenGone({}, { event: 'finish_cell', value: 'x', by: 'enter' }), []);
  assert.deepEqual(await saidWhenGone({}, { event: 'cancel_cell' }), []);
});

test('nothing is finished when no cell is open', () => {
  const { send, client } = port();
  send({ event: 'refresh' });
  assert.deepEqual(client.seen.map((event) => event.event), ['refresh']);
});

test('events are handled in order and never nested', () => {
  const log = [];
  let port;
  const client = {
    handle(text) {
      const event = JSON.parse(text);
      log.push(`start ${event.event}`);
      if (event.event === 'first') port.send({ event: 'second' });
      log.push(`end ${event.event}`);
      return JSON.stringify({ screen: null, effects: [] });
    },
  };
  port = createPort({ client, source: fakeSource(), draw() {}, cell: NO_CELL, hooks: {} });
  port.send({ event: 'first' });
  port.send({ event: 'third' });
  assert.deepEqual(log, ['start first', 'end first', 'start second', 'end second', 'start third', 'end third']);
});

test('a send effect is answered with its number, status and body', async () => {
  const source = fakeSource();
  const client = fakeClient((event) => (event.event === 'refresh'
    ? { screen: null, effects: [{ effect: 'send', number: 7, request: { request: 'run_query', body: {} }, keepalive: false }] }
    : { screen: null, effects: [] }));
  const { send } = port({ client, source });
  send({ event: 'refresh' });
  assert.equal(source.requests.length, 1);
  assert.equal(source.requests[0].options.keepalive, false);
  source.requests[0].resolve({ status: 0, body: null });
  await flush();
  const answered = client.seen.at(-1);
  assert.equal(answered.event, 'answered');
  assert.equal(answered.number, 7);
  assert.equal(answered.status, 0);
  assert.equal(answered.body, null);
});

test('a save that is out makes the page busy until it is answered, and a read does not', async () => {
  const source = fakeSource();
  const client = fakeClient((event) => (event.request
    ? { screen: null, effects: [{ effect: 'send', number: 1, request: { request: event.request }, keepalive: true }] }
    : { screen: null, effects: [] }));
  const { send, busy } = port({ client, source });
  for (const request of ['load_views', 'run_query', 'get_row']) {
    send({ event: 'test', request });
    assert.equal(busy(), false, request);
  }
  send({ event: 'test', request: 'patch_row' });
  assert.equal(busy(), true);
  assert.equal(source.requests[3].options.keepalive, true);
  source.requests[3].resolve({ status: 200, body: [] });
  await flush();
  assert.equal(busy(), false);
});

test('an open cell makes the page busy only when its text changed', () => {
  assert.equal(port({ cell: openCell() }).busy(), true);
  assert.equal(port({ cell: openCell({ changed: false }) }).busy(), false);
});

test('an ask answered yes sends the question as confirmed, and no sends nothing', async () => {
  const answers = [true, false];
  const client = fakeClient((event) => (event.event === 'delete_row'
    ? { screen: null, effects: [{ effect: 'ask', question: 'delete_row' }] }
    : { screen: null, effects: [] }));
  const { send } = port({ client, hooks: { ask: async () => answers.shift() } });
  send({ event: 'delete_row', row: ROW });
  send({ event: 'delete_row', row: ROW });
  await flush();
  assert.deepEqual(client.seen.filter((event) => event.event === 'confirmed').map((event) => event.question), ['delete_row']);
});

// A client that answers `publish` with a request, and that request's answer with what `later` gives.
const tryingClient = (later, atOnce = []) => fakeClient((event) => ({
  screen: {},
  effects: event.event === 'publish'
    ? [...atOnce, { effect: 'send', number: 4, request: { request: 'save_shared_view' }, keepalive: false }]
    : later,
}));
// A judge that waits for the answer, and agrees when it is a success.
const byAnswer = (event) => (event.event === 'answered' ? event.status === 200 : undefined);

test('an attempt is refused with what is said and asked, which then is not shown elsewhere', async () => {
  const shown = [];
  const order = [];
  const source = fakeSource();
  const { attempt } = port({
    source,
    client: tryingClient([{ effect: 'say', text: 'The name is taken.' }, { effect: 'ask', question: 'publish_over' }]),
    draw: () => order.push('draw'),
    hooks: { say: (text) => shown.push(text), ask: async (question) => shown.push(question) },
  });
  let result = null;
  attempt({ event: 'publish', name: 'X' }, (event) => {
    order.push(`judge ${event.event}`);
    return byAnswer(event);
  }).then((given) => {
    result = given;
  });
  await flush();
  assert.equal(result, null);
  source.requests[0].resolve({ status: 409, body: {} });
  await flush();
  assert.deepEqual(result, { ok: false, reason: 'The name is taken.', question: 'publish_over' });
  assert.deepEqual(shown, []);
  assert.deepEqual(order, ['draw', 'judge publish', 'draw', 'judge answered']);
});

test('what is said with a success, or while an attempt still waits, is shown as ever', async () => {
  const shown = [];
  const source = fakeSource();
  const { attempt, send } = port({
    source,
    client: tryingClient([{ effect: 'say', text: 'Shared.' }], [{ effect: 'say', text: 'First.' }]),
    hooks: { say: (text) => shown.push(text) },
  });
  const judged = [];
  const attempted = attempt({ event: 'publish', name: 'X' }, (event, update, own) => {
    judged.push([event.event, update.effects.length, own]);
    return byAnswer(event);
  });
  assert.deepEqual(shown, ['First.']);
  source.requests[0].resolve({ status: 200, body: {} });
  assert.deepEqual(await attempted, { ok: true, reason: null, question: null });
  assert.deepEqual(shown, ['First.', 'Shared.']);
  send({ event: 'refresh' });
  assert.deepEqual(judged, [['publish', 2, true], ['answered', 1, false]]);
});

test('a judge can keep what is said for the attempt, and wait on', async () => {
  const shown = [];
  const source = fakeSource();
  const { attempt, send } = port({
    source,
    client: fakeClient((event) => ({ screen: {}, effects: event.event === 'refresh' ? [{ effect: 'say', text: 'Taken.' }] : [] })),
    hooks: { say: (text) => shown.push(text) },
  });
  const verdicts = { refresh: 'keep', leaving: false };
  const attempted = attempt({ event: 'edit_view' }, (event) => verdicts[event.event]);
  send({ event: 'refresh' });
  send({ event: 'leaving' });
  assert.deepEqual(await attempted, { ok: false, reason: 'Taken.', question: null });
  assert.deepEqual(shown, []);
});

test('save timer effects start, restart and stop the timer, which sends save_timer', () => {
  const client = fakeClient((event) => {
    if (event.event === 'start') return { screen: null, effects: [{ effect: 'start_save_timer', ms: 800 }] };
    if (event.event === 'stop') return { screen: null, effects: [{ effect: 'stop_save_timer' }] };
    return { screen: null, effects: [] };
  });
  const { send, timers } = port({ client });
  send({ event: 'start' });
  assert.equal(timers[0].ms, 800);
  send({ event: 'start' });
  assert.equal(timers[0], null);
  timers[1].fn();
  assert.equal(client.seen.at(-1).event, 'save_timer');
  send({ event: 'stop' });
});

test('an unknown effect is ignored', () => {
  const client = fakeClient(() => ({ screen: null, effects: [{ effect: 'something_new' }] }));
  const { send, client: used } = port({ client });
  assert.doesNotThrow(() => send({ event: 'refresh' }));
  assert.equal(used.seen.length, 1);
});

test('a screen is drawn before the effects of its update run', () => {
  const order = [];
  const client = fakeClient(() => ({ screen: { rows: {} }, effects: [{ effect: 'say', text: 'Saved' }] }));
  const { send } = port({
    client,
    draw: () => order.push('draw'),
    hooks: { say: (text) => order.push(`say ${text}`) },
  });
  send({ event: 'refresh' });
  assert.deepEqual(order, ['draw', 'say Saved']);
});

test('when drawing fails, the effects still run, and so do the events that wait', (t) => {
  const logged = t.mock.method(console, 'error', () => {});
  const said = [];
  const source = fakeSource();
  const client = fakeClient((event) => ({
    screen: {},
    effects: event.event === 'leaving' ? [] : [
      { effect: 'send', number: 1, request: { request: 'patch_row' }, keepalive: false },
      { effect: 'say', text: 'Saved' },
    ],
  }));
  const { send, busy } = port({
    client,
    source,
    draw() {
      if (client.seen.length === 1) send({ event: 'leaving' });
      throw new Error('cannot draw');
    },
    hooks: { say: (text) => said.push(text) },
  });
  send({ event: 'refresh' });
  assert.equal(source.requests.length, 1);
  assert.equal(busy(), true);
  assert.deepEqual(said, ['Saved']);
  assert.deepEqual(client.seen.map((event) => event.event), ['refresh', 'leaving']);
  assert.equal(logged.mock.callCount(), 2);
});

test('when Rust fails, the page says to reload, and no dialog waits for it', async (t) => {
  t.mock.method(console, 'error', () => {});
  const broken = [];
  const client = {
    handle() {
      throw new Error('unreachable');
    },
  };
  const { send, attempt } = port({ client, hooks: { broken: (text) => broken.push(text) } });
  assert.doesNotThrow(() => send({ event: 'refresh' }));
  assert.equal(broken.length, 1);
  assert.match(broken[0], /Reload the page/);
  assert.deepEqual(await attempt({ event: 'publish' }, () => undefined), { ok: false, reason: broken[0], question: null });
});
