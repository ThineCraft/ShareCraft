import test from 'node:test';
import assert from 'node:assert/strict';
import { h } from './common.js';
import { create, shouldWarn } from './flex-views.js';
import { standInPage } from './page-stand-in.test.mjs';
import { createPort } from './table-port.js';

const FIELDS = [['title', 'Title'], ['status', 'Status'], ['owner', 'Owner'], ['due', 'Due']].map(([id, name]) => ({ id, name }));
const NAME_TAKEN = 'You already have a view with that name.';
const settle = () => new Promise((resolve) => setImmediate(resolve));

const entry = (id, name, more = {}) => ({ id, name, changed: false, default: false, open: false, ...more });
const columns = (...ids) => ids.map((column) => ({ column, width: null }));
const ORDERS = { id: 'orders', name: 'Open orders', parent: null, columns: columns('title', 'status'), filters: [], sort: [] };
const COPY = { ...ORDERS, id: 'copy', name: 'Open orders (mine)', parent: 'orders', auto: true };
const MINE = { ...ORDERS, id: 'mine', name: 'My list' };

// The view bar on a real port. `client(event, views)` does what Rust does: it may change `views` and
// returns the effects. What is sent waits in `requests` until the test answers it.
function setup(change = {}, client = () => []) {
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
  const bar = create({
    root,
    send: (event) => port.send(event),
    attempt: (event, judge) => port.attempt(event, judge),
    fields: FIELDS,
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
        return JSON.stringify({ screen: { views }, effects });
      },
    },
    source: { send: (request) => new Promise((resolve) => requests.push({ request, resolve })) },
    draw: (screen) => bar.draw(screen),
    cell: { state: () => null, leave: () => null },
    hooks: { say: (text) => said.push(text), ask: bar.ask },
    newId: () => 'fresh',
  });
  bar.draw({ views });
  const all = (selector) => root.querySelectorAll(selector);
  const dialogs = () => body.querySelectorAll('dialog');
  const button = (text, within = body) => within.querySelectorAll('button').find((each) => each.textContent === text);
  return {
    body, root, bar, views, seen, said, requests, timers, elsewhere, dialogs, button,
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
      bar.draw({ views });
    },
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

test('a view is shared under its own name, and one that has another’s name starts empty', async () => {
  const share = (event) => (event.event === 'save_as_shared' ? [sending({ ...MINE, id: 'new' }, 1, 'save_shared_view')] : []);
  for (const [current, title, start] of [[MINE, 'My list', 'My list'], [COPY, 'Open orders', '']]) {
    const { picker, item, dialog, dialogs, press, answer, seen } = setup({ ...PUBLISHING, current, title, commands: ['save_as_shared', ...(current === MINE ? ['rename'] : [])] }, share);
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
function editor(change, client) {
  const page = setup(change, client);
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

test('a new name that is taken leaves the editor open with the reason, and the draft as it was', async () => {
  const { nameBox, tick, listed, press, answer, reasons, changes, dialogs, said } = editor(OWN, (event, now) => {
    if (event.event === 'edit_view') {
      Object.assign(now, { current: { ...MINE, name: event.name, columns: columns(...event.columns) }, save: 'saving' });
      return event.name === 'My list' ? [] : [sending(now.current)];
    }
    if (event.event === 'answered' && event.status === 409) {
      Object.assign(now, { current: { ...now.current, name: 'My list' }, save: 'saved' });
      return [saying(NAME_TAKEN)];
    }
    if (event.event === 'answered') now.save = 'saved';
    return [];
  });
  nameBox().value = 'Taken';
  tick('Due', true);
  await press('Save');
  assert.equal(dialogs().length, 1);
  await answer(409);
  assert.deepEqual(reasons(), [NAME_TAKEN]);
  assert.equal(document.activeElement, nameBox());
  assert.equal(nameBox().value, 'Taken');
  assert.deepEqual(listed(), ['+Title', '+Status', '+Due', '-Owner'].sort((a, b) => listed().indexOf(a) - listed().indexOf(b)));
  assert.deepEqual(said, []);
  // The columns were saved with the first try, which is no change by someone else.
  nameBox().value = 'Free';
  await press('Save');
  await answer(200);
  assert.equal(changes().length, 2);
  assert.equal(dialogs().length, 0);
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

test('the bar can be given the focus', () => {
  const { bar, picker, elsewhere } = setup();
  elsewhere.focus();
  bar.focus();
  assert.equal(document.activeElement, picker);
});
