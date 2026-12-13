import test from 'node:test';
import assert from 'node:assert/strict';
import { h } from './common.js';
import { createLabels } from './filter-labels.js';
import { RELATIVE_PERIODS, conditionText, openFilter, selectAllState } from './flex-filter.js';
import { standInPage } from './page-stand-in.test.mjs';

const column = (kind, more = {}) => ({ id: 'col', name: 'Field', kind: { kind, ...more } });
const STATUS = column('choice', { multiple: false, choices: [{ value: 'Open', colour: '#0a0' }, { value: 'Closed', colour: null }] });
const PERSON = column('person', { multiple: false, groups: false });
const LOOKUP = column('lookup', { list: 'other', shown: 'title' });

// What Rust answers, for the few rules these tests need. The real ones are tested in table-core.
const NOT_A_NUMBER = 'Enter a decimal number.';
const wrong = (reason) => ({ ok: false, reason });
const right = (condition) => ({ ok: true, condition });
const RULES = {
  contains: ({ text }) => (text.length > 1000 ? wrong('Use at most 1,000 characters.') : right(text === '' ? null : { op: 'contains', text })),
  range({ min, max }) {
    if ([min, max].some((text) => text !== '' && Number.isNaN(Number(text)))) return wrong(NOT_A_NUMBER);
    if (min !== '' && max !== '' && Number(min) > Number(max)) return wrong('The first value must not be more than the second.');
    return right(min === '' && max === '' ? null : { op: 'range', min: min || null, max: max || null });
  },
  between({ from, to }) {
    if ([from, to].some((text) => text !== '' && !/^\d{4}-\d\d-\d\d$/.test(text))) return wrong('Enter a date, such as 2026-12-05.');
    return right(from === '' && to === '' ? null : { op: 'between', from: from || null, to: to || null });
  },
  relative: ({ period }) => right({ op: 'relative', period }),
  relative_count: ({ direction, count, unit }) => (/^\d+$/.test(count)
    ? right({ op: 'relative_count', direction, count: Number(count), unit })
    : wrong('Enter a number from 1 to 999.')),
  is: ({ value }) => right(value === null ? null : { op: 'is', value }),
  any_of: ({ values }) => right(values.length ? { op: 'any_of', values } : null),
  any_of_ids: ({ ids }) => (ids.length > 200 ? wrong('Choose at most 200.') : right(ids.length ? { op: 'any_of_ids', ids } : null)),
};
const wasm = {
  filter_condition: (_, draft) => JSON.stringify(RULES[JSON.parse(draft).kind](JSON.parse(draft))),
  relative_days(condition, today) {
    const { op, count } = JSON.parse(condition);
    if (!op.startsWith('relative')) return 'null';
    return JSON.stringify({ first: count === 3 ? '2026-10-01' : today, last: today });
  },
};

const settle = () => new Promise((resolve) => setImmediate(resolve));
const PEOPLE = [{ id: 'p1', name: 'Ann' }, { id: 'p2', name: 'Bo' }, { id: 'p3', name: 'Cy' }];

// Opens the dialog of `of`. `people(text)` is what the source answers to a search.
function open(of, condition = null, { people = () => ({ status: 200, body: { people: PEOPLE } }), ...source } = {}) {
  const { body } = standInPage();
  const opener = h('button', {}, 'Filter');
  body.append(opener);
  opener.focus();
  const searches = [];
  const given = {
    people: async (id, text) => {
      searches.push(text);
      return people(text);
    },
    ...source,
  };
  const shown = { answer: 'open' };
  openFilter({
    column: of, condition, today: '2026-12-11', labels: createLabels({ source: given }), opener, wasm, locale: 'en-GB',
  }).then((answer) => {
    shown.answer = answer;
  });
  const dialog = body.querySelector('dialog');
  const button = (text) => dialog.querySelectorAll('button').find((each) => each.textContent === text);
  const inputs = () => dialog.querySelectorAll('input');
  const selects = () => dialog.querySelectorAll('select');
  return {
    body, opener, dialog, button, inputs, selects, searches,
    async press(text) {
      button(text).press();
      await settle();
    },
    type(input, text) {
      input.value = text;
      input.fire('input');
    },
    tick(input, on = !input.checked) {
      input.checked = on;
      input.fire('input');
      input.fire('change');
    },
    reasons: () => dialog.querySelectorAll('.dialog-reason').map((line) => line.textContent),
    answer: () => shown.answer,
    listed: () => dialog.querySelectorAll('li').map((li) => `${li.querySelector('input').checked ? '+' : '-'}${li.textContent}`),
  };
}

test('Select all is empty, partial or full', () => {
  assert.equal(selectAllState(3, 0), 'none');
  assert.equal(selectAllState(3, 2), 'some');
  assert.equal(selectAllState(3, 3), 'all');
  assert.equal(selectAllState(0, 0), 'none');
});

test('the named periods are those a view can hold', () => {
  assert.deepEqual(RELATIVE_PERIODS, [
    { id: 'today', label: 'Today' },
    { id: 'yesterday', label: 'Yesterday' },
    { id: 'this_week', label: 'This week' },
    { id: 'last_week', label: 'Last week' },
    { id: 'this_month', label: 'This month' },
    { id: 'last_month', label: 'Last month' },
    { id: 'this_year', label: 'This year' },
    { id: 'last_year', label: 'Last year' },
  ]);
});

test('each condition has a short text', () => {
  const text = (condition, of = column('number'), labels = new Map()) => conditionText(condition, of, 'en-GB', labels);
  const counted = (direction, count, unit) => text({ op: 'relative_count', direction, count, unit });
  assert.equal(counted('last', 3, 'month'), 'Last 3 months');
  assert.equal(counted('next', 1, 'week'), 'Next 1 week');
  assert.equal(text({ op: 'relative', period: 'last_month' }), 'Last month');
  assert.equal(text({ op: 'range', min: '0', max: null }), 'At least 0');
  assert.equal(text({ op: 'range', min: null, max: '1200' }), 'At most 1,200');
  assert.equal(text({ op: 'range', min: '0', max: '0' }), '0–0');
  assert.equal(text({ op: 'range', min: '0.00012', max: null }), 'At least 0.00012');
  assert.equal(text({ op: 'between', from: '2026-11-01', to: '2026-11-30' }), '1 Nov to 30 Nov 2026');
  assert.equal(text({ op: 'between', from: '2026-12-11', to: '2027-12-31' }), '11 Dec 2026 to 31 Dec 2027');
  assert.equal(text({ op: 'between', from: '2026-11-01', to: null }), 'On or after 1 Nov 2026');
  assert.equal(text({ op: 'between', from: null, to: '2026-11-01' }), 'On or before 1 Nov 2026');
  assert.equal(text({ op: 'contains', text: 'bolt' }), 'bolt');
  assert.equal(text({ op: 'is', value: false }), 'No');
  assert.equal(text({ op: 'any_of', values: ['Open', 'Closed'] }), 'Open, Closed');
  assert.equal(text({ op: 'any_of', values: ['Open', 'Closed', 'Sent'] }), 'Open and 2 more');
});

test('money is written as in the cells, with its currency and decimals', () => {
  const money = column('currency', { code: 'EUR', decimals: 2 });
  const text = (min, max) => conditionText({ op: 'range', min, max }, money, 'en-GB', new Map()).replaceAll(' ', ' ');
  assert.equal(text('2000', '2500.5'), 'EUR 2,000.00–EUR 2,500.50');
  assert.equal(text('0', null), 'At least EUR 0.00');
});

test('a limit with more decimals than its column is shown with all of them', () => {
  const text = (kind, decimals, min) => conditionText({ op: 'range', min, max: null }, column(kind, { code: 'EUR', decimals }), 'en-GB', new Map())
    .replaceAll(String.fromCharCode(160), ' ');
  assert.equal(text('currency', 2, '0.004'), 'At least EUR 0.004');
  assert.equal(text('currency', 2, '0.5000'), 'At least EUR 0.50');
  assert.equal(text('currency', 0, '12.5'), 'At least EUR 12.5');
  assert.equal(text('number', 2, '0.004'), 'At least 0.004');
  assert.equal(text('number', 2, '3'), 'At least 3.00');
});

test('a chip names people it knows, and never shows an identifier', () => {
  const text = (ids, entries, of = PERSON) => conditionText({ op: 'any_of_ids', ids }, of, 'en-GB', new Map(entries));
  assert.equal(text(['p1', 'p2', 'p3'], [['p1', 'Ann'], ['p2', 'Bo'], ['p3', 'Cy']]), 'Ann and 2 more');
  assert.equal(text(['p2', 'p1', 'p3'], [['p1', 'Ann']]), 'Ann and 2 more');
  assert.equal(text(['p1'], []), '…');
  assert.equal(text(['p1'], [['p1', null]]), 'Unknown person');
  assert.equal(text(['p1'], [['p1', null]], LOOKUP), 'Unknown item');
});

test('the dialog names its column, and OK gives what Rust made of the text', async () => {
  const { dialog, inputs, type, press, answer, body } = open(column('text'));
  assert.equal(dialog.querySelector('h2').textContent, 'Filter for: Field');
  assert.equal(document.activeElement, inputs()[0]);
  type(inputs()[0], ' bolt');
  await press('OK');
  assert.deepEqual(answer(), { op: 'contains', text: ' bolt' });
  assert.equal(body.querySelector('dialog'), null);
});

test('OK without anything filled in clears, as Clear does; Cancel and Escape change nothing', async () => {
  for (const kind of ['text', 'number', 'date', 'yes_no']) {
    const { press, answer } = open(column(kind));
    await press('OK');
    assert.equal(answer(), null, kind);
  }
  const stored = { op: 'contains', text: 'bolt' };
  const cleared = open(column('text'), stored);
  await cleared.press('Clear');
  assert.equal(cleared.answer(), null);
  const cancelled = open(column('text'), stored);
  cancelled.type(cancelled.inputs()[0], 'nut');
  await cancelled.press('Cancel');
  assert.equal(cancelled.answer(), undefined);
  const escaped = open(column('text'), stored);
  escaped.dialog.close();
  await settle();
  assert.equal(escaped.answer(), undefined);
});

test('a button empties the text box and leaves the dialog open', async () => {
  const { inputs, press, answer } = open(column('text'), { op: 'contains', text: 'bolt' });
  assert.equal(inputs()[0].value, 'bolt');
  await press('Empty');
  assert.equal(inputs()[0].value, '');
  assert.equal(document.activeElement, inputs()[0]);
  assert.equal(answer(), 'open');
});

test('Enter in a text field is OK, but not one held down or meant for an input method', async () => {
  const { inputs, type, answer } = open(column('text'));
  type(inputs()[0], 'bolt');
  inputs()[0].fire('keydown', { key: 'Enter', repeat: true });
  inputs()[0].fire('keydown', { key: 'Enter', isComposing: true });
  await settle();
  assert.equal(answer(), 'open');
  inputs()[0].fire('keydown', { key: 'Enter' });
  await settle();
  assert.deepEqual(answer(), { op: 'contains', text: 'bolt' });
});

test('Rust’s reason stands under the field it belongs to, and the dialog stays open', async () => {
  const { inputs, type, press, reasons, answer } = open(column('number'));
  const [min, max] = inputs();
  type(min, '1');
  type(max, 'abc');
  await press('OK');
  assert.deepEqual(reasons(), ['', NOT_A_NUMBER]);
  assert.equal(document.activeElement, max);
  assert.equal(max.getAttribute('aria-invalid'), 'true');
  assert.equal(min.hasAttribute('aria-invalid'), false);
  type(min, 'x');
  assert.deepEqual(reasons(), ['', ''], 'typing takes the reasons away');
  await press('OK');
  assert.deepEqual(reasons(), [NOT_A_NUMBER, NOT_A_NUMBER]);
  type(min, '9');
  type(max, '3');
  await press('OK');
  assert.deepEqual(reasons(), ['', 'The first value must not be more than the second.']);
  assert.equal(answer(), 'open');
  type(max, '');
  await press('OK');
  assert.deepEqual(answer(), { op: 'range', min: '9', max: null });
});

test('a text over the limit is refused before anything is sent', async () => {
  const { inputs, type, press, reasons, answer } = open(column('text'));
  type(inputs()[0], 'a'.repeat(1001));
  await press('OK');
  assert.deepEqual(reasons(), ['Use at most 1,000 characters.']);
  assert.equal(answer(), 'open');
});

test('a relative date shows its days, and opens as it was stored', async () => {
  const stored = { op: 'relative_count', direction: 'next', count: 3, unit: 'month' };
  const { dialog, inputs, selects, type, press, answer, reasons } = open(column('date', { time: false }), stored);
  const days = () => dialog.querySelector('.filter-days').textContent;
  const [mode, , direction, unit] = selects();
  assert.deepEqual([mode, direction, unit].map((select) => select.value), ['relative_count', 'next', 'month']);
  const count = inputs()[2];
  assert.equal(String(count.value), '3');
  assert.equal(days(), '1 Oct to 11 Dec 2026');
  type(count, 'x');
  assert.equal(days(), '');
  await press('OK');
  assert.ok(reasons().includes('Enter a number from 1 to 999.'));
  type(mode, 'relative');
  assert.equal(days(), '11 Dec 2026');
  assert.equal(count.closest('[hidden]') !== null, true);
  type(mode, 'between');
  type(inputs()[0], '2026-12-01');
  assert.equal(days(), '');
  await press('OK');
  assert.deepEqual(answer(), { op: 'between', from: '2026-12-01', to: null });
});

test('a date typed in part is refused, not taken for empty', async () => {
  const { inputs, press, reasons, answer } = open(column('date', { time: false }));
  inputs()[1].validity = { badInput: true };
  await press('OK');
  assert.deepEqual(reasons().slice(0, 2), ['', 'Enter a date, such as 2026-12-05.']);
  assert.equal(answer(), 'open');
});

test('a stored bound that no date box can show is kept', async () => {
  const stored = { op: 'between', from: '2026-12-01T10:00:00Z', to: null };
  const { inputs, press, answer } = open(column('date', { time: true }), stored);
  assert.equal(inputs()[0].value, stored.from);
  assert.equal(inputs()[0].getAttribute('type'), 'text');
  await press('OK');
  assert.deepEqual(answer(), stored);
});

test('yes/no has Any, Yes and No', async () => {
  const { selects, type, press, answer } = open(column('yes_no'), { op: 'is', value: false });
  assert.deepEqual(selects()[0].children.map((option) => option.textContent), ['Any', 'Yes', 'No']);
  assert.equal(selects()[0].value, 'false');
  type(selects()[0], 'true');
  await press('OK');
  assert.deepEqual(answer(), { op: 'is', value: true });
});

test('a choice that was removed stays listed and ticked, and Select all has a state between', async () => {
  const { inputs, listed, tick, press, answer } = open(STATUS, { op: 'any_of', values: ['Gone', 'Open'] });
  assert.deepEqual(listed(), ['+Open', '-Closed', '+Gone']);
  const [all, opened] = inputs();
  assert.equal(all.indeterminate, true);
  assert.equal(all.checked, false);
  tick(all, true);
  assert.deepEqual(listed(), ['+Open', '+Closed', '+Gone']);
  assert.equal(all.indeterminate, false);
  tick(opened, false);
  assert.equal(all.indeterminate, true);
  await press('OK');
  assert.deepEqual(answer(), { op: 'any_of', values: ['Closed', 'Gone'] });
});

test('a choice shows as its badge', () => {
  const { dialog } = open(STATUS);
  assert.equal(dialog.querySelector('.choice-mark').style.backgroundColor, '#0a0');
});

test('a search that fails and one without a match say different things', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  let answerWith = { status: 503, body: null };
  const { dialog, inputs, type, listed } = open(PERSON, { op: 'any_of_ids', ids: ['p1'] }, {
    people: (text) => (text === '' ? { status: 200, body: { people: PEOPLE } } : answerWith),
  });
  const status = () => dialog.querySelector('.filter-status').textContent;
  await settle();
  assert.equal(status(), '');
  assert.deepEqual(listed(), ['+Ann', '-Bo', '-Cy']);
  type(inputs()[0], 'x');
  t.mock.timers.tick(200);
  await settle();
  assert.equal(status(), 'The search didn’t work. Try again.');
  assert.deepEqual(listed(), ['+Ann'], 'what is ticked stays');
  answerWith = { status: 200, body: { people: [] } };
  type(inputs()[0], 'xy');
  t.mock.timers.tick(200);
  await settle();
  assert.equal(status(), 'No matches.');
});

test('Enter in the search box searches at once, also again after a failure, and leaves the dialog open', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  let works = false;
  const { dialog, inputs, type, searches, listed, answer } = open(PERSON, null, {
    people: () => (works ? { status: 200, body: { people: PEOPLE } } : { status: 503, body: null }),
  });
  const status = () => dialog.querySelector('.filter-status').textContent;
  const enter = (fields = {}) => inputs()[0].fire('keydown', { key: 'Enter', ...fields });
  await settle();
  type(inputs()[0], 'a');
  enter({ repeat: true });
  enter({ isComposing: true });
  assert.deepEqual(searches, ['']);
  enter();
  assert.deepEqual(searches, ['', 'a']);
  await settle();
  assert.equal(status(), 'The search didn’t work. Try again.');
  works = true;
  enter();
  assert.equal(status(), 'Searching…');
  await settle();
  t.mock.timers.tick(200);
  assert.deepEqual(searches, ['', 'a', 'a'], 'the wait after typing ends with Enter');
  assert.equal(status(), '');
  assert.deepEqual(listed(), ['-Ann', '-Bo', '-Cy']);
  assert.equal(answer(), 'open');
});

test('typing waits, and only the newest search’s answer counts', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const waiting = new Map();
  const { inputs, type, listed, searches } = open(PERSON, null, {
    people: (text) => new Promise((resolve) => {
      waiting.set(text, (people) => resolve({ status: 200, body: { people } }));
    }),
  });
  type(inputs()[0], 'a');
  type(inputs()[0], 'an');
  t.mock.timers.tick(199);
  assert.deepEqual(searches, ['']);
  t.mock.timers.tick(1);
  assert.deepEqual(searches, ['', 'an']);
  waiting.get('an')([PEOPLE[0]]);
  await settle();
  waiting.get('')(PEOPLE);
  await settle();
  assert.deepEqual(listed(), ['-Ann']);
});

test('Select all (visible) adds what is shown, and ticks stay when the search changes', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { dialog, inputs, type, tick, listed, press, answer } = open(PERSON, null, {
    people: (text) => ({ status: 200, body: { people: PEOPLE.filter(({ name }) => name.toLowerCase().includes(text)) } }),
  });
  await settle();
  assert.match(dialog.textContent, /Select all \(visible\)/);
  const all = () => inputs()[1];
  tick(inputs()[4], true);
  assert.deepEqual(listed(), ['-Ann', '-Bo', '+Cy'], 'a ticked entry does not move under the pointer');
  type(inputs()[0], 'bo');
  t.mock.timers.tick(200);
  await settle();
  assert.deepEqual(listed(), ['+Cy', '-Bo']);
  assert.equal(all().indeterminate, true);
  tick(all(), true);
  assert.deepEqual(listed(), ['+Cy', '+Bo']);
  type(inputs()[0], 'ann');
  t.mock.timers.tick(200);
  await settle();
  assert.deepEqual(listed(), ['+Cy', '+Bo', '-Ann']);
  await press('OK');
  assert.deepEqual(answer(), { op: 'any_of_ids', ids: ['p3', 'p2'] });
});

test('ticking stops at 200 and says so', async () => {
  const many = Array.from({ length: 100 }, (_, index) => ({ id: `m${index}`, name: `M ${index}` }));
  const ids = Array.from({ length: 150 }, (_, index) => `t${index}`);
  const { inputs, tick, listed, reasons, press, answer } = open(PERSON, { op: 'any_of_ids', ids }, {
    people: () => ({ status: 200, body: { people: many } }),
  });
  await settle();
  const ticked = () => listed().filter((entry) => entry.startsWith('+')).length;
  tick(inputs()[1], true);
  assert.equal(ticked(), 200);
  assert.deepEqual(reasons(), ['You can choose at most 200.']);
  assert.equal(inputs()[1].indeterminate, true);
  tick(inputs().at(-1), true);
  assert.equal(ticked(), 200);
  assert.deepEqual(reasons(), ['You can choose at most 200.']);
  tick(inputs()[2], false);
  assert.deepEqual(reasons(), ['']);
  await press('OK');
  assert.equal(answer().ids.length, 199);
});

test('with 200 ticked and more on show, Select all unticks them', async () => {
  const ids = Array.from({ length: 200 }, (_, index) => `t${index}`);
  const { inputs, tick, listed, reasons } = open(PERSON, { op: 'any_of_ids', ids });
  await settle();
  assert.equal(listed().length, 203);
  tick(inputs()[1], true);
  assert.ok(listed().every((entry) => entry.startsWith('-')));
  assert.equal(inputs()[1].indeterminate, false);
  assert.deepEqual(reasons(), ['']);
});

test('a ticked person who can’t be found stays ticked, and no identifier is shown', async () => {
  const { listed, press, answer, searches } = open(PERSON, { op: 'any_of_ids', ids: ['gone', 'p2'] });
  assert.deepEqual(listed(), ['+…', '+…']);
  await settle();
  assert.deepEqual(listed(), ['+Unknown person', '+Bo', '-Ann', '-Cy']);
  assert.deepEqual(searches, [''], 'one search gives the matches and the names');
  await press('OK');
  assert.deepEqual(answer(), { op: 'any_of_ids', ids: ['gone', 'p2'] });
});

test('a ticked item beyond the first matches is named from its own list', async () => {
  const asked = [];
  const { listed } = open(LOOKUP, { op: 'any_of_ids', ids: ['i9', 'i8'] }, {
    lookup: async () => ({ status: 200, body: { items: [{ id: 'i1', shown: 'Bolt' }] } }),
    items: async (list, ids) => {
      asked.push([list, ids]);
      return { status: 200, body: { pinned: [{ id: 'i9', values: { title: 'Washer' } }] } };
    },
  });
  await settle();
  assert.deepEqual(asked, [['other', ['i9', 'i8']]]);
  assert.deepEqual(listed(), ['+Washer', '+Unknown item', '-Bolt']);
});

test('a failed request leaves items unnamed, while a list that is gone has none', async () => {
  for (const [status, text] of [[503, '+…'], [404, '+Unknown item'], [403, '+Unknown item']]) {
    const { listed } = open(LOOKUP, { op: 'any_of_ids', ids: ['i9'] }, {
      lookup: async () => ({ status, body: null }),
      items: async () => ({ status, body: null }),
    });
    await settle();
    assert.deepEqual(listed(), [text]);
  }
});

test('once a search works again, the ticked names that failed before are asked for again', async () => {
  let works = false;
  const answer = (body) => (works ? { status: 200, body } : { status: 503, body: null });
  const { inputs, listed } = open(LOOKUP, { op: 'any_of_ids', ids: ['i9'] }, {
    lookup: async () => answer({ items: [{ id: 'i1', shown: 'Bolt' }] }),
    items: async () => answer({ pinned: [{ id: 'i9', values: { title: 'Washer' } }] }),
  });
  await settle();
  assert.deepEqual(listed(), ['+…']);
  works = true;
  inputs()[0].fire('keydown', { key: 'Enter' });
  await settle();
  assert.deepEqual(listed(), ['+Washer', '-Bolt']);
});

test('the dialog gives the focus back to what opened it', async () => {
  const { opener, press } = open(column('text'));
  await press('Cancel');
  assert.equal(document.activeElement, opener);
  assert.equal(opener.getAttribute('aria-expanded'), 'false');
});
