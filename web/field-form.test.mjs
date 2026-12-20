import test from 'node:test';
import assert from 'node:assert/strict';
import { controlKind, momentText } from './field-controls.js';
import { addButtonName } from './item-groups.js';
import { KINDS, entry, field, formOf, group, panelOf, settle, setup } from './panel-stand-in.test.mjs';

// The pure parts.

test('each field kind gets its control, and a fixed field shows its value', () => {
  const kinds = Object.fromEntries(Object.entries(KINDS).map(([name, kind]) => [name, controlKind({ kind })]));
  assert.deepEqual(kinds, {
    text: 'text', memo: 'memo', number: 'number', currency: 'number', date: 'date', moment: 'moment', yes_no: 'switch',
    choice: 'choice', choices: 'choices', person: 'search', people: 'search', lookup: 'search',
  });
  for (const kind of Object.values(KINDS)) assert.equal(controlKind({ kind }, true), 'value');
  assert.equal(controlKind({ kind: { kind: 'from the future' } }), 'value');
});

test('a date and time left alone is sent back unchanged, and a changed one as a moment', () => {
  const drawn = { value: '2026-10-25T01:30:00.123Z', text: '2026-10-25T02:30:00.123' };
  assert.equal(momentText(drawn.text, drawn, 'Europe/Amsterdam'), drawn.value);
  // That hour comes twice. The first is meant when someone types it.
  assert.equal(momentText('2026-10-25T02:31', drawn, 'Europe/Amsterdam'), '2026-10-25T00:31:00Z');
  assert.equal(momentText('', drawn, 'Europe/Amsterdam'), '');
  assert.equal(momentText('', { value: null, text: '' }, 'Europe/Amsterdam'), '');
});

test('the Add button of a nested group names the entry it adds to', () => {
  assert.equal(addButtonName('Lines'), 'Add Lines');
  assert.equal(addButtonName('Serial numbers', 'Lines', 1), 'Add Serial numbers to Lines 2');
});

// The form, drawn.

const serials = (line, ...keys) => group('serials', 'Serial numbers', keys.map((key) => entry(key, [field('serial', 'text', `S-${key}`)])));
const line = (key, product, ...serialKeys) => entry(key, [field('product', 'text', product, { required: true })], [serials(key, ...serialKeys)]);
const order = (...lines) => formOf([field('supplier', 'text', 'Acme')], [group('lines', 'Lines', lines)]);

test('fields are drawn in order with their values, without the hidden ones', () => {
  const { all, control, fieldNamed } = setup(panelOf(formOf([
    field('title', 'text', 'Chairs', { required: true }),
    field('secret', 'text', 'hush', { hidden: true }),
    field('notes', 'memo', 'One\nTwo'),
    field('amount', 'currency', '12.50'),
    field('due', 'date', '2026-12-03'),
    field('sent', 'moment', '2026-12-03T09:00:00Z'),
    field('paid', 'yes_no', true),
    field('status', 'choice', 'Open'),
  ])));
  assert.deepEqual(all('.field-name').map((each) => each.textContent), ['Title', 'Notes', 'Amount', 'Due', 'Sent', 'Paid', 'Status']);
  assert.equal(control('Title').value, 'Chairs');
  assert.equal(control('Title').getAttribute('aria-required'), 'true');
  assert.equal(control('Notes').tagName, 'TEXTAREA');
  assert.equal(control('Notes').value, 'One\nTwo');
  assert.equal(control('Amount').getAttribute('inputmode'), 'decimal');
  assert.match(fieldNamed('Amount').textContent, /EUR/);
  assert.equal(control('Due').getAttribute('type'), 'date');
  assert.equal(control('Sent').value, '2026-12-03T10:00:00');
  assert.equal(control('Paid').getAttribute('role'), 'switch');
  assert.equal(control('Paid').checked, true);
  assert.match(control('Status').textContent, /Open/);
});

test('typing sends the text at once, and only the errors change', () => {
  const { type, control, events, fieldNamed, all } = setup(panelOf(formOf([field('title', 'text', 'Chairs', { required: true })])));
  const before = control('Title');
  before.focus();
  type('Title', '');
  assert.deepEqual(events(), [{ event: 'set_typed', place: { entry: null, column: 'title' }, text: '' }]);
  assert.equal(control('Title'), before);
  assert.equal(fieldNamed('Title').querySelector('.field-error').textContent, 'This value is required.');
  assert.equal(before.getAttribute('aria-invalid'), 'true');
  assert.equal(before.getAttribute('aria-describedby'), fieldNamed('Title').querySelector('.field-error').id);
  type('Title', 'D');
  assert.equal(all('.field-error').length, 0);
  assert.equal(before.hasAttribute('aria-invalid'), false);
});

test('a moment is sent with its time zone, and nothing is sent for one that is only looked at', () => {
  const { type, control, events } = setup(panelOf(formOf([field('sent', 'moment', '2026-12-03T09:00:00Z')])));
  control('Sent').focus();
  control('Sent').blur();
  assert.deepEqual(events(), []);
  type('Sent', '2026-12-03T11:15');
  assert.equal(events()[0].text, '2026-12-03T10:15:00Z');
});

test('a date typed in part is refused when the field is left, not taken as empty', () => {
  const { control, events, show, screen } = setup(panelOf(formOf([field('due', 'date', null)])));
  const input = control('Due');
  input.focus();
  input.validity = { badInput: true };
  input.blur();
  assert.deepEqual(events(), [{ event: 'set_typed', place: { entry: null, column: 'due' }, text: 'unfinished' }]);
  // What was typed so far is not wiped by a redraw.
  let written = 0;
  Object.defineProperty(input, 'value', { get: () => '', set: () => { written += 1; } });
  show({ ...screen.panel, revision: 2 });
  assert.equal(written, 0);
});

test('when the revision grows while someone types, the focus, the cursor and the text stay', () => {
  const { type, control, show, screen, fieldNamed } = setup(panelOf(formOf([field('title', 'text', 'a'), field('amount', 'number', '1.00')])));
  const input = control('Amount');
  input.focus();
  type('Amount', '5');
  input.selectionStart = 1;
  let written = 0;
  let text = '5';
  Object.defineProperty(input, 'value', { get: () => text, set: (value) => { written += 1; text = value; } });
  show(panelOf(formOf([field('title', 'text', 'b'), field('amount', 'number', '5.00', {}, 'Too low.')]), { revision: 2 }));
  assert.equal(control('Amount'), input);
  assert.equal(document.activeElement, input);
  assert.equal(written, 0);
  assert.equal(control('Title').value, 'b');
  assert.equal(fieldNamed('Amount').querySelector('.field-error').textContent, 'Too low.');
  // Once the person leaves the field, it shows what is stored.
  input.blur();
  assert.equal(text, '5.00');
  assert.equal(screen.panel.revision, 2);
});

test('a field that has the focus but was not typed in follows the new value', () => {
  const { control, show } = setup(panelOf(formOf([field('title', 'text', 'old')])));
  control('Title').focus();
  show(panelOf(formOf([field('title', 'text', 'new')]), { revision: 2 }));
  assert.equal(control('Title').value, 'new');
  assert.equal(document.activeElement, control('Title'));
});

test('text typed after a redraw is not replaced by what the redraw brought', () => {
  const { type, control, show } = setup(panelOf(formOf([field('amount', 'number', null)])));
  control('Amount').focus();
  type('Amount', '5');
  show(panelOf(formOf([field('amount', 'number', '5.00')]), { revision: 2 }));
  type('Amount', '57');
  control('Amount').blur();
  assert.equal(control('Amount').value, '57');
});

test('a choice is picked from a list with coloured values, and no value is null', () => {
  const { control, body, events, fieldNamed } = setup(panelOf(formOf([field('status', 'choice', 'Closed')])));
  const opener = control('Status');
  opener.press();
  const items = fieldNamed('Status').querySelectorAll('[role=menuitemradio]');
  assert.deepEqual(items.map((each) => each.textContent), ['No value', 'Open', 'Closed']);
  assert.equal(items[1].querySelector('.choice-mark').style.backgroundColor, '#0a0');
  assert.deepEqual(items.map((each) => each.getAttribute('aria-checked')), ['false', 'false', 'true']);
  assert.equal(document.activeElement, items[2]);
  items[0].press();
  assert.deepEqual(events(), [{ event: 'set_value', place: { entry: null, column: 'status' }, value: null }]);
  assert.equal(document.activeElement, opener);
  assert.equal(body.contains(opener), true);
  assert.match(opener.textContent, /No value/);
});

test('picking another choice shows it at once, and a stored one that is no longer offered stays in the list', () => {
  const { control, events, fieldNamed } = setup(panelOf(formOf([field('status', 'choice', 'Lost')])));
  control('Status').press();
  const items = fieldNamed('Status').querySelectorAll('[role=menuitemradio]');
  assert.deepEqual(items.map((each) => each.textContent), ['No value', 'Open', 'Closed', 'Lost']);
  items[1].press();
  assert.equal(events()[0].value, 'Open');
  assert.match(control('Status').textContent, /Open/);
});

test('several choices are checkboxes that send all that is ticked', () => {
  const { fieldNamed, events } = setup(panelOf(formOf([field('tags', 'choices', ['Closed'])])));
  const boxes = fieldNamed('Tags').querySelectorAll('input');
  assert.deepEqual(boxes.map((each) => each.checked), [false, true]);
  boxes[0].checked = true;
  boxes[0].fire('change');
  assert.deepEqual(events()[0].value, ['Open', 'Closed']);
});

test('a switch sends true or false', () => {
  const { control, events } = setup(panelOf(formOf([field('paid', 'yes_no', false)])));
  control('Paid').checked = true;
  control('Paid').fire('change');
  assert.deepEqual(events(), [{ event: 'set_value', place: { entry: null, column: 'paid' }, value: true }]);
});

test('a lookup is searched by name, and picking one replaces the other', async () => {
  const { control, requests, answer, fieldNamed, events, button } = setup(panelOf(formOf([field('supplier', 'lookup', { list: 'suppliers', id: 's1', shown: 'Acme' })])));
  const box = control('Supplier');
  box.focus();
  box.fire('click');
  assert.deepEqual(requests[0].request, ['lookup', 'supplier', '']);
  await answer(200, { items: [{ id: 's1', shown: 'Acme' }, { id: 's2', shown: '<b>Borden</b>' }] });
  const options = fieldNamed('Supplier').querySelectorAll('[role=option]');
  assert.deepEqual(options.map((each) => each.textContent), ['<b>Borden</b>']);
  options[0].press();
  assert.deepEqual(events(), [{ event: 'set_value', place: { entry: null, column: 'supplier' }, value: { id: 's2', shown: '<b>Borden</b>', list: 'suppliers' } }]);
  assert.ok(button('Remove <b>Borden</b>'));
  assert.equal(button('Remove Acme'), undefined);
  button('Remove <b>Borden</b>').press();
  assert.equal(events()[0].value, null);
  assert.equal(document.activeElement, box);
});

test('people can be several, and an empty answer and a failed search say different things', async () => {
  const { control, answer, fieldNamed, events, requests, key } = setup(panelOf(formOf([field('owners', 'people', [{ id: 'p1', name: 'Ann' }])])));
  const box = control('Owners');
  box.focus();
  key(box, 'ArrowDown');
  await answer(200, { people: [] });
  assert.match(fieldNamed('Owners').querySelector('.search-status').textContent, /No matches/);
  key(box, 'Enter');
  assert.equal(requests.length, 1);
  await answer(0, null);
  assert.match(fieldNamed('Owners').querySelector('.search-status').textContent, /failed/);
  key(box, 'Enter');
  await answer(200, { people: [{ id: 'p2', name: 'Bob' }] });
  key(box, 'ArrowDown');
  assert.equal(document.activeElement.textContent, 'Bob');
  document.activeElement.press();
  assert.deepEqual(events().at(-1).value, [{ id: 'p1', name: 'Ann' }, { id: 'p2', name: 'Bob' }]);
});

// A lookup with two matches, the second with the focus, and a new search on its way.
async function searching() {
  const page = setup(panelOf(formOf([field('supplier', 'lookup', null)])));
  const box = page.control('Supplier');
  const options = () => page.fieldNamed('Supplier').querySelectorAll('[role=option]');
  box.focus();
  box.fire('click');
  await page.answer(200, { items: [{ id: 's1', shown: 'Acme' }, { id: 's2', shown: 'Borden' }] });
  page.key(box, 'Enter');
  page.key(box, 'ArrowDown');
  page.key(document.activeElement, 'ArrowDown');
  assert.equal(document.activeElement, options()[1]);
  return { ...page, box, options };
}

test('a match keeps the focus when new matches arrive that hold it', async () => {
  const { answer, options, events } = await searching();
  const focused = options()[1];
  await answer(200, { items: [{ id: 's2', shown: 'Borden BV' }, { id: 's3', shown: 'Cole' }] });
  assert.equal(document.activeElement, focused);
  assert.deepEqual(options().map((each) => each.textContent), ['Borden BV', 'Cole']);
  focused.press();
  assert.deepEqual(events()[0].value, { id: 's2', shown: 'Borden BV', list: 'suppliers' });
});

for (const [what, status, body] of [
  ['other matches', 200, { items: [{ id: 's3', shown: 'Cole' }] }],
  ['no matches', 200, { items: [] }],
  ['a failed search', 0, null],
]) {
  test(`the focus goes to the box when ${what} take its match away, and Escape closes the list only`, async () => {
    const { answer, box, key, events, fieldNamed } = await searching();
    // The focus must not pass through the page: leaving the control closes the list.
    let lost = false;
    const focused = document.activeElement;
    focused.addEventListener('blur', () => { lost = !focused.isConnected; });
    await answer(status, body);
    assert.equal(lost, false);
    assert.equal(document.activeElement, box);
    key(box, 'Escape');
    assert.equal(fieldNamed('Supplier').querySelector('.list-search-options').hidden, true);
    assert.deepEqual(events(), []);
  });
}

test('a half-typed date that is refused stays in the box, also when a new value came meanwhile', () => {
  const { control, events, show } = setup(panelOf(formOf([field('due', 'date', '2026-12-03')])));
  const input = control('Due');
  input.focus();
  input.validity = { badInput: true };
  input.fire('input');
  show(panelOf(formOf([field('due', 'date', '2026-12-24')]), { revision: 2 }));
  let written = 0;
  Object.defineProperty(input, 'value', { get: () => '', set: () => { written += 1; } });
  input.blur();
  assert.equal(events()[0].text, 'unfinished');
  assert.equal(written, 0);
});

test('a half-typed date that Ctrl+S handed over stays in the box when it is left', () => {
  const { control, events, show, key } = setup(panelOf(formOf([field('due', 'date', '2026-12-03')])));
  const input = control('Due');
  input.focus();
  input.validity = { badInput: true };
  input.fire('input');
  show(panelOf(formOf([field('due', 'date', '2026-12-24')]), { revision: 2 }));
  let written = 0;
  Object.defineProperty(input, 'value', { get: () => '', set: () => { written += 1; } });
  key(input, 's', { ctrlKey: true });
  assert.equal(events()[0].text, 'unfinished');
  assert.equal(document.activeElement, input);
  input.blur();
  assert.deepEqual(events(), []);
  assert.equal(written, 0);
});

test('long text opens large, and what is typed there is in the field at once', () => {
  const { button, control, events, body } = setup(panelOf(formOf([field('notes', 'memo', 'One')])));
  button('Open Notes large').press();
  const large = body.querySelector('dialog').querySelector('textarea');
  assert.equal(large.value, 'One');
  large.value = 'One\nTwo';
  large.fire('input');
  assert.equal(control('Notes').value, 'One\nTwo');
  assert.equal(events()[0].text, 'One\nTwo');
});

// Groups.

test('entries have a label, a handle and Remove, and a nested Add button names its entry', () => {
  const { button, all } = setup(panelOf(order(line('l1', 'Chair', 's1'), line('l2', 'Desk'))));
  assert.deepEqual(all('.entry-label').map((each) => each.textContent), ['Lines 1', 'Serial numbers 1', 'Lines 2']);
  for (const name of ['Add Lines', 'Add Serial numbers to Lines 1', 'Add Serial numbers to Lines 2', 'Lines 2', 'Remove Lines 2']) {
    assert.ok(button(name), name);
  }
  assert.match(button('Add Lines').textContent, /^Add$/);
});

test('an added entry gets the focus in its first field, and keeps it when the entry is stored', () => {
  const { button, control, events, show, screen } = setup(panelOf(order(line('l1', 'Chair'))));
  screen.entryOf = (into, key) => (into.id === 'lines' ? line(key, null) : entry(key, [field('serial', 'text')]));
  button('Add Lines').press();
  assert.deepEqual(events(), [{ event: 'add_entry', group: 'lines', parent: null }]);
  assert.equal(document.activeElement, control('Product', 1));
  button('Add Serial numbers to Lines 2').press();
  assert.deepEqual(events(), [{ event: 'add_entry', group: 'serials', parent: 'new:1' }]);
  const serial = control('Serial');
  assert.equal(document.activeElement, serial);
  const stored = structuredClone(screen.panel);
  stored.form.groups[0].entries[1].id = 'l9';
  show({ ...stored, revision: 9 });
  assert.equal(control('Serial'), serial);
  assert.equal(document.activeElement, serial);
});

test('after removing an entry the focus goes to the next, the previous, and then Add', () => {
  const { button, events } = setup(panelOf(order(line('l1', 'Chair'), line('l2', 'Desk'), line('l3', 'Lamp'))));
  button('Remove Lines 2').press();
  assert.deepEqual(events(), [{ event: 'remove_entry', key: 'l2' }]);
  assert.equal(document.activeElement, button('Remove Lines 2'));
  button('Remove Lines 2').press();
  assert.equal(document.activeElement, button('Remove Lines 1'));
  button('Remove Lines 1').press();
  assert.equal(document.activeElement, button('Add Lines'));
});

test('the arrow keys on a handle move only the entries of its own group', () => {
  const { button, events, all, key, root } = setup(panelOf(order(line('l1', 'Chair', 's1', 's2'), line('l2', 'Desk'))));
  key(button('Serial numbers 1'), 'ArrowDown');
  assert.deepEqual(events(), [{ event: 'move_entry', key: 's1', to: 1 }]);
  assert.deepEqual(all('.entry').map((each) => each.dataset.key), ['l1', 's2', 's1', 'l2']);
  assert.equal(document.activeElement, button('Serial numbers 2'));
  assert.equal(root.querySelector('.form-live').textContent, 'Serial numbers 2, position 2 of 2');
  key(button('Lines 1'), 'End');
  assert.deepEqual(events(), [{ event: 'move_entry', key: 'l1', to: 1 }]);
});

test('a group that does not repeat has its fields at the item’s place, and no buttons', () => {
  const { type, events, button, all } = setup(panelOf(formOf([], [
    group('delivery', 'Delivery', [entry('new:1', [field('address', 'text', 'Here')], [serials('new:1')])], false),
  ])));
  type('Address', 'There');
  assert.deepEqual(events()[0].place, { entry: null, column: 'address' });
  assert.equal(all('.entry-label').length, 0);
  assert.equal(button('Add Delivery'), undefined);
  button('Add Serial numbers').press();
  assert.deepEqual(events(), [{ event: 'add_entry', group: 'serials', parent: 'new:1' }]);
});

test('a read-only field shows its value with a lock', () => {
  const { fieldNamed } = setup(panelOf(formOf([field('number', 'text', 'PO-2001', { read_only: true }), field('code', 'text', null, { read_only: true })])));
  assert.equal(fieldNamed('Number').querySelectorAll('input').length, 0);
  assert.equal(fieldNamed('Number').querySelector('.field-value').textContent, 'PO-2001');
  assert.ok(fieldNamed('Number').querySelector('.field-lock'));
  assert.equal(fieldNamed('Code').querySelector('.field-value').textContent, '—');
});

test('a read-only panel shows values only', () => {
  const { all, button } = setup(panelOf(order(line('l1', 'Chair', 's1')), { read_only: true, heading: 'Item' }));
  assert.deepEqual(all('.field-value').map((each) => each.textContent), ['Acme', 'Chair', 'S-s1']);
  assert.equal(all('input').length, 0);
  assert.equal(all('.field-lock').length, 0);
  for (const name of ['Save', 'Cancel', 'Add Lines', 'Lines 1', 'Remove Lines 1']) assert.equal(button(name), undefined, name);
  assert.ok(button('Close'));
});

test('what was typed stays readable when the panel becomes read-only', async () => {
  const { show, fieldNamed } = setup(panelOf(formOf([field('amount', 'number', '1')])));
  show(panelOf(formOf([field('amount', 'number', 'abc', {}, 'Enter a decimal number.')]), { read_only: true }));
  await settle();
  assert.equal(fieldNamed('Amount').querySelector('.field-value').textContent, 'abc');
});

test('what a type change left to correct stands under its field, and goes when the flag does', () => {
  const panel = panelOf(formOf([field('title', 'text', 'Chairs'), field('amount', 'currency', null)]), {
    flags: [{ column: 'amount', text: 'The old value ‘n/a’ could not become Currency. Enter a value.' }],
  });
  const { fieldNamed, show, all, control } = setup(panel);
  assert.equal(control('Amount').getAttribute('aria-describedby'), fieldNamed('Amount').querySelector('.field-note').id);
  assert.equal(fieldNamed('Amount').querySelector('.field-note').textContent, 'The old value ‘n/a’ could not become Currency. Enter a value.');
  assert.equal(fieldNamed('Title').querySelector('.field-note'), null);
  show({ ...panel, flags: [] });
  assert.equal(all('.field-note').length, 0);
  assert.equal(control('Amount').hasAttribute('aria-describedby'), false);
});