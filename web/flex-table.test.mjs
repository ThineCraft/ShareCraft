import test from 'node:test';
import assert from 'node:assert/strict';
import { h } from './common.js';
import { create, emptyMessage } from './flex-table.js';
import { standInPage } from './page-stand-in.test.mjs';

test('an empty list says there are none, or that none match the filters', () => {
  assert.equal(emptyMessage(false), 'There are no items.');
  assert.equal(emptyMessage(true), 'No items match the filters.');
});

const COMMANDS = ['details', 'edit', 'history', 'pin', 'delete'];
const row = (id, number = 1, values = {}) => ({
  id, number, version: 'v', title: `Item ${id}`, values: { name: `Name ${id}`, ...values }, commands: COMMANDS,
});
const pinnedRow = (id) => ({ ...row(id, null), commands: ['details', 'edit', 'history', 'unpin', 'delete'] });
const head = (id, more = {}) => ({
  column: { id, name: id, kind: { kind: 'text' } },
  width: null,
  sort: null,
  filtered: false,
  sortable: true,
  editable: true,
  ...more,
});
const STATUS = { id: 'status', name: 'status', kind: { kind: 'choice', multiple: false, choices: [{ value: 'Open', colour: '#0a0' }] } };
const LINES = {
  id: 'lines',
  name: 'Lines',
  repeating: true,
  fields: [{ column: { id: 'part', name: 'Part', kind: { kind: 'text' } }, uses: { hidden: false } }],
  groups: [],
};

function setup(first = {}, views = {}) {
  const { body } = standInPage();
  const [problem, root] = [h('div'), h('div')];
  body.append(problem, root);
  const sent = [];
  const hooked = [];
  const natural = { name: 100 };
  const table = create({
    root,
    problem,
    send: (event) => sent.push(event),
    format: { text: (column, value) => String(value ?? '') },
    groups: [LINES],
    hooks: { history: (id) => hooked.push(['history', id]), filter: (id) => hooked.push(['filter', id]) },
    measure: () => new Map([['number', 30], ['chevron', 40], ['name', natural.name], ['status', 90], ['commands', 160]]),
  });
  const draw = (rows = {}, more = {}, panel = null) => table.draw({
    panel,
    views: { state: 'ready', current: { filters: [] }, ...views, ...more },
    rows: {
      state: 'ready', message: null, columns: [head('name')], rows: [row('a', 1), row('b', 2), row('c', 3)],
      pinned: [], details: [], cell: null, lanes: null, chips: null, ...rows,
    },
  });
  draw(first);
  const rowOf = (id) => root.querySelector(`tr[data-row="${id}"]`);
  const button = (id, command) => rowOf(id).querySelector(`button[data-command="${command}"]`);
  const cell = (id, column = 'name') => rowOf(id).querySelector(`td[data-key="${column}"]`);
  const width = (key = 'name') => root.querySelector(`col[data-key="${key}"]`).style.width;
  return { root, problem, sent, hooked, table, draw, rowOf, button, cell, natural, width };
}

const cellEdit = (id, more = {}) => ({ row: id, column: 'name', value: `Name ${id}`, reason: null, saving: false, ...more });

test('a redraw keeps every button, its focus and the cells that did not change', () => {
  const { draw, button, cell } = setup();
  const before = ['details', 'edit', 'history', 'pin', 'delete'].map((command) => button('b', command));
  const text = cell('b').childNodes[0];
  button('b', 'delete').focus();
  draw();
  assert.deepEqual(['details', 'edit', 'history', 'pin', 'delete'].map((command) => button('b', command)), before);
  assert.equal(document.activeElement, before[4]);
  assert.equal(cell('b').childNodes[0], text);
});

test('a row that moves up keeps the focus, also when pinning turns Pin into Unpin', () => {
  const { draw, button, root } = setup();
  const pin = button('c', 'pin');
  pin.focus();
  draw({ pinned: [pinnedRow('c')], rows: [row('a', 1), row('b', 2)] });
  assert.deepEqual(root.querySelectorAll('tr[data-row]').map((tr) => tr.dataset.row), ['c', 'a', 'b']);
  assert.equal(document.activeElement, pin);
  assert.equal(pin.dataset.command, 'unpin');
  assert.equal(pin.getAttribute('aria-label'), 'Unpin Item c');
});

test('after a row is deleted the focus goes to the next row’s button, else the previous, else the table', () => {
  const { draw, button, root } = setup();
  button('b', 'delete').focus();
  draw({ rows: [row('a', 1), row('c', 2)] });
  assert.equal(document.activeElement, button('c', 'delete'));
  draw({ rows: [row('a', 1)] });
  assert.equal(document.activeElement, button('a', 'delete'));
  draw({ rows: [] });
  assert.equal(document.activeElement, root.querySelector('.list-scroll'));
});

test('a redraw does not take the focus from elsewhere', () => {
  const { draw, root } = setup();
  draw({ rows: [] });
  assert.equal(document.activeElement, document.body);
  assert.equal(root.contains(document.activeElement), false);
});

test('a row that is pinned and listed is drawn once', () => {
  const { draw, root } = setup();
  draw({ pinned: [pinnedRow('a')] });
  draw();
  assert.deepEqual(root.querySelectorAll('tr[data-row]').map((tr) => tr.dataset.row), ['a', 'b', 'c']);
});

test('the row of the item in the panel is marked, and can take the focus', () => {
  const { draw, rowOf, button, table } = setup();
  draw({}, {}, { row: 'b' });
  assert.equal(rowOf('b').classList.contains('open-row'), true);
  assert.equal(rowOf('b').getAttribute('aria-current'), 'true');
  assert.equal(rowOf('a').hasAttribute('aria-current'), false);
  draw();
  assert.equal(rowOf('b').classList.contains('open-row'), false);
  assert.equal(table.focusRow('b'), true);
  assert.equal(document.activeElement, button('b', 'open'));
  assert.equal(table.focusRow('gone'), false);
});

test('each button sends its event', () => {
  const { button, sent, hooked, root } = setup({ pinned: [pinnedRow('p')] });
  for (const command of ['open', 'details', 'edit', 'history', 'pin', 'delete']) button('a', command).press();
  button('p', 'unpin').press();
  root.querySelector('button[data-command="sort"]').press();
  root.querySelector('button[data-command="filter"]').press();
  assert.deepEqual(sent, [
    { event: 'open_row', row: 'a' },
    { event: 'toggle_details', row: 'a' },
    { event: 'open_row', row: 'a' },
    { event: 'toggle_pin', row: 'a' },
    { event: 'delete_row', row: 'a' },
    { event: 'toggle_pin', row: 'p' },
    { event: 'cycle_sort', column: 'name' },
  ]);
  assert.deepEqual(hooked, [['history', 'a'], ['filter', 'name']]);
});

test('a pinned row has a button that opens it', () => {
  const { button, sent } = setup({ pinned: [pinnedRow('p')] });
  assert.equal(button('p', 'open').getAttribute('aria-label'), 'Open pinned item: Item p');
  assert.equal(button('a', 'open').getAttribute('aria-label'), 'Open item 1: Item a');
  button('p', 'open').press();
  assert.deepEqual(sent, [{ event: 'open_row', row: 'p' }]);
});

test('Enter or F2 edits an editable cell of any kind, and only that', () => {
  const { draw, cell, sent } = setup();
  draw({ columns: [head('status', { column: STATUS }), head('name', { editable: false })] });
  assert.equal(cell('a', 'status').getAttribute('tabindex'), '0');
  assert.equal(cell('a').hasAttribute('tabindex'), false);
  cell('a', 'status').fire('keydown', { key: 'Enter' });
  cell('a', 'status').fire('keydown', { key: 'F2' });
  cell('a', 'status').fire('keydown', { key: 'Enter', repeat: true });
  assert.deepEqual(sent, [1, 2].map(() => ({ event: 'start_cell', row: 'a', column: 'status' })));
});

test('two clicks on an editable cell edit it, and on another they open the item', () => {
  const { cell, sent, draw } = setup();
  cell('a').press();
  cell('a').press();
  draw({ columns: [head('name', { editable: false })] });
  cell('a').press();
  cell('a').press();
  assert.deepEqual(sent, [{ event: 'start_cell', row: 'a', column: 'name' }, { event: 'open_row', row: 'a' }]);
});

test('a closed cell shows its value again and takes the focus back', () => {
  const { draw, cell } = setup();
  draw({ cell: cellEdit('b') });
  const input = cell('b').querySelector('input');
  assert.equal(document.activeElement, input);
  input.value = 'half';
  draw({ cell: cellEdit('b'), rows: [row('c', 1), row('b', 2)] });
  assert.equal(cell('b').querySelector('input'), input, 'another answer leaves it open');
  assert.equal(document.activeElement, input);
  assert.equal(input.value, 'half');
  draw();
  assert.equal(cell('b').textContent, 'Name b');
  assert.equal(document.activeElement, cell('b'));
});

test('when the next cell opens as the last one closes, the focus is in the new one', () => {
  const { draw, cell, sent } = setup();
  draw({ cell: cellEdit('a') });
  draw({ cell: cellEdit('b') });
  assert.equal(document.activeElement, cell('b').querySelector('input'));
  assert.equal(cell('a').textContent, 'Name a');
  assert.deepEqual(sent, []);
});

test('a font that arrives while a cell is open changes the widths once the cell closes', () => {
  const { draw, natural, width } = setup();
  natural.name = 140;
  document.fonts.fire('loadingdone');
  assert.equal(width(), '140px');
  draw({ cell: cellEdit('b') });
  natural.name = 170;
  document.fonts.fire('loadingdone');
  assert.equal(width(), '140px');
  draw();
  assert.equal(width(), '170px');
});

test('widths from the content stay when the first change makes a copy of the view, and not in another view', () => {
  const { draw, natural, width } = setup();
  const view = (current) => draw({ rows: [row('d', 1)] }, { current: { filters: [], ...current } });
  view({ id: 'shared' });
  natural.name = 80;
  view({ id: 'copy', auto: true, parent: 'shared' });
  assert.equal(width(), '100px');
  view({ id: 'own', parent: 'shared' });
  assert.equal(width(), '80px');
  const all = '00000000-0000-0000-0000-000000000000';
  natural.name = 120;
  view({ id: all });
  natural.name = 70;
  view({ id: 'copy of all', auto: true, parent: null });
  assert.equal(width(), '120px');
});

test('the buttons of a row are in one line of their own', () => {
  const { button } = setup();
  const line = button('a', 'edit').parentElement;
  assert.equal(line.getAttribute('class'), 'row-buttons');
  assert.deepEqual(line.children.map((each) => each.dataset.command), ['edit', 'history', 'pin', 'delete']);
});

test('only the first sort key has aria-sort, and every key shows its direction and priority', () => {
  const { draw, root } = setup();
  const sorts = () => root.querySelectorAll('button[data-command="sort"]');
  const neutral = sorts()[0].querySelector('path').getAttribute('d');
  const two = (descending) => draw({
    columns: [
      head('name', { sort: { descending, priority: 2 } }),
      head('status', { column: STATUS, sort: { descending: !descending, priority: 1 } }),
    ],
  });
  two(true);
  const headings = root.querySelectorAll('th[data-column]');
  assert.deepEqual(headings.map((th) => th.getAttribute('aria-sort')), [null, 'ascending']);
  assert.deepEqual(sorts().map((button) => button.textContent), ['2', '1']);
  assert.equal(sorts()[0].getAttribute('aria-label'), 'Sort by name, descending, priority 2');
  const down = sorts()[0].querySelector('path').getAttribute('d');
  two(false);
  const up = sorts()[0].querySelector('path').getAttribute('d');
  assert.equal(new Set([neutral, up, down]).size, 3);
});

test('an open row shows its entries, its failure, or that they are loading', () => {
  const { draw, root, button } = setup();
  const details = (more) => draw({ details: [{ row: 'a', state: 'ready', message: null, groups: null, ...more }] });
  const shown = () => root.querySelector('.details-row');
  details({ state: 'loading' });
  assert.equal(button('a', 'details').getAttribute('aria-expanded'), 'true');
  assert.equal(button('b', 'details').getAttribute('aria-expanded'), 'false');
  assert.equal(shown().textContent, 'Loading…');
  details({ groups: { lines: [{ id: 'e', values: { part: 'Chair' }, groups: {} }] } });
  assert.match(shown().textContent, /Lines.*Part.*Chair/);
  const section = shown().querySelector('section');
  details({ groups: { lines: [{ id: 'e', values: { part: 'Chair' }, groups: {} }] } });
  assert.equal(shown().querySelector('section'), section, 'unchanged details are left alone');
  details({ state: 'failed', message: 'It could not be read.' });
  assert.equal(shown().textContent, 'It could not be read.');
});

test('choices show as their text with the colour as a mark', () => {
  const { draw, cell } = setup();
  draw({ columns: [head('status', { column: STATUS })], rows: [row('a', 1, { status: 'Open' })] });
  assert.equal(cell('a', 'status').textContent, 'Open');
  assert.equal(cell('a', 'status').querySelector('.choice-mark').style.backgroundColor, '#0a0');
});

test('it says when it is busy, and Refresh asks for what failed', () => {
  const { draw, root, problem, sent } = setup();
  draw({ state: 'loading' });
  assert.equal(root.getAttribute('aria-busy'), 'true');
  const refresh = problem.querySelector('button[data-command="refresh"]');
  assert.equal(refresh.hidden, true);
  draw({ state: 'failed', message: 'No answer.' });
  assert.equal(root.getAttribute('aria-busy'), 'false');
  assert.equal(problem.querySelector('p').textContent, 'No answer.');
  refresh.press();
  draw({ state: 'failed', rows: [] }, { state: 'failed' });
  refresh.press();
  assert.deepEqual(sent, [{ event: 'refresh' }, { event: 'retry_save' }]);
  draw({ state: 'loading' });
  assert.equal(document.activeElement, root.querySelector('.list-scroll'), 'the hidden button passes the focus on');
});

test('why the rows could not be read stands above them, and is said once', () => {
  const { draw, root, problem } = setup();
  const line = problem.querySelector('p');
  const below = root.querySelector('.rows-message');
  // A part of the page is read aloud when it changes only if it was there before.
  assert.equal(line.getAttribute('role'), 'status');
  assert.equal(line.closest('[hidden]'), null);
  let written = 0;
  const write = line.replaceChildren.bind(line);
  line.replaceChildren = (...nodes) => {
    written += 1;
    write(...nodes);
  };
  draw({ state: 'failed', message: 'No answer.' });
  draw({ state: 'failed', message: 'No answer.' }, {}, { row: 'b' });
  assert.equal(written, 1);
  assert.equal(line.textContent, 'No answer.');
  assert.equal(below.textContent, '');
  draw({ state: 'failed', message: null, rows: [] });
  assert.equal(line.textContent, 'The items could not be read.');
  assert.equal(below.textContent, '', 'that there are none is not known');
  draw({ rows: [] });
  assert.equal(line.textContent, '');
  assert.equal(below.textContent, 'There are no items.');
});

test('each value’s cell names its kind, by which the print keeps numbers whole', () => {
  const { cell } = setup({ columns: [head('name'), head('status', { column: STATUS })] });
  assert.equal(cell('a').dataset.kind, 'text');
  assert.equal(cell('a', 'status').dataset.kind, 'choice');
});

test('lanes and chips hide the table, which comes back whole', () => {
  const { draw, root, cell } = setup();
  draw({ chips: { chips: [] } }, { current: { filters: [], mode: 'chips' } });
  assert.equal(root.querySelector('.list-scroll').hidden, true);
  // Also when the lanes can't be drawn. Without rows of its own the table then says nothing of them.
  draw({ rows: [] }, { current: { filters: [], mode: 'kanban' } });
  assert.equal(root.querySelector('.list-scroll').hidden, true);
  assert.equal(root.querySelector('.rows-message').textContent, '');
  draw();
  assert.equal(root.querySelector('.list-scroll').hidden, false);
  assert.equal(cell('a').textContent, 'Name a');
});
