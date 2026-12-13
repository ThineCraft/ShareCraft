import test from 'node:test';
import assert from 'node:assert/strict';
import { h } from './common.js';
import { create, shouldWarn } from './flex-views.js';
import { standInPage } from './page-stand-in.test.mjs';
import { createPort } from './table-port.js';

const choices = (...values) => ({ kind: 'choice', multiple: false, choices: values.map((value) => ({ value, colour: null })) });
const FIELDS = [
  ['title', 'Title', { kind: 'text' }],
  ['status', 'Status', choices('New', 'Open', 'Done')],
  ['owner', 'Owner', { kind: 'person' }],
  ['due', 'Due', { kind: 'date' }],
].map(([id, name, kind]) => ({ id, name, kind }));
const STAGE = { id: 'stage', name: 'Stage', kind: choices('Early', 'Late') };
const TAGS = { id: 'tags', name: 'Tags', kind: { ...choices('Red'), multiple: true } };
const NAME_TAKEN = 'You already have a view with that name.';
const settle = () => new Promise((resolve) => setImmediate(resolve));

const entry = (id, name, more = {}) => ({ id, name, changed: false, default: false, open: false, ...more });
const columns = (...ids) => ids.map((column) => ({ column, width: null }));
const ORDERS = { id: 'orders', name: 'Open orders', parent: null, columns: columns('title', 'status'), filters: [], sort: [] };
const COPY = { ...ORDERS, id: 'copy', name: 'Open orders (mine)', parent: 'orders', auto: true };
const MINE = { ...ORDERS, id: 'mine', name: 'My list' };

// The view bar on a real port. `client(event, views)` does what Rust does: it may change `views` and
// returns the effects. What is sent waits in `requests` until the test answers it. `rows` is the screen's
// part about the items, and `fields` are the list's.
function setup(change = {}, client = () => [], { rows = { chips: null, lanes: null }, fields = FIELDS } = {}) {
  const { body } = standInPage();
  const root = h('div');
  const elsewhere = h('button', {}, 'Elsewhere');
  body.append(root, elsewhere);
  const views = {
    state: 'ready',
    current: ORDERS,
    title: 'Open orders',
    changed: false,
    menu: {
      shared: [entry(null, 'All items'), entry('orders', 'Open orders', { open: true, default: true })],
      own: [entry('mine', 'My list')],
    },
    note: null,
    dropped: 0,
    save: 'saved',
    cannot_finish: false,
    commands: ['new_view'],
    ...change,
  };
  const seen = [];
  const said = [];
  const requests = [];
  const timers = [];
  // The port's save timer, while it runs.
  const saves = [];
  const bar = create({
    root,
    send: (event) => port.send(event),
    attempt: (event, judge) => port.attempt(event, judge),
    fields,
    hooks: { say: (text) => said.push(text) },
    setTimer: (run, ms) => timers.push({ run, ms }),
    clearTimer: (id) => {
      timers[id - 1] = null;
    },
  });
  const port = createPort({
    client: {
      handle(text) {
        const { new_id: _, ...event } = JSON.parse(text);
        seen.push(event);
        const effects = client(event, views) ?? [];
        return JSON.stringify({ screen: { views, rows }, effects });
      },
    },
    source: { send: (request) => new Promise((resolve) => requests.push({ request, resolve })) },
    draw: (screen) => bar.draw(screen),
    cell: { state: () => null, leave: () => null },
    hooks: { say: (text) => said.push(text), ask: bar.ask },
    newId: () => 'fresh',
    setTimer: (run) => saves.push(run),
    clearTimer: () => saves.pop(),
  });
  bar.draw({ views, rows });
  const all = (selector) => root.querySelectorAll(selector);
  const dialogs = () => body.querySelectorAll('dialog');
  const button = (text, within = body) => within.querySelectorAll('button').find((each) => each.textContent === text);
  return {
    body, root, bar, views, seen, said, requests, timers, elsewhere, dialogs, button, send: port.send,
    picker: all('.view-picker')[0],
    menu: all('.menu')[0],
    edit: button('Edit view'),
    retry: button('Retry'),
    entries: () => all('[role=menuitemradio],[role=menuitem]').filter((each) => !each.closest('[hidden]')).map((each) => each.textContent),
    item: (text) => all('[role=menuitemradio],[role=menuitem]').find((each) => each.textContent === text),
    saved: () => all('.view-save-text')[0].textContent,
    live: () => all('.view-live')[0].textContent,
    dialog: () => dialogs().at(-1),
    reasons: () => dialogs().at(-1).querySelectorAll('.dialog-reason').map((line) => line.textContent).filter(Boolean),
    redraw(more) {
      Object.assign(views, more);
      bar.draw({ views, rows });
    },
    saveTimer: () => saves.pop()(),
    runTimers() {
      for (const timer of timers.splice(0)) timer?.run();
    },
    async press(text) {
      button(text, dialogs().at(-1)).press();
      await settle();
    },
    async answer(status, body_ = {}) {
      requests.shift().resolve({ status, body: body_ });
      await settle();
    },
  };
}

// The effect that sends the view `view`, as a save of it does.
const sending = (view, number = 1, request = 'save_own_view') => ({ effect: 'send', number, request: { request, id: view.id, view }, keepalive: false });
const saying = (text) => ({ effect: 'say', text });

test('leaving warns of unsaved panel changes, a failed save and a save that cannot finish, and of nothing else', () => {
  const screen = (views = {}, panel = null) => ({ views: { save: 'saved', cannot_finish: false, ...views }, panel });
  assert.equal(shouldWarn(screen({}, { dirty: true })), true);
  assert.equal(shouldWarn(screen({ save: 'failed' })), true);
  assert.equal(shouldWarn(screen({ save: 'waiting', cannot_finish: true })), true);
  assert.equal(shouldWarn(screen({ save: 'waiting' })), false);
  assert.equal(shouldWarn(screen({}, { dirty: false })), false);
  assert.equal(shouldWarn(screen()), false);
  assert.equal(shouldWarn(null), false);
  // What the page itself knows of: a cell's typed text, or an item on its way.
  assert.equal(shouldWarn(screen(), true), true);
});

test('the bar names the open view, marked when the person changed it', () => {
  const { picker, redraw } = setup();
  assert.equal(picker.getAttribute('aria-label'), 'View: Open orders');
  assert.ok(picker.textContent.startsWith('Open orders'));
  redraw({ changed: true, current: COPY });
  assert.equal(picker.getAttribute('aria-label'), 'View: Open orders, changed');
  assert.ok(picker.textContent.startsWith('Open orders *'));
});

test('until the views are there nothing can be opened, and a failure offers to try again', () => {
  const { picker, edit, redraw, saved, retry, seen } = setup({ state: 'loading', title: '', commands: [], menu: { shared: [], own: [] } });
  assert.equal(picker.disabled, true);
  assert.equal(edit.disabled, true);
  redraw({ state: 'failed' });
  assert.equal(saved(), 'The views could not be loaded.');
  retry.press();
  assert.deepEqual(seen, [{ event: 'retry_save' }]);
  redraw({ state: 'ready', title: 'Open orders' });
  assert.equal(picker.disabled, false);
  assert.equal(edit.disabled, false);
});

test('the menu has the shared views, the person’s own, and what they may do with the open one', () => {
  const { picker, entries, item } = setup({
    menu: {
      shared: [entry(null, 'All items', { changed: true }), entry('orders', 'Open orders', { open: true, default: true })],
      own: [entry('mine', 'My list')],
    },
    commands: ['new_view', 'rename', 'reset_view', 'publish', 'save_as_shared', 'make_default', 'delete_view'],
  });
  picker.press();
  assert.deepEqual(entries(), [
    'All items *, changed', 'Open orders (default)', 'My list',
    'New view…', 'Reset to the shared view', 'Update for everyone…', 'Save as a shared view…', 'Make default', 'Delete view…',
  ]);
  assert.equal(item('Open orders (default)').getAttribute('aria-checked'), 'true');
  assert.equal(item('My list').getAttribute('aria-checked'), 'false');
});

test('without views or rights of their own, a person is offered neither', () => {
  const { picker, entries } = setup({ menu: { shared: [entry(null, 'All items', { open: true })], own: [] } });
  picker.press();
  assert.deepEqual(entries(), ['All items', 'New view…']);
});

test('a view is opened from the menu by keyboard, and the focus returns to the button', () => {
  const { picker, menu, seen } = setup();
  picker.focus();
  picker.fire('keydown', { key: 'ArrowDown' });
  assert.equal(document.activeElement.textContent, 'All items');
  document.activeElement.fire('keydown', { key: 'm' });
  assert.equal(document.activeElement.textContent, 'My list');
  document.activeElement.fire('click');
  assert.deepEqual(seen, [{ event: 'open_view', id: 'mine' }]);
  assert.equal(menu.hidden, true);
  assert.equal(document.activeElement, picker);
});

test('the open view is not opened again, and All items is opened by no identifier', () => {
  const { picker, item, seen, menu } = setup();
  picker.press();
  item('Open orders (default)').press();
  assert.equal(menu.hidden, true);
  assert.deepEqual(seen, []);
  picker.press();
  item('All items').press();
  assert.deepEqual(seen, [{ event: 'open_view', id: null }]);
});

test('a redraw keeps the open menu and its focus, also when the entry with the focus is gone', () => {
  const { picker, menu, item, redraw, views } = setup();
  picker.press();
  item('My list').focus();
  redraw({ save: 'saving' });
  assert.equal(document.activeElement, item('My list'));
  redraw({ menu: { ...views.menu, own: [] } });
  assert.equal(menu.hidden, false);
  assert.equal(document.activeElement.textContent, 'All items');
});

test('a redraw leaves the parts of an unchanged entry alone, so a click on them is not lost', () => {
  const { picker, item, redraw, views } = setup();
  picker.press();
  const parts = item('My list').children;
  redraw({ save: 'saving', menu: structuredClone(views.menu) });
  assert.equal(item('My list').children.every((part, index) => part === parts[index]), true);
  redraw({ menu: { ...views.menu, own: [entry('mine', 'My list', { default: true })] } });
  assert.ok(item('My list (default)'));
});

test('resetting and making default are sent at once', () => {
  const { picker, item, seen } = setup({ commands: ['new_view', 'reset_view', 'make_default'] });
  for (const text of ['Reset to the shared view', 'Make default']) {
    picker.press();
    item(text).press();
  }
  assert.deepEqual(seen.map(({ event }) => event), ['reset_view', 'make_default']);
});

test('a name from a person is put in as text', () => {
  const { picker, item } = setup({ title: '<b>x</b>', menu: { shared: [entry('orders', '<b>x</b>', { open: true })], own: [] } });
  assert.ok(picker.textContent.startsWith('<b>x</b>'));
  assert.equal(item('<b>x</b>').querySelector('b'), null);
});

// The save state.

test('the save state is shown in words, with Retry only after a failure', () => {
  const { saved, retry, redraw, seen } = setup();
  const shown = [];
  for (const save of ['waiting', 'saving', 'saved', 'failed']) {
    redraw({ save });
    shown.push([saved(), retry.classList.contains('unseen')]);
  }
  assert.deepEqual(shown, [['Saving…', true], ['Saving…', true], ['Saved', true], ['Not saved', false]]);
  retry.press();
  assert.deepEqual(seen, [{ event: 'retry_save' }]);
});

test('Retry keeps its place while unseen, and gives its focus to the state beside it', () => {
  const { retry, redraw } = setup({ save: 'failed' });
  retry.focus();
  redraw({ save: 'saving' });
  assert.equal(retry.hidden, false);
  assert.equal(document.activeElement, retry.closest('.view-save'));
});

test('a failure is read aloud at once, a success once the changes have stopped, and the start not at all', () => {
  const { live, redraw, runTimers, timers } = setup();
  runTimers();
  assert.equal(live(), '');
  for (const save of ['waiting', 'saving', 'saved']) redraw({ save });
  assert.equal(live(), '');
  redraw({ save: 'waiting' });
  runTimers();
  assert.equal(live(), '');
  redraw({ save: 'saved' });
  redraw({ save: 'saved' });
  assert.equal(timers.filter(Boolean).length, 1);
  runTimers();
  assert.equal(live(), 'Saved');
  redraw({ save: 'failed' });
  assert.equal(live(), 'Not saved');
  redraw({ save: 'saving' });
  assert.equal(live(), '');
});

// The note.

test('a note says what changed, with the two ways on, and gives the focus back to the bar', () => {
  const { root, button, redraw, seen, picker } = setup({ current: COPY, changed: true });
  const note = root.querySelector('.view-note');
  assert.equal(note.textContent, '');
  redraw({ note: 'shared_changed' });
  assert.ok(note.textContent.startsWith('The shared view has changed.'));
  button('Use the new one').press();
  redraw({ note: 'fields_changed' });
  assert.ok(note.textContent.startsWith('This list’s fields have changed.'));
  button('Keep mine').press();
  assert.deepEqual(seen.map(({ event }) => event), ['reset_view', 'keep_mine']);
  redraw({ note: null });
  assert.equal(note.textContent, '');
  assert.equal(document.activeElement, picker);
});

// A new view, publishing and sharing.

const newView = (event) => (event.event === 'new_view' && event.name ? [sending({ id: 'new', name: event.name })] : []);

test('a view with settings that no longer fit the list says how many, until there are none', () => {
  const { root, redraw } = setup();
  const lost = () => root.querySelector('.view-lost').textContent;
  assert.equal(lost(), '');
  redraw({ dropped: 1 });
  assert.equal(lost(), '1 filter or other setting of this view no longer applies.');
  redraw({ dropped: 3 });
  const shown = root.querySelector('.view-lost').children[0];
  assert.equal(lost(), '3 filters or other settings of this view no longer apply.');
  redraw({});
  assert.equal(root.querySelector('.view-lost').children[0], shown, 'a redraw does not say it again');
  redraw({ dropped: 0 });
  assert.equal(lost(), '');
});

test('a new view is named first, and its editor opens once it is there', async () => {
  const { picker, item, dialog, dialogs, press, answer, seen, views } = setup({}, (event, now) => {
    if (event.event === 'answered') Object.assign(now, { current: { ...ORDERS, id: 'new', name: 'Late' }, title: 'Late', commands: ['new_view', 'rename'] });
    return newView(event);
  });
  picker.press();
  item('New view…').press();
  const input = dialog().querySelector('input');
  assert.equal(input.value, '');
  assert.equal(document.activeElement, input);
  input.value = 'Late';
  input.fire('keydown', { key: 'Enter' });
  input.fire('keydown', { key: 'Enter', repeat: true });
  input.fire('keydown', { key: 'Enter' });
  await settle();
  assert.deepEqual(seen, [{ event: 'new_view', name: 'Late' }]);
  assert.equal(dialogs().length, 1);
  await answer(200);
  assert.equal(views.title, 'Late');
  assert.equal(dialogs().length, 1);
  assert.equal(dialog().getAttribute('aria-label'), 'Edit view');
  await press('Cancel');
  assert.equal(dialogs().length, 0);
});

test('a name Rust refuses, and one the server refuses, leave the dialog as it was with the reason under the name', async () => {
  const { picker, item, dialog, press, answer, reasons, said } = setup({}, (event) => {
    if (event.event === 'new_view' && event.name === '') return [saying('Enter a name.')];
    if (event.event === 'answered') return [saying(NAME_TAKEN)];
    return newView(event);
  });
  picker.press();
  item('New view…').press();
  const input = dialog().querySelector('input');
  await press('Create');
  assert.deepEqual(reasons(), ['Enter a name.']);
  input.value = 'Taken';
  input.fire('input');
  assert.deepEqual(reasons(), []);
  await press('Create');
  await answer(409, { error: 'name_taken' });
  assert.deepEqual(reasons(), [NAME_TAKEN]);
  assert.equal(input.value, 'Taken');
  assert.equal(document.activeElement, input);
  assert.deepEqual(said, []);
});

test('a new view whose answer never came is open and not saved, so the dialog closes and the reason is said', async () => {
  const { picker, item, dialog, dialogs, press, answer, said } = setup({}, (event, now) => {
    if (event.event !== 'answered') return newView(event);
    Object.assign(now, { current: { ...MINE, id: 'new' }, save: 'failed' });
    return [saying('The server could not be reached.')];
  });
  picker.press();
  item('New view…').press();
  dialog().querySelector('input').value = 'Late';
  await press('Create');
  await answer(0);
  assert.equal(dialogs().length, 0);
  assert.deepEqual(said, ['The server could not be reached.']);
});

test('a dialog closed while it waits says afterwards what went wrong, and opens no editor', async () => {
  const { picker, item, dialog, dialogs, press, answer, said } = setup({}, (event) => (
    event.event === 'answered' ? [saying(NAME_TAKEN)] : newView(event)));
  picker.press();
  item('New view…').press();
  dialog().querySelector('input').value = 'Taken';
  await press('Create');
  await press('Cancel');
  assert.equal(dialogs().length, 0);
  await answer(409);
  assert.deepEqual(said, [NAME_TAKEN]);
  assert.equal(dialogs().length, 0);
});

const PUBLISHING = { current: COPY, changed: true, commands: ['new_view', 'publish', 'save_as_shared'] };
const publishing = (event) => {
  if (!event.event.startsWith('publish')) return [];
  return [sending({ ...ORDERS, name: event.name }, event.event === 'publish' ? 1 : 2, 'save_shared_view')];
};

test('publishing starts from the shared view’s name, which can be changed', async () => {
  const { picker, item, dialog, dialogs, press, answer, seen } = setup(PUBLISHING, publishing);
  picker.press();
  item('Update for everyone…').press();
  const input = dialog().querySelector('input');
  assert.equal(input.value, 'Open orders');
  input.value = 'Orders';
  await press('Update for everyone');
  await answer(200);
  assert.equal(dialogs().length, 0);
  assert.equal(document.activeElement, picker);
  assert.deepEqual(seen[0], { event: 'publish', name: 'Orders' });
});

test('publishing over a view that changed asks, starting on Cancel, and goes on with the same name', async () => {
  for (const agree of [true, false]) {
    const { picker, item, dialog, dialogs, press, answer, seen, reasons, requests } = setup(PUBLISHING, (event) => (
      event.event === 'answered' && event.status === 409 ? [{ effect: 'ask', question: 'publish_over' }] : publishing(event)));
    picker.press();
    item('Update for everyone…').press();
    const input = dialog().querySelector('input');
    input.value = 'Orders';
    await press('Update for everyone');
    await answer(409);
    assert.equal(dialogs().length, 2);
    assert.ok(dialog().textContent.includes('Open orders'));
    assert.equal(document.activeElement.textContent, 'Cancel');
    await press(agree ? 'Replace it' : 'Cancel');
    const sent = seen.filter(({ event }) => event !== 'answered');
    if (agree) {
      assert.deepEqual(sent.at(-1), { event: 'publish_anyway', name: 'Orders' });
      await answer(200);
      assert.equal(dialogs().length, 0);
    } else {
      assert.equal(sent.length, 1);
      assert.equal(requests.length, 0);
      assert.equal(dialogs().length, 1);
      assert.equal(input.value, 'Orders');
      assert.deepEqual(reasons(), []);
    }
  }
});

// Publishes as `name` over a shared view that someone else renamed to "Late orders 2026".
async function publishOverRenamed(name) {
  const page = setup(PUBLISHING, (event, now) => {
    if (event.event !== 'answered' || event.status !== 409) return publishing(event);
    now.title = 'Late orders 2026';
    return [{ effect: 'ask', question: 'publish_over' }];
  });
  page.picker.press();
  page.item('Update for everyone…').press();
  const input = page.dialog().querySelector('input');
  if (name) input.value = name;
  await page.press('Update for everyone');
  await page.answer(409);
  return { ...page, input, question: page.dialog().textContent };
}

test('publishing over a view that was renamed keeps the new name, unless the person typed one', async () => {
  const { question, input, press, seen } = await publishOverRenamed(null);
  assert.ok(question.includes('“Late orders 2026”'));
  assert.ok(!question.includes('“Open orders”'));
  assert.equal(input.value, 'Late orders 2026');
  await press('Replace it');
  assert.deepEqual(seen.at(-1), { event: 'publish_anyway', name: 'Late orders 2026' });
});

test('with a name of their own, the person is told the view’s new name and what it will be called', async () => {
  const { question, input, press, seen } = await publishOverRenamed('Orders');
  assert.ok(question.includes('“Late orders 2026”'));
  assert.ok(question.includes('called “Orders”'));
  assert.equal(input.value, 'Orders');
  await press('Replace it');
  assert.deepEqual(seen.at(-1), { event: 'publish_anyway', name: 'Orders' });
});

test('after Cancel, the new name counts as the one the dialog started from', async () => {
  const { press, seen, answer, dialog } = await publishOverRenamed(null);
  await press('Cancel');
  await press('Update for everyone');
  assert.deepEqual(seen.at(-1), { event: 'publish', name: 'Late orders 2026' });
  await answer(409);
  assert.ok(!dialog().textContent.includes('called'));
});

test('while a name waits for its answer it can’t be changed, the focus stays in the dialog, and Cancel works', async () => {
  const { picker, item, dialog, dialogs, press, answer } = setup({}, (event) => (
    event.event === 'answered' ? [saying(NAME_TAKEN)] : newView(event)));
  picker.press();
  item('New view…').press();
  const input = dialog().querySelector('input');
  input.value = 'Taken';
  input.fire('keydown', { key: 'Enter' });
  assert.ok(input.closest('[inert]'));
  assert.equal(document.activeElement.textContent, 'Create');
  await answer(409);
  assert.equal(input.closest('[inert]'), null);
  assert.equal(document.activeElement, input);
  await press('Create');
  await press('Cancel');
  assert.equal(dialogs().length, 0);
});

test('a view is shared under its own name, and one that has another’s name starts empty', async () => {
  const share = (event) => (event.event === 'save_as_shared' ? [sending({ ...MINE, id: 'new' }, 1, 'save_shared_view')] : []);
  for (const [current, title, start] of [[MINE, 'My list', 'My list'], [COPY, 'Open orders', '']]) {
    const menu = { shared: [entry('orders', 'Open orders', { open: current === COPY })], own: [entry('mine', 'My list', { open: current === MINE })] };
    const { picker, item, dialog, dialogs, press, answer, seen } = setup({ ...PUBLISHING, current, title, menu }, share);
    picker.press();
    item('Save as a shared view…').press();
    assert.equal(dialog().querySelector('input').value, start);
    dialog().querySelector('input').value = 'All of us';
    await press('Share');
    await answer(200);
    assert.deepEqual(seen[0], { event: 'save_as_shared', name: 'All of us' });
    assert.equal(dialogs().length, 0);
  }
});

test('a dialog does not act on another view than it was opened for', async () => {
  const { picker, item, dialog, press, redraw, reasons, seen } = setup(PUBLISHING, publishing);
  picker.press();
  item('Update for everyone…').press();
  redraw({ current: MINE, title: 'My list' });
  await press('Update for everyone');
  assert.deepEqual(seen, []);
  assert.equal(reasons().length, 1);
  assert.equal(dialog().querySelector('input').value, 'Open orders');
});

// Deleting.

const deleting = (event) => (event.event === 'delete_view' ? [{ effect: 'ask', question: 'delete_view' }] : []);

test('deleting asks first, names the view and starts on Cancel', async () => {
  const { picker, item, dialog, press, seen } = setup({ current: MINE, title: 'My list', commands: ['new_view', 'rename', 'delete_view'] }, deleting);
  picker.press();
  item('Delete view…').press();
  await settle();
  assert.ok(dialog().textContent.includes('“My list”'));
  assert.equal(document.activeElement.textContent, 'Cancel');
  await press('Cancel');
  assert.deepEqual(seen, [{ event: 'delete_view' }]);
  assert.equal(document.activeElement, picker);
  picker.press();
  item('Delete view…').press();
  await settle();
  await press('Delete view');
  assert.deepEqual(seen.at(-1), { event: 'confirmed', question: 'delete_view' });
});

test('deleting a shared view says that it goes for everyone', async () => {
  const { bar, dialog, press } = setup();
  const asked = bar.ask('delete_view');
  assert.ok(dialog().textContent.includes('everyone'));
  await press('Cancel');
  assert.equal(await asked, false);
});

// The editor.

// Opens the editor and gives its parts.
function editor(change, client, more) {
  const page = setup(change, client, more);
  page.edit.press();
  const rows = () => page.dialog().querySelectorAll('.view-column');
  const row = (name) => rows().find((each) => each.textContent === name);
  return {
    ...page,
    listed: () => rows().map((each) => `${each.querySelector('input').checked ? '+' : '-'}${each.textContent}`),
    tick(name, on) {
      const box = row(name).querySelector('input');
      box.checked = on;
      box.fire('change');
    },
    grip: (name) => row(name).querySelector('.drag-handle'),
    nameBox: () => page.dialog().querySelector('input'),
    changes: () => page.seen.filter(({ event }) => event !== 'answered'),
  };
}
const OWN = { current: MINE, title: 'My list', commands: ['new_view', 'rename', 'delete_view'] };

test('the editor lists the shown columns in order and then the others', () => {
  const { listed } = editor({ current: { ...ORDERS, columns: columns('owner', 'hidden', 'title') } });
  assert.deepEqual(listed(), ['+Owner', '+Title', '-Status', '-Due']);
});

test('Save hands over the ticked columns in their order, and Cancel nothing', async () => {
  const { tick, grip, listed, press, changes, dialogs, edit } = editor();
  tick('Owner', true);
  tick('Title', false);
  // A row keeps its place when its tick changes.
  assert.deepEqual(listed(), ['-Title', '+Status', '+Owner', '-Due']);
  grip('Owner').focus();
  grip('Owner').fire('keydown', { key: 'Home' });
  assert.deepEqual(listed(), ['+Owner', '-Title', '+Status', '-Due']);
  assert.equal(document.activeElement, grip('Owner'));
  assert.deepEqual(changes(), []);
  await press('Save');
  assert.deepEqual(changes(), [{ event: 'edit_view', name: null, columns: ['owner', 'status'], chips: null, kanban: null }]);
  assert.equal(dialogs().length, 0);
  assert.equal(document.activeElement, edit);

  const other = editor();
  other.tick('Title', false);
  await other.press('Cancel');
  assert.deepEqual(other.changes(), []);
  assert.equal(other.dialogs().length, 0);
});

test('a moved column is announced within the dialog', () => {
  const { grip, dialog } = editor();
  grip('Title').fire('keydown', { key: 'ArrowDown' });
  assert.equal(dialog().querySelector('.visually-hidden[role=status]').textContent, 'Title, position 2 of 4');
});

test('only a view the person may rename has its name in a box', () => {
  assert.equal(editor(OWN).nameBox().value, 'My list');
  const shared = editor();
  assert.equal(shared.nameBox().getAttribute('type'), 'checkbox');
  assert.ok(shared.dialog().textContent.includes('Open orders'));
});

// Saves the person's own view as Rust does: a change waits for the timer, but after a failure for
// `retry_save`. A name that is taken goes back, and what else changed is sent again.
function saving() {
  let number = 0;
  let stored = MINE;
  const send = (now) => {
    now.save = 'saving';
    number += 1;
    return [sending(now.current, number)];
  };
  return (event, now) => {
    switch (event.event) {
      case 'edit_view': {
        const before = JSON.stringify(now.current);
        now.current = { ...now.current, name: event.name, columns: columns(...event.columns) };
        if (now.save === 'failed' || JSON.stringify(now.current) === before) return [];
        now.save = 'waiting';
        return [{ effect: 'start_save_timer', ms: 800 }];
      }
      case 'save_timer':
      case 'leaving': {
        const stop = event.event === 'leaving' ? [{ effect: 'stop_save_timer' }] : [];
        if (JSON.stringify(now.current) !== JSON.stringify(stored)) return [...stop, ...send(now)];
        now.save = 'saved';
        return stop;
      }
      case 'retry_save':
        return now.save === 'failed' ? send(now) : [];
      case 'answered':
        if (event.status === 409) {
          now.current = { ...now.current, name: stored.name };
          now.save = 'saved';
          const others = JSON.stringify(now.current) !== JSON.stringify(stored);
          return [saying(NAME_TAKEN), ...(others ? send(now) : [])];
        }
        now.save = event.status === 200 ? 'saved' : 'failed';
        if (event.status === 200) stored = now.current;
        return [];
      default:
        return [];
    }
  };
}

test('a new name that is taken leaves the editor open with the reason, and the draft as it was', async () => {
  const { nameBox, tick, listed, press, answer, reasons, changes, dialogs, said, saveTimer } = editor(OWN, saving());
  nameBox().value = 'Taken';
  tick('Due', true);
  await press('Save');
  saveTimer();
  await answer(409);
  // The other changes are on their way. Only once they are stored is it said.
  assert.deepEqual(reasons(), []);
  await answer(200);
  assert.deepEqual(reasons(), [`${NAME_TAKEN} Your other changes were saved.`]);
  assert.equal(document.activeElement, nameBox());
  assert.equal(nameBox().value, 'Taken');
  assert.deepEqual(listed(), ['+Title', '+Status', '-Owner', '+Due']);
  assert.deepEqual(said, []);
  // The columns were saved with the first try, which is no change by someone else.
  nameBox().value = 'Free';
  await press('Save');
  saveTimer();
  await answer(200);
  assert.equal(changes().filter(({ event }) => event === 'edit_view').length, 2);
  assert.equal(dialogs().length, 0);
});

test('that other changes were saved is said only when there were any, and they were', async () => {
  for (const [others, answers] of [[false, [409]], [true, [409, 500]]]) {
    const { nameBox, tick, press, answer, reasons, saveTimer } = editor(OWN, saving());
    nameBox().value = 'Taken';
    if (others) tick('Due', true);
    await press('Save');
    saveTimer();
    for (const status of answers) await answer(status);
    assert.deepEqual(reasons(), [NAME_TAKEN]);
  }
});

test('after a failed save, Save in the editor tries again and waits for the real outcome', async () => {
  const { nameBox, press, answer, reasons, dialogs, changes, button, dialog, saveTimer } = editor({ ...OWN, save: 'failed' }, saving());
  nameBox().value = 'Better';
  await press('Save');
  assert.deepEqual(changes().map(({ event }) => event), ['edit_view', 'retry_save']);
  assert.equal(button('Save', dialog()).getAttribute('aria-disabled'), 'true');
  await answer(500);
  assert.equal(dialogs().length, 1);
  assert.deepEqual(reasons(), ['This view could not be saved. Try again.']);
  assert.equal(button('Save', dialog()).getAttribute('aria-disabled'), null);
  // The name is already the open view's, but not the server's.
  await press('Save');
  await answer(409);
  assert.deepEqual(reasons(), [NAME_TAKEN]);
  nameBox().value = 'Best';
  await press('Save');
  saveTimer();
  await answer(200);
  assert.equal(dialogs().length, 0);
});

test('a failed save is tried again also when the editor renames nothing', async () => {
  const { tick, press, answer, reasons, dialogs } = editor({ ...OWN, save: 'failed' }, saving());
  tick('Due', true);
  await press('Save');
  await answer(500);
  assert.deepEqual(reasons(), ['This view could not be saved. Try again.']);
  await press('Save');
  await answer(200);
  assert.equal(dialogs().length, 0);
});

test('a save that was out when the name changed, and fails, is told in the editor too', async () => {
  const { nameBox, press, reasons, send } = editor(OWN, (event, now) => {
    if (event.event === 'edit_view') now.current = { ...now.current, name: event.name };
    if (event.event === 'edit_view') now.save = 'saving';
    if (event.event === 'answered') now.save = 'failed';
    return [];
  });
  nameBox().value = 'Better';
  await press('Save');
  assert.deepEqual(reasons(), []);
  send({ event: 'answered', number: 9, status: 500, body: null });
  await settle();
  assert.deepEqual(reasons(), ['This view could not be saved. Try again.']);
});

test('a view that is gone is made again under a new identifier, and the editor waits for that', async () => {
  const { nameBox, press, answer, reasons, said, saveTimer } = editor(OWN, (event, now) => {
    if (event.event === 'edit_view') {
      now.current = { ...now.current, name: event.name };
      return [{ effect: 'start_save_timer', ms: 800 }];
    }
    if (event.event === 'save_timer') return [sending(now.current, 1)];
    if (event.event === 'answered' && event.status === 404) {
      now.current = { ...now.current, id: 'again' };
      return [sending(now.current, 2)];
    }
    return event.event === 'answered' ? [saying('Too many settings.')] : [];
  });
  nameBox().value = 'Better';
  await press('Save');
  saveTimer();
  await answer(404);
  assert.deepEqual(reasons(), []);
  await answer(413);
  assert.deepEqual(reasons(), ['Too many settings.']);
  assert.deepEqual(said, []);
});

test('a name changed back before it was sent leaves nothing to wait for', async () => {
  for (const end of ['save_timer', 'leaving']) {
    const { nameBox, press, edit, dialogs, requests, saveTimer, send } = editor(OWN, saving());
    nameBox().value = 'Better';
    await press('Save');
    await press('Cancel');
    edit.press();
    nameBox().value = 'My list';
    await press('Save');
    assert.equal(dialogs().length, 1);
    if (end === 'leaving') send({ event: 'leaving' });
    else saveTimer();
    await settle();
    assert.equal(requests.length, 0);
    assert.equal(dialogs().length, 0, end);
  }
});

test('a copy that was never stored is tried again under a new identifier, and the editor waits for that', async () => {
  const { tick, press, answer, reasons, dialogs, said } = editor({ current: COPY, save: 'failed' }, (event, now) => {
    if (event.event === 'retry_save') {
      Object.assign(now, { current: { ...now.current, id: 'again' }, save: 'saving' });
      return [sending(now.current)];
    }
    if (event.event !== 'answered') return [];
    now.save = 'failed';
    return [saying('Too many settings.')];
  });
  tick('Due', true);
  await press('Save');
  assert.equal(dialogs().length, 1);
  await answer(413);
  assert.deepEqual(reasons(), ['Too many settings.']);
  assert.deepEqual(said, []);
});

test('a view that stays unsaved after the views were read again keeps the editor open', async () => {
  const { nameBox, press, answer, reasons, saveTimer } = editor(OWN, (event, now) => {
    if (event.event === 'edit_view') {
      now.current = { ...now.current, name: event.name };
      return [{ effect: 'start_save_timer', ms: 800 }];
    }
    if (event.event === 'save_timer') return [sending(now.current)];
    if (event.status === 409) return [{ effect: 'send', number: 2, request: { request: 'load_views' }, keepalive: false }];
    now.save = 'failed';
    return [];
  });
  nameBox().value = 'Better';
  await press('Save');
  saveTimer();
  await answer(409);
  await answer(200);
  assert.deepEqual(reasons(), ['This view could not be saved. Try again.']);
});

test('another view’s failed save does not hold up a change here', async () => {
  const { tick, press, dialogs } = editor({ ...OWN, save: 'failed' }, (event) => (
    event.event === 'retry_save' ? [sending({ ...ORDERS, id: 'elsewhere' })] : []));
  tick('Due', true);
  await press('Save');
  assert.equal(dialogs().length, 0);
});

test('nothing in the editor can be changed while Save waits, but Cancel works', async () => {
  const { nameBox, grip, press, answer, saveTimer, dialogs, button, dialog, said } = editor(OWN, saving());
  nameBox().value = 'Taken';
  nameBox().fire('keydown', { key: 'Enter' });
  for (const part of [nameBox(), grip('Title'), button('Delete view', dialog())]) assert.ok(part.closest('[inert]'));
  assert.equal(button('Cancel', dialog()).closest('[inert]'), null);
  assert.equal(document.activeElement, button('Save', dialog()));
  saveTimer();
  await press('Cancel');
  assert.equal(dialogs().length, 0);
  await answer(409);
  assert.deepEqual(said, [NAME_TAKEN]);
});

test('each column has a switch', () => {
  const { dialog } = editor();
  const switches = dialog().querySelectorAll('[role=switch]');
  assert.equal(switches.length, 4);
  assert.ok(switches[0].closest('.switch'));
  assert.ok(!dialog().textContent.includes('Tick'));
});

test('an editor that renames nothing closes at once, also when the save goes wrong later', async () => {
  const { tick, press, dialogs } = editor(OWN, (event, now) => {
    now.save = 'waiting';
    return [];
  });
  tick('Due', true);
  await press('Save');
  assert.equal(dialogs().length, 0);
});

test('a refusal that is not about the name stands above the buttons', async () => {
  const { press, reasons, dialogs } = editor({}, () => [saying('Wait until the last change is finished.')]);
  await press('Save');
  assert.deepEqual(reasons(), ['Wait until the last change is finished.']);
  assert.equal(dialogs().length, 1);
});

test('with another view open, Save changes nothing and the draft stays to be seen', async () => {
  const { tick, press, redraw, reasons, changes, listed } = editor();
  tick('Due', true);
  redraw({ current: MINE, title: 'My list' });
  await press('Save');
  assert.deepEqual(changes(), []);
  assert.equal(reasons().length, 1);
  assert.ok(listed().includes('+Due'));
});

test('the first change to a shared view, and its deletion while the copy is open, keep the same view open', async () => {
  const { press, redraw, changes } = editor();
  redraw({ current: COPY, changed: true });
  redraw({ current: { ...COPY, parent: null, auto: false }, changed: false });
  await press('Save');
  assert.equal(changes().length, 1);
});

test('columns that someone else changed meanwhile are replaced only after the person is told', async () => {
  const { press, redraw, reasons, changes, dialogs } = editor();
  redraw({ current: { ...ORDERS, columns: columns('due') } });
  await press('Save');
  assert.deepEqual(changes(), []);
  assert.equal(reasons().length, 1);
  await press('Save');
  assert.equal(changes().length, 1);
  assert.equal(dialogs().length, 0);
});

test('a filter, a sort or a width changed meanwhile is no reason to ask', async () => {
  const { press, redraw, changes } = editor();
  redraw({ current: { ...COPY, sort: [{ column: 'title', descending: true }], columns: [{ column: 'title', width: 90 }, { column: 'status', width: null }] } });
  await press('Save');
  assert.equal(changes().length, 1);
});

test('the editor deletes a view only once agreed, and keeps the draft otherwise', async () => {
  const { tick, press, listed, changes, dialogs } = editor(OWN, deleting);
  tick('Due', true);
  await press('Delete view');
  assert.equal(dialogs().length, 2);
  await press('Cancel');
  assert.equal(dialogs().length, 1);
  assert.ok(listed().includes('+Due'));
  await press('Delete view');
  await press('Delete view');
  assert.deepEqual(changes().at(-1), { event: 'confirmed', question: 'delete_view' });
  assert.equal(dialogs().length, 0);
});

test('a deletion that can’t be asked for says why in the editor', async () => {
  const { press, redraw, reasons, said, changes } = editor(OWN, deleting);
  redraw({ current: ORDERS, title: 'Open orders' });
  await press('Delete view');
  assert.deepEqual(changes(), []);
  assert.equal(reasons().length, 1);
  assert.deepEqual(said, []);
});

test('the editor offers no deletion to who may not delete', () => {
  const { button, dialog } = editor();
  assert.equal(button('Delete view', dialog()), undefined);
});

// The modes, and their settings in the editor.

test('each mode has a button that says whether it is on, and changes the view through Rust', () => {
  const { body, button, seen } = setup({ current: { ...ORDERS, mode: 'table' } }, (event, views) => {
    views.current = { ...views.current, mode: event.mode };
  });
  const group = body.querySelector('.mode-switch');
  assert.equal(group.getAttribute('aria-label'), 'View mode');
  const pressed = () => group.children.map((each) => `${each.textContent} ${each.getAttribute('aria-pressed')}`);
  assert.deepEqual(pressed(), ['Table true', 'Chips false', 'Kanban false']);
  button('Kanban').press();
  assert.deepEqual(pressed(), ['Table false', 'Chips false', 'Kanban true']);
  assert.equal(document.activeElement, button('Kanban'));
  // The mode that is on is not asked for again.
  button('Kanban').press();
  button('Table').press();
  assert.deepEqual(seen, [{ event: 'set_mode', mode: 'kanban' }, { event: 'set_mode', mode: 'table' }]);
});

test('a mode Rust refuses stays off, and the person is told why', () => {
  const { button, said } = setup({ current: { ...ORDERS, mode: 'table' } }, () => [saying('This list has no choice field to make lanes from.')]);
  button('Kanban').press();
  assert.equal(button('Kanban').getAttribute('aria-pressed'), 'false');
  assert.deepEqual(said, ['This list has no choice field to make lanes from.']);
});

test('the modes wait for the views', () => {
  const { button, redraw } = setup({ state: 'loading' });
  assert.equal(button('Chips').disabled, true);
  redraw({ state: 'ready' });
  assert.equal(button('Chips').disabled, false);
});

// The editor in a mode that has settings. `select(label)` is the list to choose from under that name.
function modeEditor(current, rows, fields = [...FIELDS, STAGE, TAGS]) {
  const page = editor({ current: { ...ORDERS, chips: null, kanban: null, ...current } }, () => [], { rows, fields });
  const { dialog } = page;
  const select = (text) => {
    const label = dialog().querySelectorAll('label').find((each) => each.textContent === text);
    return label && dialog().querySelectorAll('select').find((each) => each.id === label.getAttribute('for'));
  };
  const lanes = () => dialog().querySelectorAll('ul').find((each) => each.getAttribute('aria-label') === 'Lanes');
  return {
    ...page,
    select,
    options: (text) => select(text).children.map((each) => each.textContent),
    choose(text, value) {
      select(text).value = value;
      select(text).fire('change');
    },
    laneNames: () => lanes().children.map((each) => each.textContent),
    laneGrip: (name) => lanes().children.find((each) => each.textContent === name).querySelector('.drag-handle'),
    async saved() {
      await page.press('Save');
      const { chips, kanban } = page.changes().at(-1);
      return { chips, kanban };
    },
  };
}

test('in table mode the editor has no settings of the other modes', () => {
  const { select, dialog } = modeEditor({ mode: 'table', kanban: { column: 'status', order: [] } }, {});
  assert.equal(select('Text on a chip'), undefined);
  assert.equal(select('Lanes from'), undefined);
  assert.equal(dialog().querySelectorAll('ul').length, 1);
});

test('in chips mode the editor has the chip’s field and its colour, as they are drawn now', async () => {
  const { options, select, choose, saved } = modeEditor(
    { mode: 'chips', kanban: { column: 'status', order: ['Done'] } },
    { chips: { label: 'title', colour: 'status', chips: [] } },
  );
  assert.deepEqual(options('Text on a chip'), ['Title', 'Status', 'Owner', 'Due', 'Stage', 'Tags']);
  assert.deepEqual(options('Colour'), ['No colour', 'Status', 'Stage']);
  assert.equal(select('Text on a chip').value, 'title');
  assert.equal(select('Colour').value, 'status');
  choose('Colour', '');
  choose('Text on a chip', 'due');
  // The other mode's settings are left as they are.
  assert.deepEqual(await saved(), { chips: { label: 'due', colour: null }, kanban: null });
});

test('mode settings nobody changed are not sent, so a view keeps following the defaults', async () => {
  const chips = modeEditor({ mode: 'chips' }, { chips: { label: 'title', colour: 'status', chips: [] } });
  assert.deepEqual(await chips.saved(), { chips: null, kanban: null });
  const lanes = modeEditor({ mode: 'kanban', kanban: { column: 'status', order: ['Done'] } }, {});
  assert.deepEqual(await lanes.saved(), { chips: null, kanban: null });
});

test('in kanban mode the editor has the lane field and the order of the lanes, moved like the columns', async () => {
  const { options, laneNames, laneGrip, dialog, saved } = modeEditor({ mode: 'kanban', kanban: { column: 'status', order: ['Done', 'Gone'] } }, {});
  assert.deepEqual(options('Lanes from'), ['Status', 'Stage']);
  // First the view's own order, without what is no longer offered, and then the field's.
  assert.deepEqual(laneNames(), ['Done', 'New', 'Open']);
  laneGrip('Open').focus();
  laneGrip('Open').fire('keydown', { key: 'Home' });
  assert.deepEqual(laneNames(), ['Open', 'Done', 'New']);
  assert.equal(document.activeElement, laneGrip('Open'));
  assert.equal(dialog().querySelector('.visually-hidden[role=status]').textContent, 'Open, position 1 of 3');
  assert.deepEqual(await saved(), { chips: null, kanban: { column: 'status', order: ['Open', 'Done', 'New'] } });
});

test('the handles of the lanes and of the columns are each described by their own hint', () => {
  const { dialog, laneGrip } = modeEditor({ mode: 'kanban', kanban: { column: 'status', order: [] } }, {});
  const hintOf = (handle) => dialog().querySelector(`[id=${handle.getAttribute('aria-describedby')}]`).textContent;
  assert.match(hintOf(laneGrip('Done')), /to move a lane/);
  const columns = dialog().querySelectorAll('ul').find((each) => each.getAttribute('aria-label') === 'Columns');
  assert.match(hintOf(columns.querySelector('.drag-handle')), /to move a column/);
});

test('another lane field starts in the order of its choices, and going back keeps what was arranged', async () => {
  const { choose, laneNames, laneGrip, saved } = modeEditor({ mode: 'kanban', kanban: { column: 'status', order: [] } }, {});
  laneGrip('Done').fire('keydown', { key: 'Home' });
  choose('Lanes from', 'stage');
  assert.deepEqual(laneNames(), ['Early', 'Late']);
  choose('Lanes from', 'status');
  assert.deepEqual(laneNames(), ['Done', 'New', 'Open']);
  choose('Lanes from', 'stage');
  assert.deepEqual(await saved(), { chips: null, kanban: { column: 'stage', order: ['Early', 'Late'] } });
});

test('a lane field that can’t be shown gives way to the first that can, also with nothing else changed', async () => {
  for (const kanban of [null, { column: 'hidden', order: ['x'] }]) {
    const { select, saved } = modeEditor({ mode: 'kanban', kanban }, {});
    assert.equal(select('Lanes from').value, 'status');
    assert.deepEqual((await saved()).kanban, { column: 'status', order: ['New', 'Open', 'Done'] });
  }
});

test('without a field for the mode the editor says so', () => {
  const lanes = modeEditor({ mode: 'kanban' }, {}, [FIELDS[0], TAGS]);
  assert.equal(lanes.select('Lanes from'), undefined);
  assert.ok(lanes.dialog().textContent.includes('This list has no choice field to make lanes from.'));
});

test('the editor can be opened at the mode’s settings by another button, and gives the focus back', async () => {
  const page = setup({ current: { ...ORDERS, mode: 'kanban', kanban: null } });
  page.elsewhere.focus();
  page.bar.edit(page.elsewhere);
  assert.equal(document.activeElement.tagName, 'SELECT');
  await page.press('Cancel');
  assert.equal(document.activeElement, page.elsewhere);
  // The button is gone once the mode can be drawn.
  page.bar.edit(page.elsewhere);
  page.elsewhere.hidden = true;
  await page.press('Save');
  assert.equal(document.activeElement, page.edit);
});

test('mode settings can’t be changed while Save waits', async () => {
  const rows = { chips: { label: 'title', colour: null, chips: [] } };
  const { nameBox, dialog } = editor({ ...OWN, current: { ...MINE, mode: 'chips' } }, saving(), { rows });
  nameBox().value = 'Other';
  nameBox().fire('keydown', { key: 'Enter' });
  assert.ok(dialog().querySelector('select').closest('[inert]'));
});

test('the bar can be given the focus', () => {
  const { bar, picker, elsewhere } = setup();
  elsewhere.focus();
  bar.focus();
  assert.equal(document.activeElement, picker);
});
