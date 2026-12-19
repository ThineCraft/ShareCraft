import test from 'node:test';
import assert from 'node:assert/strict';
import { h } from './common.js';
import { create } from './filter-strip.js';
import { standInPage } from './page-stand-in.test.mjs';

const COLUMNS = new Map([
  ['name', 'text'], ['city', 'text'], ['amount', 'number'], ['owner', 'person'],
].map(([id, kind]) => [id, { id, name: id[0].toUpperCase() + id.slice(1), kind: { kind } }]));
COLUMNS.set('part', { id: 'part', name: 'Part', kind: { kind: 'lookup', list: 'parts', shown: 'title' } });
const contains = (column, text) => ({ column, condition: { op: 'contains', text } });
const people = (...ids) => ({ column: 'owner', condition: { op: 'any_of_ids', ids } });
const settle = () => new Promise((resolve) => setImmediate(resolve));

// The strip with a filter icon and a table beside it. `set_filter` and `clear_all` do what Rust does.
function setup(filters = [], { sort = [], found = [], source = {} } = {}) {
  const { body } = standInPage();
  const root = h('div');
  const icon = h('button', {}, 'Filter');
  const rows = h('div', { tabindex: '-1' });
  body.append(root, icon, rows);
  const sent = [];
  const said = [];
  const asked = [];
  const view = { id: 'shared', parent: null, auto: false, columns: [{ column: 'name', width: null }, { column: 'city', width: null }], filters, sort };
  const draw = (more = {}) => strip.draw({
    views: { state: 'ready', current: view },
    rows: { state: 'ready', rows: [], pinned: [], ...more },
  });
  const strip = create({
    root,
    send(event) {
      sent.push(event);
      if (event.event === 'set_filter') {
        view.filters = view.filters.filter((filter) => filter.column !== event.column);
        if (event.condition) view.filters.push({ column: event.column, condition: event.condition });
      } else {
        view.filters = [];
        view.sort = [];
      }
      draw();
    },
    columns: COLUMNS,
    source: {
      people: async (column, text) => {
        asked.push([column, text]);
        return { status: 200, body: { people: found } };
      },
      ...source,
    },
    wasm: {
      filter_condition: (_, draft) => {
        const { text } = JSON.parse(draft);
        return JSON.stringify({ ok: true, condition: text ? { op: 'contains', text } : null });
      },
    },
    locale: 'en-GB',
    today: () => '2026-12-11',
    hooks: { say: (text) => said.push(text), rows: () => rows.focus() },
  });
  draw();
  const bar = root.children[0];
  const chips = () => root.querySelectorAll('.chip');
  return {
    body, root, icon, rows, sent, said, asked, view, draw, strip, bar,
    texts: () => chips().map((chip) => chip.children[0].textContent),
    opens: (index) => chips()[index].children[0],
    removes: (index) => chips()[index].children[1],
    clearAll: () => root.querySelectorAll('button').at(-1),
    dialog: () => body.querySelector('dialog'),
    async finish(button) {
      body.querySelector('dialog').querySelectorAll('button').find((each) => each.textContent === button).press();
      await settle();
    },
  };
}

test('each filter has a chip, also one on a column that is not shown', () => {
  const { texts, removes, bar } = setup([contains('name', 'bolt'), { column: 'amount', condition: { op: 'range', min: '0', max: null } }]);
  assert.deepEqual(texts(), ['Name: bolt', 'Amount: At least 0']);
  assert.equal(removes(1).getAttribute('aria-label'), 'Remove the filter on Amount');
  assert.equal(bar.hidden, false);
});

test('the strip is hidden with nothing to clear, and shown for a sort alone', () => {
  assert.equal(setup().bar.hidden, true);
  const { bar, clearAll, sent, rows } = setup([], { sort: [{ column: 'name', descending: true }] });
  assert.equal(bar.hidden, false);
  clearAll().press();
  assert.deepEqual(sent, [{ event: 'clear_all' }]);
  assert.equal(bar.hidden, true);
  assert.equal(document.activeElement, rows);
});

test('after a chip is removed the focus goes to the next, else the previous, else the table', () => {
  const { removes, texts, rows, sent } = setup([contains('name', 'a'), contains('city', 'b'), contains('amount', 'c')]);
  removes(1).press();
  assert.deepEqual(sent, [{ event: 'set_filter', column: 'city', condition: null }]);
  assert.deepEqual(texts(), ['Name: a', 'Amount: c']);
  assert.equal(document.activeElement, removes(1));
  removes(1).press();
  assert.equal(document.activeElement, removes(0));
  removes(0).press();
  assert.equal(document.activeElement, rows);
});

test('a redraw keeps the chips and their focus, and takes no focus from elsewhere', () => {
  const { opens, draw, view, icon } = setup([contains('name', 'a'), contains('city', 'b')]);
  const chip = opens(1);
  chip.focus();
  draw({ state: 'loading' });
  assert.equal(opens(1), chip);
  assert.equal(document.activeElement, chip);
  icon.focus();
  view.filters = [];
  draw();
  assert.equal(document.activeElement, icon);
});

test('a chip opens its filter, filled in, and has the focus again afterwards', async () => {
  const { opens, dialog, finish, texts } = setup([contains('name', 'a')]);
  const chip = opens(0);
  chip.press();
  const input = dialog().querySelector('input');
  assert.equal(input.value, 'a');
  input.value = 'b';
  await finish('OK');
  assert.deepEqual(texts(), ['Name: b']);
  assert.equal(document.activeElement, chip);
});

test('when the chip that opened the dialog is gone the focus goes to the strip, or else to the table', async () => {
  const two = setup([contains('name', 'a'), contains('city', 'b')]);
  two.opens(0).press();
  await two.finish('Clear');
  assert.deepEqual(two.texts(), ['City: b']);
  assert.equal(document.activeElement, two.bar);
  const one = setup([contains('name', 'a')]);
  one.opens(0).press();
  await one.finish('Clear');
  assert.equal(document.activeElement, one.rows);
});

test('a filter still counts when the shared view was deleted meanwhile and the copy became the person’s own', async () => {
  const { strip, icon, view, draw, finish, dialog, sent } = setup();
  Object.assign(view, { id: 'copy', parent: 'shared', auto: true });
  draw();
  strip.open('name', icon);
  dialog().querySelector('input').value = 'x';
  Object.assign(view, { parent: null, auto: false });
  draw();
  await finish('OK');
  assert.deepEqual(sent, [{ event: 'set_filter', column: 'name', condition: { op: 'contains', text: 'x' } }]);
});

test('the filter icon has the focus again, whatever was chosen', async () => {
  for (const button of ['OK', 'Cancel', 'Clear']) {
    const { strip, icon, finish, dialog, sent } = setup();
    icon.focus();
    strip.open('name', icon);
    dialog().querySelector('input').value = 'x';
    await finish(button);
    assert.equal(document.activeElement, icon, button);
    assert.equal(sent.length, button === 'Cancel' ? 0 : 1, button);
  }
});

test('the dialog stays as it is through redraws, and its result goes to its own column', async () => {
  const { strip, icon, finish, dialog, draw, view, sent } = setup([contains('city', 'b')]);
  strip.open('name', icon);
  const input = dialog().querySelector('input');
  input.value = 'half';
  view.filters = [];
  view.columns = [{ column: 'name', width: null }];
  draw();
  assert.equal(dialog().querySelector('input'), input);
  assert.equal(input.value, 'half');
  await finish('OK');
  assert.deepEqual(sent, [{ event: 'set_filter', column: 'name', condition: { op: 'contains', text: 'half' } }]);
});

test('a result for a column that has gone changes nothing and says so', async () => {
  const { strip, icon, finish, dialog, draw, view, sent, said } = setup();
  strip.open('name', icon);
  dialog().querySelector('input').value = 'x';
  view.columns = [{ column: 'city', width: null }];
  draw();
  await finish('OK');
  assert.deepEqual(sent, []);
  assert.deepEqual(said, ['Name is no longer in this view, so its filter was not changed.']);
});

test('a result never goes to another view, even one with the same column', async () => {
  for (const button of ['OK', 'Clear']) {
    const { strip, icon, finish, dialog, draw, view, sent, said } = setup([contains('name', 'a')]);
    strip.open('name', icon);
    dialog().querySelector('input').value = 'x';
    view.id = 'other';
    draw();
    await finish(button);
    assert.deepEqual(sent, [], button);
    assert.deepEqual(said, ['Another view is open now, so the filter on Name was not changed.'], button);
  }
});

test('the person’s own copy of the view is the same view', async () => {
  const copies = [
    [{ id: 'shared' }, { id: 'copy', auto: true, parent: 'shared' }],
    [{ id: '00000000-0000-0000-0000-000000000000' }, { id: 'copy', auto: true, parent: null }],
  ];
  for (const [original, copy] of copies) {
    const { strip, icon, finish, dialog, draw, view, sent, said } = setup();
    Object.assign(view, original);
    draw();
    strip.open('name', icon);
    dialog().querySelector('input').value = 'x';
    Object.assign(view, copy);
    draw();
    await finish('OK');
    assert.deepEqual(sent, [{ event: 'set_filter', column: 'name', condition: { op: 'contains', text: 'x' } }]);
    assert.deepEqual(said, []);
  }
});

test('after a failed search a name stays unknown, and the next dialog asks again', async () => {
  let asked = 0;
  let answer = { status: 0, body: null };
  const { draw, texts, opens, finish } = setup([people('p1')], {
    source: {
      people: async () => {
        asked += 1;
        return answer;
      },
    },
  });
  await settle();
  draw();
  draw();
  await settle();
  assert.equal(asked, 1, 'a redraw does not ask again');
  assert.deepEqual(texts(), ['Owner: …']);
  answer = { status: 200, body: { people: [{ id: 'p1', name: 'Ann' }] } };
  opens(0).press();
  await settle();
  assert.equal(asked, 2);
  assert.deepEqual(texts(), ['Owner: Ann']);
  await finish('Cancel');
});

test('with many ticked the chip names one that still exists', async () => {
  const ids = Array.from({ length: 60 }, (_, index) => `i${index}`);
  const { texts } = setup([{ column: 'part', condition: { op: 'any_of_ids', ids } }], {
    source: {
      items: async (_, some) => ({
        status: 200,
        body: { pinned: some.includes('i55') ? [{ id: 'i55', values: { title: 'Bolt' } }] : [] },
      }),
    },
  });
  await settle();
  assert.deepEqual(texts(), ['Part: Bolt and 59 more']);
});

test('a name that is not known is looked for once the rows are there, and only once', async () => {
  const { draw, texts, asked, view } = setup([], { found: [{ id: 'p1', name: 'Ann' }] });
  view.filters = [people('p1')];
  draw({ state: 'loading' });
  assert.deepEqual(asked, []);
  assert.deepEqual(texts(), ['Owner: …']);
  draw();
  draw();
  await settle();
  assert.deepEqual(asked, [['owner', '']]);
  assert.deepEqual(texts(), ['Owner: Ann']);
  view.filters = [people('p7')];
  draw();
  await settle();
  draw();
  assert.equal(asked.length, 2);
  assert.deepEqual(texts(), ['Owner: Unknown person']);
});

test('a name in the rows needs no search', () => {
  const { draw, texts, asked, view } = setup();
  view.filters = [people('p1', 'p2', 'p3')];
  draw({ rows: [{ id: 'r', values: { owner: { id: 'p2', name: 'Bo' } } }] });
  assert.deepEqual(asked, []);
  assert.deepEqual(texts(), ['Owner: Bo and 2 more']);
});

test('the chip for items that need correcting shows the count and asks the page to look for them', () => {
  const { body } = standInPage();
  const root = h('div');
  body.append(root);
  let on = false;
  const said = [];
  const strip = create({
    root,
    send() {},
    columns: COLUMNS,
    source: {},
    wasm: {},
    locale: 'en-GB',
    today: () => '2026-12-11',
    hooks: { say: (text) => said.push(text), rows() {} },
    flagged: { active: () => on, set: (value) => { on = value; } },
  });
  const chip = root.children[0];
  strip.draw({ views: { state: 'ready', current: { id: 'v', parent: null, auto: false, columns: [], filters: [], sort: [] } }, rows: { state: 'ready', rows: [], pinned: [] } });
  assert.equal(chip.hidden, true);
  strip.setFlagged(1200);
  assert.equal(chip.hidden, false);
  assert.equal(chip.textContent, 'Needs correcting (1,200)');
  assert.equal(chip.getAttribute('aria-pressed'), 'false');
  chip.press();
  assert.equal(on, true);
  assert.equal(chip.getAttribute('aria-pressed'), 'true');
  assert.deepEqual(said, ['Showing the items that need correcting.']);
  // With nothing left to correct, the pressed chip stays so that it can be turned off.
  strip.setFlagged(0);
  assert.equal(chip.hidden, false);
  chip.press();
  assert.equal(on, false);
  strip.setFlagged(0);
  assert.equal(chip.hidden, true);
});