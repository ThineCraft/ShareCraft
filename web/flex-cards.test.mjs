import test from 'node:test';
import assert from 'node:assert/strict';
import { edgeScroll } from './card-drag.js';
import { h } from './common.js';
import { create } from './flex-cards.js';
import { create as createTable } from './flex-table.js';
import { standInPage } from './page-stand-in.test.mjs';
import { createPort } from './table-port.js';

const CHOICES = [{ value: 'New', colour: '#3355aa' }, { value: 'Working', colour: null }, { value: 'Done', colour: '#338855' }];
const TITLE = { id: 'title', name: 'Title', kind: { kind: 'text' } };
const STATUS = { id: 'status', name: 'Status', kind: { kind: 'choice', multiple: false, choices: CHOICES } };
const DUE = { id: 'due', name: 'Due', kind: { kind: 'date' } };
const OWNER = { id: 'owner', name: 'Owner', kind: { kind: 'person' } };
const PLACE = { id: 'place', name: 'Place', kind: { kind: 'text' } };
const COLUMNS = [TITLE, STATUS, DUE, OWNER, PLACE];
const head = (column, more = {}) => ({ column, width: null, sort: null, filtered: false, sortable: true, editable: true, ...more });

// What Rust does with a list of items, as far as these tests need it. `items` are `{ id, status, … }`,
// `saved` the lanes the cards are in on the server, and `refuse` why a move is refused.
function pretendClient(items, { mode = 'kanban', movable = true, commands = ['edit', 'history', 'pin', 'delete'] } = {}) {
  const state = {
    items, mode, movable, commands, label: 'title', colour: 'status', lane: 'status', limit: 2, more: {}, pinned: [], panel: null,
    columns: COLUMNS.map((column) => head(column)), seen: [], refuse: null, rows: 'ready', effects: () => [],
  };
  const row = (item) => ({
    id: item.id, number: null, version: 'v', title: item.title || 'Untitled item', values: { ...item },
    commands: state.commands.map((each) => (each === 'pin' && state.pinned.includes(item.id) ? 'unpin' : each)),
  });
  function lanes() {
    if (state.mode !== 'kanban' || !state.lane) return null;
    const of = (value) => state.items.filter((item) => (item.status ?? null) === value);
    return {
      column: 'status',
      movable: state.movable,
      lanes: [...CHOICES.map(({ value, colour }) => ({ value, label: value, colour })), { value: null, label: 'No value', colour: null }]
        .map((lane) => ({ ...lane, total: of(lane.value).length, cards: of(lane.value).slice(0, state.more[lane.value] ?? state.limit).map(row) })),
    };
  }
  function chips() {
    if (state.mode !== 'chips' || !state.label) return null;
    const all = [...state.items].sort((a, b) => state.pinned.includes(b.id) - state.pinned.includes(a.id));
    return {
      label: state.label,
      colour: state.colour,
      chips: all.map((item) => ({
        row: item.id,
        label: item[state.label] ?? null,
        choice: state.colour ? item[state.colour] ?? null : null,
        colour: CHOICES.find(({ value }) => state.colour && value === item[state.colour])?.colour ?? null,
      })),
    };
  }
  state.screen = () => {
    const listed = state.mode === 'kanban' ? [] : state.items;
    return {
      views: { state: 'ready', current: { id: 'v', filters: state.filters ?? [], mode: state.mode, chips: null, kanban: null } },
      panel: state.panel && { row: state.panel },
      rows: {
        state: state.rows, message: null, total: state.items.length, columns: state.columns, details: [], cell: null, lanes: lanes(), chips: chips(),
        rows: listed.filter(({ id }) => !state.pinned.includes(id)).map(row),
        pinned: listed.filter(({ id }) => state.pinned.includes(id)).map(row),
      },
    };
  };
  state.handle = (text) => {
    const { new_id: _, ...event } = JSON.parse(text);
    state.seen.push(event);
    const item = state.items.find(({ id }) => id === event.row);
    const effects = [...state.effects(event)];
    if (event.event === 'drop_card' && state.movable) {
      item.before = item.status ?? null;
      item.status = event.lane;
    } else if (event.event === 'refused') {
      item.status = item.before;
      effects.push({ effect: 'say', text: 'The card was not moved. Code is required.' }, { effect: 'highlight', row: event.row });
    } else if (event.event === 'more_cards') {
      state.more[event.lane] = (state.more[event.lane] ?? state.limit) + state.limit;
    } else if (event.event === 'set_mode') state.mode = event.mode;
    else if (event.event === 'open_row') state.panel = event.row;
    else if (event.event === 'close_panel') state.panel = null;
    else if (event.event === 'toggle_pin') state.pinned = state.pinned.includes(event.row) ? [] : [event.row];
    return JSON.stringify({ screen: state.screen(), effects });
  };
  return state;
}

const ITEMS = () => [
  { id: 'a', title: 'Ann', status: 'New', due: '1 May', owner: 'Bo', place: 'Here' },
  { id: 'b', title: 'Bob', status: 'New' },
  { id: 'c', title: 'Cas', status: 'Done' },
  { id: 'd', title: '', status: null },
];

// The cards, chips and table of one page, as list.js puts them together.
function setup(items = ITEMS(), options = {}) {
  const { body } = standInPage();
  const [problem, root, tableRoot, elsewhere] = [h('div'), h('div'), h('div'), h('button', {}, 'Elsewhere')];
  body.append(problem, root, tableRoot, elsewhere);
  const state = pretendClient(items, options);
  const hooked = [];
  const said = [];
  const send = (event) => port.send(event);
  const format = { text: (column, value) => String(value ?? ''), number: String };
  const table = createTable({
    root: tableRoot, problem, send, format, measure: () => new Map(), hooks: { rows: () => cards.focus('rows') },
  });
  const cards = create({
    root,
    send,
    format,
    columns: new Map(COLUMNS.map((column) => [column.id, column])),
    fields: options.fields ?? COLUMNS,
    titleColumn: 'title',
    hooks: {
      history: (row) => hooked.push(['history', row]),
      filter: (column, button) => hooked.push(['filter', column, button]),
      edit: (button) => hooked.push(['edit', button]),
      rows: () => table.focus('rows'),
    },
  });
  const port = createPort({
    client: state,
    source: { send: () => new Promise(() => {}) },
    draw(screen) {
      table.draw(screen);
      cards.draw(screen);
    },
    cell: table.cell,
    hooks: { say: (text) => said.push(text), highlight: (row) => cards.highlight(row), focus: (target) => cards.focus(target) },
    newId: () => 'n',
  });
  const redraw = () => send({ event: 'answered' });
  redraw();
  state.seen.length = 0;
  const lane = (name) => root.querySelectorAll('.lane').find((each) => each.querySelector('h3').textContent.startsWith(name));
  const card = (id) => root.querySelector(`.item-card[data-row="${id}"]`);
  const menu = () => root.querySelectorAll('.menu').find((each) => !each.hidden);
  return {
    body, root, problem, tableRoot, elsewhere, state, hooked, said, send, redraw, cards, table, lane, card, menu,
    names: (name) => lane(name).querySelectorAll('.item-card').map((each) => each.querySelector('.card-open').textContent),
    command: (id, name) => card(id).querySelector(`button[data-command="${name}"]`),
    entries: () => menu().querySelectorAll('button').map((each) => each.textContent),
    choose: (text) => menu().querySelectorAll('button').find((each) => each.textContent === text).press(),
    chip: (id) => root.querySelector(`.item-chip[data-row="${id}"]`),
    bar: (name) => root.querySelectorAll('.column-button').find((each) => each.textContent.startsWith(name)),
    events: (name) => state.seen.filter(({ event }) => event === name),
  };
}

// The lanes.

test('the lanes have their cards and how many, and a card what the item shows and offers', () => {
  const { root, names, card, lane } = setup();
  assert.deepEqual(root.querySelectorAll('.lane').map((each) => each.querySelector('h3').textContent), ['New2', 'Working0', 'Done1', 'No value1']);
  assert.deepEqual(names('New'), ['Ann', 'Bob']);
  assert.deepEqual(names('No value'), ['Untitled item']);
  assert.equal(lane('New').querySelector('.choice-mark').style.backgroundColor, '#3355aa');
  // Three more of the view's columns, as on the cards of today. The title is there already.
  assert.deepEqual(card('a').querySelectorAll('dt').map((each) => each.textContent), ['Status', 'Due', 'Owner']);
  assert.deepEqual(card('a').querySelectorAll('dd').map((each) => each.textContent), ['New', '1 May', 'Bo']);
  assert.deepEqual(card('b').querySelectorAll('dd').map((each) => each.textContent), ['New', '—', '—']);
  const buttons = card('a').querySelectorAll('button').map((each) => each.getAttribute('aria-label') ?? each.textContent);
  assert.deepEqual(buttons, ['Ann', 'Move to another lane: Ann', 'Edit Ann', 'History of Ann', 'Pin Ann', 'Delete Ann']);
});

test('a card has only the commands the person has', () => {
  const { card, state, redraw } = setup();
  const pin = card('a').querySelector('button[data-command=pin]');
  state.commands = ['history', 'pin'];
  state.pinned = ['a'];
  redraw();
  assert.deepEqual(card('a').querySelectorAll('button').map((each) => each.dataset.command), ['open', 'move', 'history', 'unpin']);
  assert.equal(card('a').querySelector('button[data-command=unpin]'), pin);
  assert.ok(card('a').classList.contains('pinned'));
});

test('the buttons of a card do what they say, and a click beside them opens the card', () => {
  const { command, card, state, hooked } = setup();
  command('a', 'open').press();
  command('a', 'edit').press();
  command('a', 'pin').press();
  command('a', 'delete').press();
  command('a', 'history').press();
  card('b').querySelector('dd').press();
  assert.deepEqual(state.seen, [
    { event: 'open_row', row: 'a' }, { event: 'open_row', row: 'a' }, { event: 'toggle_pin', row: 'a' },
    { event: 'delete_row', row: 'a' }, { event: 'open_row', row: 'b' },
  ]);
  assert.deepEqual(hooked, [['history', 'a']]);
});

test('the menu moves a card, which keeps the focus in its new lane', () => {
  const { command, entries, choose, names, card, state, menu } = setup();
  const button = command('a', 'move');
  const element = card('a');
  button.press();
  assert.equal(button.getAttribute('aria-expanded'), 'true');
  assert.equal(menu().getAttribute('aria-label'), 'Move “Ann” to');
  // Not the lane it is in.
  assert.deepEqual(entries(), ['Working', 'Done', 'No value']);
  assert.equal(document.activeElement.textContent, 'Working');
  choose('Done');
  assert.deepEqual(state.seen, [{ event: 'drop_card', row: 'a', lane: 'Done' }]);
  assert.deepEqual([names('New'), names('Done')], [['Bob'], ['Ann', 'Cas']]);
  assert.equal(card('a'), element, 'the card is the same one');
  assert.equal(document.activeElement, button);
  assert.equal(menu(), undefined);
  button.press();
  choose('No value');
  assert.deepEqual(state.seen.at(-1), { event: 'drop_card', row: 'a', lane: null });
});

test('the menu opens with the arrow keys and closes with Escape or its button', () => {
  const { command, menu, choose } = setup();
  const button = command('a', 'move');
  button.focus();
  button.fire('keydown', { key: 'ArrowUp' });
  assert.equal(document.activeElement.textContent, 'No value');
  document.activeElement.fire('keydown', { key: 'Escape' });
  assert.equal(menu(), undefined);
  assert.equal(document.activeElement, button);
  button.press();
  button.press();
  assert.equal(menu(), undefined);
  assert.equal(button.getAttribute('aria-expanded'), 'false');
  // Another card's button turns the one menu to that card.
  button.press();
  command('c', 'move').press();
  assert.equal(button.getAttribute('aria-expanded'), 'false');
  assert.equal(menu().getAttribute('aria-label'), 'Move “Cas” to');
  choose('New');
});

test('a refused move gives its reason, and the card goes back with the focus', () => {
  const { command, choose, names, said, send, card } = setup();
  command('a', 'move').press();
  choose('Done');
  send({ event: 'refused', row: 'a' });
  assert.deepEqual(names('New'), ['Ann', 'Bob']);
  assert.deepEqual(said, ['The card was not moved. Code is required.']);
  assert.equal(document.activeElement, command('a', 'move'));
  assert.ok(card('a').classList.contains('just-changed'));
});

test('an open menu closes when its card goes', () => {
  const { command, menu, state, redraw, root } = setup();
  command('c', 'move').press();
  state.items = state.items.filter(({ id }) => id !== 'c');
  redraw();
  assert.equal(menu(), undefined);
  assert.ok(root.contains(document.activeElement), 'the focus stays with the items');
});

test('where cards can’t be moved there is no menu and no dragging', () => {
  const { card, root, body, events } = setup(undefined, { movable: false });
  assert.equal(root.querySelector('button[data-command=move]'), null);
  assert.equal(root.querySelector('.lanes').classList.contains('movable'), false);
  pick(card('a'));
  assert.equal(body.querySelector('.card-ghost'), null);
  under(root.querySelectorAll('.lane')[2]);
  card('a').fire('pointerup', at(200));
  assert.deepEqual(events('drop_card'), []);
});

test('a lane shows more cards, and the focus goes on to the first new one', () => {
  const items = ['1', '2', '3', '4', '5'].map((id) => ({ id, title: `Item ${id}`, status: 'New' }));
  const { lane, names, state, card } = setup(items);
  const more = () => lane('New').querySelector('.lane-more');
  assert.equal(more().textContent, 'Show more (3)');
  assert.equal(lane('Done').querySelector('.lane-more').hidden, true);
  more().press();
  assert.deepEqual(state.seen, [{ event: 'more_cards', lane: 'New' }]);
  assert.equal(names('New').length, 4);
  assert.equal(more().textContent, 'Show more (1)');
  assert.equal(document.activeElement, card('3').querySelector('.card-open'));
  more().press();
  assert.equal(more().hidden, true);
  assert.equal(document.activeElement, card('5').querySelector('.card-open'));
});

test('a card moved to where it isn’t shown yet is brought into view', () => {
  const items = [...['1', '2', '3', '4', '5'].map((id) => ({ id, title: `Item ${id}`, status: 'Done' })), { id: 'z', title: 'Zoe', status: 'New' }];
  const { command, choose, names, events } = setup(items);
  command('z', 'move').press();
  choose('Done');
  assert.equal(names('Done').at(-1), 'Zoe');
  assert.equal(events('more_cards').length, 2);
  assert.equal(document.activeElement, command('z', 'move'));
});

test('a card too far down its new lane is not followed: the focus stays where it left', () => {
  const full = Array.from({ length: 20 }, (_, index) => ({ id: `d${index}`, title: `Done ${index}`, status: 'Done' }));
  const { command, choose, card, events, lane, names } = setup([...full, { id: 'z', title: 'Zoe', status: null }]);
  command('z', 'move').press();
  choose('Done');
  assert.equal(events('more_cards').length, 4);
  assert.equal(names('Done').length, 10);
  assert.equal(card('z'), null);
  assert.equal(document.activeElement, lane('No value').querySelector('h3'));
});

test('after such a move by dragging, the next card of the lane it left has the focus', () => {
  const full = Array.from({ length: 20 }, (_, index) => ({ id: `d${index}`, title: `Done ${index}`, status: 'Done' }));
  const { card, lane, command } = setup([...full, { id: 'y', title: 'Yo', status: 'New' }, { id: 'z', title: 'Zoe', status: 'New' }]);
  dragTo(card('y'), lane('Done'));
  assert.equal(card('y'), null);
  assert.equal(document.activeElement, command('z', 'open'));
});

test('a redraw leaves the element with the focus alone, as giving it again can scroll', () => {
  const { command, redraw } = setup();
  const button = command('b', 'edit');
  button.focus();
  let given = 0;
  button.focus = () => {
    given += 1;
  };
  redraw();
  assert.equal(given, 0);
});

test('a click that ends a text selection in the card does not open it, and text selected elsewhere changes nothing', (t) => {
  const { card, state, elsewhere } = setup(undefined, { movable: false });
  const [inside, other] = [card('a').querySelector('dd'), card('b').querySelector('dd')];
  let selection;
  globalThis.getSelection = () => selection;
  t.after(() => delete globalThis.getSelection);
  const opens = (anchorNode, focusNode, isCollapsed = false) => {
    selection = { anchorNode, focusNode, isCollapsed, toString: () => (isCollapsed ? '' : 'some words') };
    state.seen.length = 0;
    inside.press();
    return state.seen.some(({ event, row }) => event === 'open_row' && row === 'a');
  };
  // The browser keeps a selection when a card that can be moved is clicked.
  assert.equal(opens(elsewhere, elsewhere), true);
  assert.equal(opens(other, other), true);
  assert.equal(opens(inside, inside), false);
  assert.equal(opens(elsewhere, inside), false);
  assert.equal(opens(inside, elsewhere), false);
  assert.equal(opens(inside, inside, true), true);
});

test('a chip opens its item, whatever text is selected', (t) => {
  const { chip, state } = setup(undefined, { mode: 'chips' });
  globalThis.getSelection = () => ({ anchorNode: chip('a'), focusNode: chip('a'), isCollapsed: false, toString: () => 'Ann' });
  t.after(() => delete globalThis.getSelection);
  chip('a').press();
  assert.deepEqual(state.seen, [{ event: 'open_row', row: 'a' }]);
});

test('lanes without any item say so, as the table and the chips do', () => {
  const { tableRoot, state, redraw } = setup();
  const says = () => tableRoot.querySelector('.rows-message').textContent;
  assert.equal(says(), '');
  state.items = [];
  redraw();
  assert.equal(says(), 'There are no items.');
  state.filters = [{}];
  redraw();
  assert.equal(says(), 'No items match the filters.');
  // Lanes that can't be drawn have a sentence of their own.
  state.lane = null;
  redraw();
  assert.equal(says(), '');
});

test('a redraw keeps the cards, the focus and what did not change', () => {
  const { card, command, redraw, state, lane } = setup();
  const before = card('a').querySelectorAll('dd')[0].firstElementChild;
  command('b', 'delete').focus();
  const focused = document.activeElement;
  state.items.find(({ id }) => id === 'c').status = 'New';
  state.limit = 5;
  const [element, home] = [card('a'), lane('New')];
  redraw();
  assert.equal(card('a'), element);
  assert.equal(lane('New'), home);
  assert.equal(card('a').querySelectorAll('dd')[0].firstElementChild, before);
  assert.equal(document.activeElement, focused);
});

test('when the card with the focus goes, the focus goes to the next in its lane', () => {
  const { command, state, redraw, root } = setup();
  command('a', 'delete').focus();
  state.items = state.items.filter(({ id }) => id !== 'a');
  redraw();
  assert.equal(document.activeElement, command('b', 'delete'));
  state.items = state.items.filter(({ id }) => id !== 'b');
  redraw();
  assert.equal(document.activeElement, root.querySelector('.items-area'));
});

// Dragging a card.

const at = (clientX, clientY = 0, more = {}) => ({ pointerId: 1, pointerType: 'mouse', clientX, clientY, ...more });

// Lets the page say that `lane` is under the pointer. It lays nothing out itself.
const under = (lane) => {
  document.elementFromPoint = () => lane;
};

function frames() {
  const waiting = [];
  globalThis.requestAnimationFrame = (step) => waiting.push(step);
  globalThis.cancelAnimationFrame = () => {};
}

function pick(card, more) {
  frames();
  under(card.closest('.lane'));
  card.fire('pointerdown', at(0, 0, more));
  card.fire('pointermove', at(20, 0, more));
}

function dragTo(card, lane) {
  pick(card);
  under(lane);
  card.fire('pointermove', at(200));
  card.fire('pointerup', at(200));
  card.mouseUp();
}

test('a card is dragged to another lane, is not opened by that, and gets the focus there', () => {
  const { card, lane, names, state, body } = setup();
  pick(card('a').querySelector('.card-open'));
  assert.ok(card('a').classList.contains('dragging'));
  assert.ok(body.querySelector('.card-ghost'));
  under(lane('Done'));
  card('a').fire('pointermove', at(200));
  assert.ok(lane('Done').classList.contains('drop-target'));
  card('a').fire('pointerup', at(200));
  card('a').querySelector('.card-open').fire('click', { detail: 1 });
  assert.deepEqual(state.seen, [{ event: 'drop_card', row: 'a', lane: 'Done' }]);
  assert.deepEqual(names('Done'), ['Ann', 'Cas']);
  assert.equal(document.activeElement, card('a').querySelector('.card-open'));
  assert.equal(body.querySelector('.card-ghost'), null);
  assert.equal(body.querySelector('.drop-target'), null);
  assert.equal(card('a').classList.contains('dragging'), false);
  // The next click, and one by the keyboard, open it.
  card('a').querySelector('.card-open').fire('click', { detail: 0 });
  assert.equal(state.seen.at(-1).event, 'open_row');
});

test('a card that is let go in its own lane or outside the lanes stays, and is not opened', () => {
  const { card, lane, state } = setup();
  dragTo(card('a'), lane('New'));
  dragTo(card('a'), null);
  assert.deepEqual(state.seen, []);
});

test('a press that hardly moves is a click, and the small buttons start no drag', () => {
  const { card, command, state, body } = setup();
  frames();
  card('a').fire('pointerdown', at(0));
  card('a').fire('pointermove', at(3));
  card('a').fire('pointerup', at(3));
  card('a').mouseUp();
  assert.deepEqual(state.seen, [{ event: 'open_row', row: 'a' }]);
  command('a', 'edit').fire('pointerdown', at(0));
  command('a', 'edit').fire('pointermove', at(60));
  assert.equal(body.querySelector('.card-ghost'), null);
  card('a').fire('pointerdown', at(0, 0, { button: 2 }));
  card('a').fire('pointermove', at(60));
  assert.equal(body.querySelector('.card-ghost'), null);
});

test('Escape and a lost pointer put a dragged card back', () => {
  for (const end of [
    (card) => card.fire('keydown', { key: 'Escape' }).defaultPrevented,
    (card) => card.fire('pointercancel', at(200)),
    (card) => card.fire('lostpointercapture', at(200)),
  ]) {
    const { card, lane, state, body } = setup();
    pick(card('a'));
    under(lane('Done'));
    card('a').fire('pointermove', at(200));
    assert.ok(end(card('a')));
    assert.equal(body.querySelector('.card-ghost'), null);
    assert.equal(body.querySelector('.drop-target'), null);
    card('a').fire('pointerup', at(200));
    card('a').fire('click', { detail: 1 });
    assert.deepEqual(state.seen, []);
  }
});

test('a finger scrolls, and drags a card once it has rested on it', (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const touch = { pointerType: 'touch' };
  const { card, lane, state, body } = setup();
  frames();
  under(lane('New'));
  card('a').fire('pointerdown', at(0, 0, touch));
  // Moving at once is for the browser, which scrolls.
  assert.equal(card('a').fire('touchmove').defaultPrevented, false);
  card('a').fire('pointermove', at(0, 30, touch));
  t.mock.timers.tick(1000);
  assert.equal(body.querySelector('.card-ghost'), null);
  card('a').fire('pointercancel', at(0, 30, touch));

  card('a').fire('pointerdown', at(0, 0, touch));
  t.mock.timers.tick(1000);
  assert.ok(body.querySelector('.card-ghost'));
  assert.equal(card('a').fire('touchmove').defaultPrevented, true);
  assert.equal(card('a').fire('contextmenu').defaultPrevented, true);
  under(lane('Working'));
  card('a').fire('pointermove', at(90, 0, touch));
  card('a').fire('pointerup', at(90, 0, touch));
  assert.deepEqual(state.seen, [{ event: 'drop_card', row: 'a', lane: 'Working' }]);
});

test('a drag goes on while other cards are saved, and ends when its card goes', () => {
  const { card, lane, state, redraw, body } = setup();
  pick(card('a'));
  state.items.find(({ id }) => id === 'b').title = 'Bea';
  redraw();
  assert.ok(card('a').classList.contains('dragging'));
  under(lane('Done'));
  card('a').fire('pointermove', at(200));
  state.items = state.items.filter(({ id }) => id !== 'a');
  redraw();
  document.body.fire('pointermove', at(210));
  assert.equal(body.querySelector('.card-ghost'), null);
  document.body.fire('pointerup', at(210));
  assert.deepEqual(state.seen.filter(({ event }) => event === 'drop_card'), []);
});

test('near an edge the lanes scroll towards it, faster the nearer', () => {
  assert.equal(edgeScroll(300, 0, 600), 0);
  assert.equal(edgeScroll(0, 0, 600), -16);
  assert.equal(edgeScroll(-50, 0, 600), -16);
  assert.equal(edgeScroll(572, 0, 600), 8);
  assert.equal(edgeScroll(700, 0, 600), 16);
});

test('once the items are read again, the hidden Refresh gives the focus to the items', () => {
  const { problem, root, state, redraw } = setup();
  const refresh = problem.querySelector('button[data-command=refresh]');
  state.rows = 'failed';
  redraw();
  refresh.focus();
  state.rows = 'ready';
  redraw();
  assert.equal(refresh.hidden, true);
  assert.equal(document.activeElement, root.querySelector('.items-area'));
});

test('chips and lanes that could not be read say so in the same place, above them', () => {
  for (const mode of ['chips', 'kanban']) {
    const { problem, tableRoot, state, redraw } = setup(undefined, { mode });
    state.rows = 'failed';
    redraw();
    assert.equal(problem.querySelector('p').textContent, 'The items could not be read.');
    assert.equal(tableRoot.querySelector('.rows-message').textContent, '');
    problem.querySelector('button[data-command=refresh]').press();
    assert.deepEqual(state.seen.at(-1), { event: 'refresh' });
  }
});

// The chips.

test('a chip has its label, or the title without one, and its choice in words beside the colour', () => {
  const { root, chip, state, redraw } = setup([
    { id: 'a', title: 'Ann', status: 'New', due: '1 May' }, { id: 'b', title: 'Bob', status: null, due: null },
  ], { mode: 'chips' });
  assert.deepEqual(root.querySelectorAll('.item-chip').map((each) => each.getAttribute('aria-label')), ['Ann, New', 'Bob']);
  assert.ok(chip('a').textContent.includes('New'));
  assert.equal(chip('a').querySelector('.choice-mark').style.backgroundColor, '#3355aa');
  assert.equal(chip('b').querySelector('.choice-mark'), null);
  state.label = 'due';
  redraw();
  assert.equal(chip('a').getAttribute('aria-label'), '1 May, New');
  assert.equal(chip('b').getAttribute('aria-label'), 'Bob');
  // The choice that is the label already is not said twice.
  state.label = 'status';
  redraw();
  assert.equal(chip('a').getAttribute('aria-label'), 'New');
  assert.equal(chip('a').textContent, 'New');
});

test('pinned chips come first and say so, and a chip opens its item', () => {
  const { root, chip, state, send } = setup(undefined, { mode: 'chips' });
  const before = chip('c');
  send({ event: 'toggle_pin', row: 'c' });
  assert.equal(root.querySelector('.item-chip'), before);
  assert.equal(before.getAttribute('aria-label'), 'Cas, Done, pinned');
  before.press();
  assert.deepEqual(state.seen.at(-1), { event: 'open_row', row: 'c' });
});

// The panel, the focus and the marks.

test('the open item is marked, and the focus can come back to its card or chip', () => {
  for (const [mode, open] of [['kanban', '.card-open'], ['chips', '.item-chip']]) {
    const { root, cards, send } = setup(undefined, { mode });
    const button = root.querySelectorAll(open)[1];
    const item = () => root.querySelector('.open-row');
    send({ event: 'open_row', row: 'b' });
    assert.equal(item().dataset.row, 'b');
    assert.equal(button.getAttribute('aria-current'), 'true');
    send({ event: 'close_panel' });
    assert.equal(item(), null);
    assert.equal(button.getAttribute('aria-current'), null);
    assert.equal(cards.focusRow('b'), true);
    assert.equal(document.activeElement, button);
    assert.equal(cards.focusRow('nothing'), false);
    cards.highlight('b');
    assert.ok(root.querySelector('.just-changed'));
  }
});

test('an item that changes twice stays marked for as long as after one change', (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { root, cards } = setup(undefined, { mode: 'chips' });
  const marked = () => root.querySelectorAll('.just-changed').map((each) => each.dataset.row);
  cards.highlight('b');
  t.mock.timers.tick(1000);
  cards.highlight('b');
  cards.highlight('a');
  t.mock.timers.tick(1000);
  assert.deepEqual(marked().sort(), ['a', 'b']);
  t.mock.timers.tick(500);
  assert.deepEqual(marked(), []);
});

test('the items as a whole take the focus in the mode that is on', () => {
  const { cards, root, send } = setup();
  assert.equal(cards.focus('rows'), true);
  assert.equal(document.activeElement, root.querySelector('.items-area'));
  send({ event: 'set_mode', mode: 'table' });
  assert.equal(cards.focus('rows'), false);
  assert.equal(cards.focusRow('a'), false);
});

test('going from mode to mode draws each whole, and the focus goes along', () => {
  const { root, tableRoot, send, command, names, chip } = setup();
  command('a', 'edit').focus();
  send({ event: 'set_mode', mode: 'table' });
  assert.equal(root.querySelector('.items-area').hidden, true);
  assert.equal(document.activeElement, tableRoot.querySelector('.list-scroll'));
  send({ event: 'set_mode', mode: 'chips' });
  assert.equal(root.querySelectorAll('.item-chip').length, 4);
  assert.ok(root.querySelector('.lanes').closest('[hidden]'));
  chip('a').focus();
  send({ event: 'set_mode', mode: 'kanban' });
  assert.deepEqual(names('New'), ['Ann', 'Bob']);
  assert.equal(root.querySelectorAll('.item-chip').length, 0);
  assert.equal(document.activeElement, command('a', 'open'));
});

// The bar with a button for each column.

test('the bar shows what is sorted and filtered, and changes both', () => {
  for (const mode of ['kanban', 'chips']) {
    const { state, redraw, bar, entries, choose, hooked, root } = setup(undefined, { mode });
    assert.deepEqual(root.querySelectorAll('.column-button').map((each) => each.textContent), ['Title', 'Status', 'Due', 'Owner', 'Place']);
    const button = bar('Status');
    button.press();
    assert.deepEqual(entries(), ['Sort descending', 'Filter…']);
    choose('Sort descending');
    assert.deepEqual(state.seen, [{ event: 'cycle_sort', column: 'status' }]);
    assert.equal(document.activeElement, button);

    state.columns = [head(TITLE), head(STATUS, { sort: { descending: true, priority: 2 }, filtered: true }), head(OWNER, { sortable: false })];
    redraw();
    assert.equal(bar('Status'), button);
    assert.equal(button.getAttribute('aria-label'), 'Status, sorted descending, priority 2, filtered');
    assert.equal(button.querySelector('.sort-priority').textContent, '2');
    button.press();
    assert.deepEqual(entries(), ['Sort ascending', 'Filter…']);
    choose('Filter…');
    assert.deepEqual(hooked, [['filter', 'status', button]]);

    state.columns[1].sort.descending = false;
    redraw();
    button.press();
    assert.deepEqual(entries(), ['Stop sorting', 'Filter…']);
    bar('Owner').press();
    assert.deepEqual(entries(), ['Filter…']);
  }
});

test('the bar belongs to the chips and the lanes only', () => {
  const { root, send } = setup();
  assert.equal(root.querySelector('.column-bar').hidden, false);
  send({ event: 'set_mode', mode: 'table' });
  assert.equal(root.querySelector('.column-bar').hidden, true);
});

// A mode that can't be drawn.

test('lanes that can’t be drawn say why, and lead to the editor or the table', () => {
  const { root, state, redraw, hooked, tableRoot, cards } = setup();
  state.lane = null;
  redraw();
  const note = root.querySelector('.mode-note');
  assert.equal(note.hidden, false);
  assert.equal(root.querySelector('.items-area').hidden, true);
  assert.equal(root.querySelector('.column-bar').hidden, true);
  assert.equal(note.querySelector('p').textContent, 'The field these lanes came from can’t be shown. Choose another one in the view editor.');
  const [edit, asTable] = note.querySelectorAll('button');
  cards.focus('rows');
  assert.equal(document.activeElement, edit);
  edit.press();
  assert.deepEqual(hooked, [['edit', edit]]);
  asTable.press();
  assert.deepEqual(state.seen.at(-1), { event: 'set_mode', mode: 'table' });
  assert.equal(note.hidden, true);
  assert.equal(document.activeElement, tableRoot.querySelector('.list-scroll'));
});

test('a list without a field for the mode says so', () => {
  const { root, state, redraw } = setup(undefined, { fields: [TITLE, DUE] });
  state.lane = null;
  redraw();
  assert.equal(root.querySelector('.mode-note').querySelector('p').textContent, 'This list has no choice field to make lanes from.');
  state.mode = 'chips';
  state.label = null;
  redraw();
  assert.equal(root.querySelector('.mode-note').querySelector('p').textContent, 'This list has no field to show on chips.');
});
