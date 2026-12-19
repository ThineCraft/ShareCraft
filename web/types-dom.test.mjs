// The parts of the types page that draw, run on the stand-in page: the progress cards (one live region,
// redraw only on change, Retry, polling), the kind controls with their choice renames, and the shared
// five-flag uses part. `types.js` itself starts the page, so these are the modules it is made of.
import test from 'node:test';
import assert from 'node:assert/strict';
import { h } from './common.js';
import { standInPage } from './page-stand-in.test.mjs';
import { ALL_KIND_CHOICES, kindControls, usesControls } from './kind-controls.js';
import { createProgressCards } from './type-progress.js';
import { saveColumnChange } from './types-ui.js';

const list = (id, name, state, extra = {}) => ({ id, name, site: 's', state, copied: 0, total: 10, unconverted: 0, error: null, ...extra });

// A request double: answers by "METHOD path" with a value or a function, and keeps the calls.
function fakeRequest(answers) {
  const calls = [];
  const request = async (method, path, body) => {
    calls.push(`${method} ${path}`);
    const answer = answers[`${method} ${path}`];
    const given = typeof answer === 'function' ? answer(body) : answer;
    return given ?? { ok: false, error: 'not_found', data: null };
  };
  return { request, calls };
}

// One timer slot: `fire()` runs what was asked for, as the clock would.
function fakeTimers() {
  const slot = { run: null, asked: 0 };
  return {
    slot,
    timers: {
      set(run) {
        slot.run = run;
        slot.asked += 1;
        return slot.asked;
      },
      clear() {
        slot.run = null;
      },
    },
    async fire() {
      const { run } = slot;
      slot.run = null;
      await run();
    },
  };
}

function page() {
  const { body } = standInPage();
  const root = h('ul', {});
  const edit = h('button', { type: 'button' }, 'Edit');
  const card = h('div', { 'data-progress': 't1' });
  root.append(h('li', {}, h('span', {}, card), edit));
  body.append(root);
  return { body, root, card, edit };
}

const running = {
  job: 'j', type_version: 3, done: 1, of: 4,
  lists: [list('l1', 'Orders', 'done'), list('l2', 'Quotes', 'running', { copied: 5 }), list('l3', 'Returns', 'failed', { error: 'lock timeout' }), list('l4', 'Leads', 'waiting')],
};

test('progress card keeps one live region, redraws only on change, and Retry posts and refreshes', async () => {
  const { root, card } = page();
  const after = { ...running, lists: running.lists.map((each) => (each.id === 'l3' ? list('l3', 'Returns', 'waiting') : each)) };
  const fake = fakeRequest({
    'POST /types/t1/progress/l3/retry': { ok: true, data: null },
    'GET /types/t1/progress': { ok: true, data: after },
  });
  const clock = fakeTimers();
  const cards = createProgressCards({ root, request: fake.request, owns: () => true, typeName: () => 'Invoice', timers: clock.timers });

  cards.set('t1', running);
  const status = card.children[0];
  assert.equal(status.getAttribute('role'), 'status');
  assert.equal(status.textContent, '1 of 4 lists updated');
  const items = card.querySelectorAll('li');
  assert.equal(items.length, 4);
  const retry = card.querySelector('button');
  assert.equal(retry.getAttribute('aria-label'), 'Try Returns again');
  assert.equal(retry.textContent, 'Retry');

  // The same answer again changes nothing: same live region, same list rows, same button.
  cards.set('t1', structuredClone(running));
  assert.equal(card.children[0], status);
  assert.equal(card.querySelector('button'), retry);

  // A changed header updates the same live region in place.
  cards.set('t1', { ...running, done: 2, lists: running.lists.map((each) => (each.id === 'l4' ? list('l4', 'Leads', 'done') : each)) });
  assert.equal(card.children[0], status);
  assert.equal(status.textContent, '2 of 4 lists updated');

  cards.set('t1', running);
  retry.fire('click');
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(fake.calls, ['POST /types/t1/progress/l3/retry', 'GET /types/t1/progress']);
  assert.equal(card.querySelector('button'), null, 'the list waits again, so there is no Retry left');
  assert.equal(card.children[0], status);
  assert.match(card.textContent, /Returns: waiting/);
  assert.notEqual(clock.slot.run, null, 'a list is waiting, so polling goes on');
});

test('a refused Retry shows the error and keeps the button', async () => {
  const { root, card } = page();
  const errors = [];
  const fake = fakeRequest({ 'POST /types/t1/progress/l3/retry': { ok: false, error: 'forbidden', data: null } });
  const cards = createProgressCards({ root, request: fake.request, owns: () => true, onError: (text) => errors.push(text), timers: fakeTimers().timers });
  cards.set('t1', running);
  const retry = card.querySelector('button');
  retry.fire('click');
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(errors.length, 1);
  assert.equal(retry.disabled, false);
  assert.deepEqual(fake.calls, ['POST /types/t1/progress/l3/retry']);
  // Someone who may not manage the type sees no Retry at all.
  const { root: other, card: otherCard } = page();
  createProgressCards({ root: other, request: fake.request, owns: () => false, timers: fakeTimers().timers }).set('t1', running);
  assert.equal(otherCard.querySelector('button'), null);
});

test('polling goes on while a list may run and stops when only failed lists are left', async () => {
  const { root } = page();
  const stuck = { ...running, done: 3, of: 4, lists: [list('l3', 'Returns', 'failed', { error: 'x' })] };
  const fake = fakeRequest({ 'GET /types/t1/progress': { ok: true, data: running } });
  const clock = fakeTimers();
  const cards = createProgressCards({ root, request: fake.request, owns: () => true, timers: clock.timers });

  cards.set('t1', running);
  cards.schedule();
  assert.notEqual(clock.slot.run, null);
  await clock.fire();
  assert.deepEqual(fake.calls, ['GET /types/t1/progress']);
  assert.notEqual(clock.slot.run, null, 'still waiting and running: asks again');

  // Now only the failed list is left: no further timer.
  const quiet = fakeRequest({ 'GET /types/t1/progress': { ok: true, data: stuck } });
  const second = page();
  const cards2 = createProgressCards({ root: second.root, request: quiet.request, owns: () => true, timers: clock.timers });
  cards2.set('t1', running);
  cards2.schedule();
  await clock.fire();
  assert.equal(clock.slot.run, null, 'only a failed list is left: polling stops');

  // Lists the person cannot see are counted: one of them may still run.
  const hidden = { ...stuck, of: 5, done: 3 };
  const third = page();
  const cards3 = createProgressCards({ root: third.root, request: quiet.request, owns: () => true, timers: clock.timers });
  cards3.set('t1', hidden);
  cards3.schedule();
  assert.notEqual(clock.slot.run, null);

  // A finished update has no card text and no timer.
  cards3.set('t1', { ...stuck, done: 4, lists: [] });
  cards3.schedule();
  assert.equal(clock.slot.run, null);
  assert.equal(third.root.querySelector('[role=status]').textContent, '');
});

const choiceKind = () => ({
  kind: 'choice',
  choices: [{ value: 'Low', colour: null }, { value: 'Med', colour: null }, { value: 'High', colour: '#b42318' }],
  multiple: false,
});
const byLabel = (body, label) => body.querySelector(`[aria-label="${label}"]`);
const type = (body, label, text) => {
  const input = byLabel(body, label);
  input.value = text;
  input.fire('input');
};

test('kind controls record renames and removals, and the saved column sends choice_renames', async () => {
  const { body } = standInPage();
  const controls = kindControls(choiceKind(), { kinds: ALL_KIND_CHOICES });
  body.append(...controls.nodes);

  type(body, 'Choice 1', 'Small');
  byLabel(body, 'Remove choice 2').fire('click');
  const note = body.querySelector('[data-removed]');
  assert.equal(note.hidden, false);
  assert.match(note.textContent, /Removed: Med/);
  const made = controls.read();
  assert.deepEqual(made.value.choices.map((each) => each.value), ['Small', 'High']);
  assert.deepEqual(made.renames, { Low: 'Small', Med: null });

  // Typing a removed choice back into a new row keeps it.
  body.querySelector('button.plain.small:not([data-key])').fire('click');
  type(body, 'Choice 3', 'Med');
  assert.equal(body.querySelector('[data-removed]').hidden, true);
  assert.deepEqual(controls.read().renames, { Low: 'Small' });

  // What the types page does with the answer: check, confirm, PATCH with the renames.
  const column = { id: 'c1', name: 'Priority', kind: choiceKind() };
  const fake = fakeRequest({
    'POST /columns/c1/check': { ok: true, data: { in_place: false, types: 1, lists: 2, items: 3, unconvertible: 1, counted: true } },
    'PATCH /columns/c1': (body2) => ({ ok: true, data: { column: { id: 'c2' }, replaced: 'c1', job: 'j', jobs: ['j'], echo: body2 } }),
  });
  const asked = [];
  const final = controls.read();
  const result = await saveColumnChange({
    request: fake.request,
    column,
    details: { name: 'Priority', description: '', group: '' },
    kind: final.value,
    renames: final.renames,
    confirm: async (text) => { asked.push(text); return true; },
  });
  assert.equal(result.replaced, true);
  assert.equal(asked.length, 1);
  assert.deepEqual(result.data.echo.choice_renames, { Low: 'Small' });
  assert.deepEqual(result.data.echo.kind.choices.map((each) => each.value), ['Small', 'High', 'Med']);
});

test('kind controls started from a pending change still rename from the saved column', () => {
  const { body } = standInPage();
  const saved = choiceKind();
  const pending = { ...saved, choices: [{ value: 'Small', colour: null }, { value: 'High', colour: '#b42318' }] };
  const controls = kindControls(pending, { kinds: ALL_KIND_CHOICES, saved, renames: { Low: 'Small', Med: null } });
  body.append(...controls.nodes);
  assert.equal(byLabel(body, 'Choice 1').getAttribute('value'), 'Small');
  assert.deepEqual(controls.read().renames, { Low: 'Small', Med: null });
  assert.match(body.querySelector('[data-removed]').textContent, /Removed: Med/);
  byLabel(body, 'Remove choice 1').fire('click');
  assert.deepEqual(controls.read().renames, { Low: null, Med: null });
});

test('a new column of another kind has its own settings and no renames', () => {
  const { body } = standInPage();
  const controls = kindControls(null, { kinds: ALL_KIND_CHOICES });
  body.append(...controls.nodes);
  assert.equal(controls.read().value.kind, 'text');
  const picker = body.querySelector('select');
  picker.value = 'currency';
  picker.fire('change');
  const [code, decimals] = body.querySelectorAll('input');
  assert.equal(body.querySelectorAll('input').length, 2);
  code.value = 'eur';
  decimals.value = '2';
  assert.deepEqual(controls.read(), { value: { kind: 'currency', code: 'EUR', decimals: 2 }, renames: {} });
});

test('the uses controls are one set for both pages: five flags, read back with the rest of the use', () => {
  const { body } = standInPage();
  const use = { column: 'c1', required: true, default: 'x', hidden: false, read_only: false, indexed: false, unique: false };
  const uses = usesControls(use);
  body.append(...uses.nodes);
  const boxes = body.querySelectorAll('input');
  assert.equal(boxes.length, 5);
  assert.equal(boxes[0].hasAttribute('checked'), true, 'Required starts on');
  assert.equal(boxes[1].hasAttribute('checked'), false);
  assert.deepEqual(body.querySelectorAll('label').map((label) => label.textContent.trim()), [
    'Required', 'Each value used once (unique)', 'Hidden', 'Read-only', 'Indexed',
  ]);
  boxes[0].checked = true;
  boxes[1].checked = true;
  assert.deepEqual(uses.read(), { ...use, required: true, unique: true });
  // A field not added yet starts with everything off.
  assert.deepEqual(usesControls({}).read(), { required: false, unique: false, hidden: false, read_only: false, indexed: false });
});
