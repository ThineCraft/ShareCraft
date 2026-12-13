import test from 'node:test';
import assert from 'node:assert/strict';
import { field, formOf, panelOf, settle, setup } from './panel-stand-in.test.mjs';

const item = (title = 'Chairs', more = {}) => panelOf(formOf([field('title', 'text', title), field('code', 'text', 'C')]), more);
const loading = (row) => panelOf(null, { row, title: `Item ${row}` });

// Opens, closes and asks as Rust does.
function client(event, screen) {
  const { panel } = screen;
  switch (event.event) {
    case 'open_row':
    case 'new_row':
    case 'close_panel': {
      const next = { open_row: () => loading(event.row), new_row: () => item('', { row: null, title: '', heading: 'New item' }), close_panel: () => null }[event.event];
      if (!panel?.dirty) screen.panel = next();
      else {
        screen.next = next;
        return [{ effect: 'ask', question: 'discard' }];
      }
      return [];
    }
    case 'reload_panel':
      if (!panel.dirty) return [];
      screen.next = () => panel;
      return [{ effect: 'ask', question: 'discard' }];
    case 'confirmed':
      screen.panel = screen.next();
      return [];
    default:
      return [];
  }
}

test('opening shows that the item loads, then puts the focus in the first field', () => {
  const { rowButton, send, root, show, control, all } = setup(null, client);
  assert.equal(root.hidden, true);
  rowButton.focus();
  send({ event: 'open_row', row: 'a' });
  assert.equal(root.hidden, false);
  assert.match(root.textContent, /Purchase order.*Item a.*Loading/s);
  assert.equal(document.activeElement, all('h2')[0]);
  show(item());
  assert.equal(document.activeElement, control('Title'));
  assert.doesNotMatch(root.textContent, /Loading/);
});

test('when the person went on to the table, an item that arrives does not take the focus', () => {
  const { send, show, rowButton } = setup(null, client);
  send({ event: 'open_row', row: 'a' });
  rowButton.focus();
  show(item());
  assert.equal(document.activeElement, rowButton);
});

test('a new item has the focus in its first field, also when its form was open already', () => {
  const { newButton, part, control, root, events } = setup(null, client);
  newButton.focus();
  part.newItem();
  assert.deepEqual(events(), [{ event: 'new_row' }]);
  assert.match(root.textContent, /New item/);
  assert.equal(document.activeElement, control('Title'));
  newButton.focus();
  part.newItem();
  assert.equal(document.activeElement, control('Title'));
});

test('closing puts the focus back on what opened the panel, else on the row, else on the rows', () => {
  const { newButton, rowButton, rows, part, send, show, button } = setup(null, client);
  newButton.focus();
  part.newItem();
  button('Cancel').press();
  assert.equal(document.activeElement, newButton);
  document.activeElement.blur();
  send({ event: 'open_row', row: 'a' });
  show(item());
  button('Close the panel').press();
  assert.equal(document.activeElement, rowButton);
  send({ event: 'open_row', row: 'a' });
  show(item());
  rowButton.remove();
  button('Cancel').press();
  assert.equal(document.activeElement, rows);
});

test('a panel that closes by itself leaves the focus where the person is working', () => {
  const { show, rows } = setup(item(), client);
  rows.focus();
  show(null);
  assert.equal(document.activeElement, rows);
});

test('Save and Ctrl+S save, and the browser’s own Save stays away', () => {
  const { button, events, key, control, rowButton, root } = setup(item());
  button('Save').press();
  assert.deepEqual(events(), [{ event: 'save_panel' }]);
  const press = key(control('Title'), 's', { ctrlKey: true });
  assert.equal(press.defaultPrevented, true);
  assert.deepEqual(events(), [{ event: 'save_panel' }]);
  key(rowButton, 'S', { metaKey: true });
  assert.equal(events().length, 1);
  key(control('Title'), 's', { ctrlKey: true, altKey: true });
  key(control('Title'), 's');
  assert.deepEqual(events(), []);
  assert.equal(root.hidden, false);
});

test('Enter in a one-line field saves once, however long it is held', () => {
  const { events, key, control } = setup(item());
  key(control('Title'), 'Enter');
  assert.equal(key(control('Title'), 'Enter', { repeat: true }).defaultPrevented, true);
  key(control('Title'), 'Enter', { isComposing: true });
  assert.deepEqual(events(), [{ event: 'save_panel' }]);
});

test('an Enter still held when the panel closes does not open the row again', () => {
  const { key, show, control, rowButton } = setup(null, client);
  show(item());
  control('Title').focus();
  key(control('Title'), 'Enter');
  show(null);
  assert.equal(document.activeElement, rowButton);
  assert.equal(key(rowButton, 'Enter', { repeat: true }).defaultPrevented, true);
  rowButton.fire('keyup', { key: 'Enter' });
  assert.equal(key(rowButton, 'Enter').defaultPrevented, false);
});

test('Enter can be held in the large text box, but does not press what a press of it opened', () => {
  const { button, body, key, rowButton } = setup(panelOf(formOf([field('notes', 'memo', 'One')])));
  const opener = button('Open Notes large');
  key(opener, 'Enter');
  opener.press();
  const box = body.querySelector('dialog').querySelector('textarea');
  assert.equal(key(box, 'Enter', { repeat: true }).defaultPrevented, true);
  box.fire('keyup', { key: 'Enter' });
  assert.equal(key(box, 'Enter').defaultPrevented, false);
  assert.equal(key(box, 'Enter', { repeat: true }).defaultPrevented, false);
  assert.equal(key(rowButton, 'Enter', { repeat: true }).defaultPrevented, true);
});

test('a date typed in part counts as typed until it is handed over', () => {
  const { control, part, rowButton } = setup(panelOf(formOf([field('due', 'date', null), field('title', 'text', 'Chairs')])));
  assert.equal(part.unfinished(), false);
  control('Due').focus();
  control('Due').validity = { badInput: true };
  control('Due').fire('input');
  assert.equal(part.unfinished(), true);
  rowButton.focus();
  assert.equal(part.unfinished(), false);
});

test('a date typed in part is handed over before the save', () => {
  const { control, key, events } = setup(panelOf(formOf([field('due', 'date', null)])));
  control('Due').focus();
  control('Due').validity = { badInput: true };
  key(control('Due'), 's', { ctrlKey: true });
  assert.deepEqual(events().map((each) => each.event), ['set_typed', 'save_panel']);
});

test('Escape closes what lies on the panel first, and then cancels', async () => {
  const { control, key, events, answer, button, body, fieldNamed } = setup(panelOf(formOf([
    field('status', 'choice', 'Open'), field('supplier', 'lookup', null), field('notes', 'memo', ''),
  ])));
  control('Status').press();
  key(document.activeElement, 'Escape');
  assert.equal(document.activeElement, control('Status'));
  const box = control('Supplier');
  box.focus();
  box.fire('click');
  await answer(200, { items: [{ id: 's1', shown: 'Acme' }] });
  key(box, 'Escape');
  assert.equal(fieldNamed('Supplier').querySelector('[role=listbox]').hidden, true);
  button('Open Notes large').press();
  // The browser closes a dialog itself, after this event.
  key(body.querySelector('dialog').querySelector('textarea'), 'Escape');
  body.querySelector('dialog').close();
  key(box, 'Escape', { isComposing: true });
  assert.deepEqual(events(), []);
  key(box, 'Escape');
  assert.deepEqual(events(), [{ event: 'close_panel' }]);
});

test('an Escape that something else took, such as an open cell, leaves the panel', () => {
  const { rowButton, events, key } = setup(item());
  rowButton.addEventListener('keydown', (event) => event.preventDefault());
  key(rowButton, 'Escape');
  assert.deepEqual(events(), []);
});

test('Ctrl+S in the large text box closes it and saves', () => {
  const { button, body, key, events } = setup(panelOf(formOf([field('notes', 'memo', 'One')])));
  button('Open Notes large').press();
  key(body.querySelector('dialog').querySelector('textarea'), 's', { ctrlKey: true });
  assert.equal(body.querySelector('dialog'), null);
  assert.deepEqual(events(), [{ event: 'save_panel' }]);
});

test('the large text box goes with the panel', () => {
  const { button, body, show } = setup(panelOf(formOf([field('notes', 'memo', 'One')])));
  button('Open Notes large').press();
  show(null);
  assert.equal(body.querySelector('dialog'), null);
});

test('another row asks first when there are unsaved changes, and keeps them when the person stays', async () => {
  const { type, send, body, button, control, screen, root, seen } = setup(item(), client);
  type('Title', 'Desks');
  send({ event: 'open_row', row: 'b' });
  button('Cancel', body.querySelector('dialog')).press();
  await settle();
  assert.equal(screen.panel.row, 'a');
  assert.equal(control('Title').value, 'Desks');
  send({ event: 'open_row', row: 'b' });
  button('Discard changes').press();
  await settle();
  assert.deepEqual(seen.at(-1), { event: 'confirmed', question: 'discard' });
  assert.match(root.textContent, /Item b/);
  assert.equal(root.querySelector('input'), null);
});

test('the next row’s form starts with nothing of the last', () => {
  const { type, control, send, show, rowButton } = setup(item(), client);
  control('Title').focus();
  type('Title', 'Desks');
  rowButton.focus();
  show(item());
  send({ event: 'open_row', row: 'b' });
  show(item('Lamps', { row: 'b', revision: 3 }));
  assert.equal(control('Title').value, 'Lamps');
});

test('the first wrong field gets the focus, also from under the history', () => {
  const { part, control, button } = setup(item());
  button('History').press();
  part.focus({ field: { entry: null, column: 'code' } });
  assert.equal(document.activeElement, control('Code'));
});

test('messages are shown in place, and a conflict offers Reload', () => {
  const { show, root, button, events, control } = setup(item());
  control('Title').focus();
  show(item('Chairs', { message: 'The server is busy.', conflict: 'Bob saved this item meanwhile.' }));
  assert.equal(root.querySelector('.panel-message').textContent, 'The server is busy.');
  assert.match(root.querySelector('.conflict-note').textContent, /Bob saved this item meanwhile/);
  assert.equal(document.activeElement, control('Title'));
  button('Reload').press();
  assert.deepEqual(events(), [{ event: 'reload_panel' }]);
  show(item('Chairs'));
  assert.equal(root.querySelector('.panel-message').textContent, '');
  assert.equal(root.querySelector('.conflict-note').hidden, true);
  assert.equal(root.contains(document.activeElement), true);
});

test('an item that could not be read says why, and can be tried again', () => {
  const { show, root, button, events } = setup(null, client);
  show({ ...loading('a'), message: 'The server is busy.' });
  assert.doesNotMatch(root.textContent, /Loading/);
  assert.match(root.textContent, /The server is busy/);
  button('Try again').press();
  assert.deepEqual(events(), [{ event: 'reload_panel' }]);
});

test('while it saves the button says so and keeps the focus', () => {
  const { show, button } = setup(item());
  const save = button('Save');
  save.focus();
  show(item('Chairs', { saving: true }));
  assert.equal(save.textContent, 'Saving…');
  assert.equal(document.activeElement, save);
});

test('Delete and History are there only for an item that is stored', () => {
  const { show, button, events } = setup(item());
  button('Delete').press();
  assert.deepEqual(events(), [{ event: 'delete_panel_row' }]);
  show(item('', { row: null, heading: 'New item' }));
  assert.equal(button('Delete'), undefined);
  assert.equal(button('History'), undefined);
});

test('a new item that is stored while its panel stays open keeps the focus', () => {
  const { show, control } = setup(item('', { row: null, heading: 'New item' }));
  control('Code').focus();
  show(item('', { row: 'a', dirty: true, revision: 1 }));
  assert.equal(document.activeElement, control('Code'));
});

test('the width is remembered', () => {
  const { button, stored, root } = setup(item());
  button('Widen the panel').press();
  assert.equal(stored.has('sharecraft:panel-wide'), true);
  assert.equal(root.classList.contains('wide'), true);
  button('Narrow the panel').press();
  assert.equal(stored.has('sharecraft:panel-wide'), false);
  assert.equal(root.classList.contains('wide'), false);
});

test('beside the table it is a labelled region, and on a phone it keeps the focus inside', () => {
  const { root, page, narrow, show, rowButton } = setup(item());
  assert.equal(root.getAttribute('role'), 'region');
  assert.equal(root.getAttribute('aria-label'), 'Edit item: Purchase order, PO-2001');
  assert.equal(page.inert, false);
  narrow.matches = true;
  narrow.changed();
  assert.equal(root.getAttribute('role'), 'dialog');
  assert.equal(root.getAttribute('aria-modal'), 'true');
  assert.equal(page.inert, true);
  show(null);
  assert.equal(page.inert, false);
  assert.equal(document.activeElement, rowButton);
});

// History and the recycle bin.

test('history opens in the panel, is read again when the item is saved, and leads back', () => {
  const { button, views, show, all, root } = setup(item());
  button('History').press();
  assert.deepEqual(views.history, ['open']);
  assert.equal(document.activeElement, all('h2')[0]);
  assert.equal(all('h2')[0].textContent, 'History');
  assert.deepEqual(views.historyParts.current(), { id: 'a', version: 'v1' });
  assert.equal(button('Save'), undefined);
  const saved = item();
  saved.form.version = 'v2';
  show(saved);
  assert.deepEqual(views.history, ['open', 'reload']);
  button('Back to item').press();
  assert.equal(all('h2')[0].textContent, 'Purchase order');
  assert.equal(root.contains(document.activeElement), true);
});

test('the history of another row opens once that item is here', () => {
  const { part, views, show, all, events } = setup(null, client);
  part.openHistory('a');
  assert.deepEqual(events(), [{ event: 'open_row', row: 'a' }]);
  assert.equal(all('h2')[0].textContent, 'History');
  assert.deepEqual(views.history, []);
  show(item());
  assert.deepEqual(views.history, ['open']);
  part.openHistory('a');
  assert.deepEqual(events(), []);
});

test('another item’s history starts empty, also when the last one was still being read', () => {
  const { part, button, show, views } = setup(item(), client);
  button('History').press();
  assert.equal(views.filled, true);
  part.openHistory('b');
  assert.equal(views.filled, false);
  show(item('Lamps', { row: 'b' }));
  assert.deepEqual(views.history, ['open', 'open']);
});

test('if the item can’t be read, its history gives way to the reason', () => {
  const { part, show, root } = setup(null, client);
  part.openHistory('a');
  show({ ...loading('a'), message: 'The server is busy.' });
  assert.match(root.textContent, /Purchase order.*The server is busy/s);
});

test('a restored version is read into the form without a second question', async () => {
  const { button, views, type, events, body } = setup(item(), client);
  type('Title', 'Desks');
  button('History').press();
  const may = views.historyParts.mayRestore();
  button('Discard changes').press();
  const agreement = await may;
  assert.ok(agreement);
  events();
  views.historyParts.restored({}, agreement);
  await settle();
  assert.equal(body.querySelector('dialog'), null);
  assert.deepEqual(events().map((each) => each.event), ['reload_panel', 'refresh', 'confirmed']);
  assert.ok(button('Save'));
});

test('what comes after a restore does not finish a cell that was opened meanwhile', async () => {
  let finished = 0;
  const cell = {
    state: () => ({ row: 'b', column: 'title', name: 'Title', changed: true, refused: false }),
    leave() {
      finished += 1;
      return { event: 'finish_cell', value: 'Ha', by: 'leave' };
    },
  };
  const { button, part, views, events, send } = setup(item(), client, { cell });
  button('History').press();
  const agreement = await views.historyParts.mayRestore();
  part.draw({ panel: item() });
  events();
  finished = 0;
  views.historyParts.restored({}, agreement);
  views.binParts.changed();
  assert.deepEqual(events().map((each) => each.event), ['reload_panel', 'refresh', 'refresh']);
  assert.equal(finished, 0);
  // The person's own Refresh does.
  send({ event: 'refresh' });
  assert.equal(finished, 1);
});

// Restored, or refused because someone else saved: either way the item on the server is another one.
for (const answer of ['restored', 'conflict']) {
  test(`${answer}: what was typed in the item since Restore is not dropped without asking`, async () => {
    const { button, views, type, control, events, body } = setup(item(), client);
    button('History').press();
    const agreement = await views.historyParts.mayRestore();
    button('Back to item').press();
    type('Title', 'Desks');
    events();
    views.historyParts[answer]({}, agreement);
    await settle();
    assert.deepEqual(events().map((each) => each.event), ['reload_panel', 'refresh']);
    button('Cancel', body.querySelector('dialog')).press();
    await settle();
    assert.deepEqual(events(), []);
    assert.equal(control('Title').value, 'Desks');
  });

  test(`${answer}: an agreement to drop changes does not cover what was typed after it`, async () => {
    const { button, views, type, body } = setup(item(), client);
    type('Title', 'Desks');
    button('History').press();
    const may = views.historyParts.mayRestore();
    button('Discard changes').press();
    const agreement = await may;
    button('Back to item').press();
    type('Title', 'Lamps');
    views.historyParts[answer]({}, agreement);
    await settle();
    assert.ok(body.querySelector('dialog'));
  });

  test(`${answer}: another item that was opened meanwhile is left alone`, async () => {
    const { button, views, type, control, events, body, send, show } = setup(item(), client);
    button('History').press();
    const agreement = await views.historyParts.mayRestore();
    send({ event: 'open_row', row: 'b' });
    show(item('Lamps', { row: 'b' }));
    type('Title', 'Desks');
    events();
    views.historyParts[answer]({}, agreement);
    await settle();
    assert.deepEqual(events(), [{ event: 'refresh' }]);
    assert.equal(body.querySelector('dialog'), null);
    assert.equal(control('Title').value, 'Desks');
  });
}

test('History of a row that is still loading is shown at once', () => {
  const { part, send, show, views, all, events } = setup(null, client);
  send({ event: 'open_row', row: 'a' });
  events();
  part.openHistory('a');
  assert.deepEqual(events(), []);
  assert.equal(all('h2')[0].textContent, 'History');
  show(item());
  assert.deepEqual(views.history, ['open']);
});

test('History of a row that could not be read tries again', () => {
  const { part, show, events, all, views } = setup(null, client);
  show({ ...loading('a'), message: 'The server is busy.' });
  part.openHistory('a');
  assert.deepEqual(events(), [{ event: 'reload_panel' }]);
  show(loading('a'));
  assert.equal(all('h2')[0].textContent, 'History');
  show(item());
  assert.deepEqual(views.history, ['open']);
});

test('a history that was asked for and left is not opened by a later click on that row', () => {
  const { part, send, show, all, button } = setup(null, client);
  const heading = () => all('h2')[0].textContent;
  // Another row was opened before the item came.
  part.openHistory('a');
  send({ event: 'open_row', row: 'b' });
  send({ event: 'open_row', row: 'a' });
  assert.equal(heading(), 'Purchase order');
  // The person went back to the item before it came.
  part.openHistory('b');
  button('Back to item').press();
  send({ event: 'open_row', row: 'a' });
  send({ event: 'open_row', row: 'b' });
  show(item('Lamps', { row: 'b' }));
  assert.equal(heading(), 'Purchase order');
});

test('a history asked for during a save goes when the save is refused', () => {
  let saving = true;
  const { part, show, send, all } = setup(item('', { saving: true, dirty: true }), (event, screen) => (saving ? [] : client(event, screen)));
  part.openHistory('b');
  saving = false;
  show(item('', { message: 'The server is busy.' }));
  send({ event: 'open_row', row: 'b' });
  assert.equal(all('h2')[0].textContent, 'Purchase order');
});

test('a history asked for during a save still opens when Rust asks about what was typed since', async () => {
  const { part, send, button, all } = setup(item('', { saving: true, dirty: true }), (event, screen) => {
    if (event.event === 'open_row') {
      screen.next = () => loading(event.row);
      return [];
    }
    if (event.event !== 'answered') return client(event, screen);
    screen.panel = item('', { dirty: true });
    return [{ effect: 'ask', question: 'discard' }];
  });
  part.openHistory('b');
  send({ event: 'answered' });
  button('Discard changes').press();
  await settle();
  assert.equal(all('h2')[0].textContent, 'History');
});

test('a history that Rust would not open is forgotten', () => {
  let listed = false;
  const { part, send, all } = setup(null, (event, screen) => (listed ? client(event, screen) : []));
  part.openHistory('a');
  listed = true;
  send({ event: 'open_row', row: 'a' });
  assert.equal(all('h2')[0].textContent, 'Purchase order');
});

test('the panel works where the browser blocks storage', (t) => {
  const before = Object.getOwnPropertyDescriptor(globalThis, 'localStorage');
  Object.defineProperty(globalThis, 'localStorage', { configurable: true, get() { throw new Error('blocked'); } });
  t.after(() => (before ? Object.defineProperty(globalThis, 'localStorage', before) : delete globalThis.localStorage));
  const { button, root } = setup(item(), client, { storage: undefined });
  button('Widen the panel').press();
  assert.equal(root.classList.contains('wide'), true);
});

test('the recycle bin gives the focus to the heading of the panel when it has nothing for it', () => {
  const { part, views, root } = setup(null, client);
  part.openBin();
  document.activeElement.blur();
  views.binParts.focusPanel();
  assert.equal(document.activeElement, root.querySelector('h2'));
});

test('the recycle bin opens in the panel, and Escape or Close leads back to its button', () => {
  const { part, views, all, button, newButton, key, root, events, show } = setup(null, client);
  newButton.focus();
  part.openBin();
  assert.deepEqual(views.bin, ['open']);
  assert.equal(all('h2')[0].textContent, 'Recycle bin');
  views.binParts.changed();
  assert.deepEqual(events(), [{ event: 'refresh' }]);
  // The table is drawn again: the bin stays.
  show(null);
  assert.equal(root.hidden, false);
  button('Close').press();
  assert.equal(root.hidden, true);
  assert.equal(document.activeElement, newButton);
  part.openBin();
  key(all('h2')[0], 'Escape');
  assert.equal(root.hidden, true);
  assert.deepEqual(events(), []);
});

test('the recycle bin waits for the answer about unsaved changes', async () => {
  const { type, part, body, button, all, views } = setup(item(), client);
  type('Title', 'Desks');
  part.openBin();
  button('Cancel', body.querySelector('dialog')).press();
  await settle();
  assert.equal(all('h2')[0].textContent, 'Purchase order');
  // That the bin was asked for is forgotten now.
  part.openBin();
  button('Discard changes').press();
  await settle();
  assert.equal(all('h2')[0].textContent, 'Recycle bin');
  assert.deepEqual(views.bin, ['open']);
});

test('closing the panel oneself later does not bring the bin that was turned down', async () => {
  const { type, part, body, button, root } = setup(item(), client);
  type('Title', 'Desks');
  part.openBin();
  button('Cancel', body.querySelector('dialog')).press();
  await settle();
  button('Close the panel').press();
  button('Discard changes').press();
  await settle();
  assert.equal(root.hidden, true);
});

test('a row opened from the bin takes its place', () => {
  const { part, send, all } = setup(null, client);
  part.openBin();
  send({ event: 'open_row', row: 'a' });
  assert.equal(all('h2')[0].textContent, 'Purchase order');
});
