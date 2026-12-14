import test from 'node:test';
import assert from 'node:assert/strict';
import { h } from './common.js';
import { createCellEditor } from './cell-editor.js';
import { standInPage } from './page-stand-in.test.mjs';

const kinds = {
  text: { kind: 'text', multiline: false, max_length: 255 },
  number: { kind: 'number' },
  date: { kind: 'date', time: false },
  yes_no: { kind: 'yes_no', default: false },
  choice: { kind: 'choice', multiple: false, choices: [{ value: 'Open' }, { value: 'Closed' }] },
};

// An open editor of one cell that held `value`, beside a button, with the events it sent.
function setup(kind, value) {
  const { body } = standInPage();
  const td = h('td', { tabindex: '0' });
  const button = h('button');
  body.append(td, button);
  const sent = [];
  const timers = [];
  const editor = createCellEditor({ send: (event) => sent.push(event), setTimer: (fn) => timers.push(fn) });
  const column = { id: 'c', name: 'Amount', kind: kinds[kind] };
  const show = (more = {}) => editor.show(
    { row: 'r', column: 'c', value, reason: null, saving: false, ...more },
    () => ({ td, column }),
  );
  show();
  const input = td.querySelector('input, select');
  return { editor, show, sent, td, input, button, runTimers: () => timers.splice(0).forEach((fn) => fn()) };
}

const finish = (value, by) => ({ event: 'finish_cell', value, by });

test('a cell opens with its value, the focus and the control of its kind', () => {
  const text = setup('text', 'Acme');
  assert.equal(text.input.value, 'Acme');
  assert.equal(document.activeElement, text.input);
  assert.equal(text.input.getAttribute('aria-label'), 'Edit Amount');
  const number = setup('number', '12.50');
  assert.equal(number.input.value, '12.50');
  assert.equal(number.input.getAttribute('inputmode'), 'decimal');
  assert.equal(setup('date', '2026-12-03').input.getAttribute('type'), 'date');
  assert.equal(setup('text', null).input.value, '');
});

test('a yes/no cell sends true, false or null, and a choice cell its choice or null', () => {
  const pick = (kind, value, label) => {
    const { input, sent } = setup(kind, value);
    assert.equal(input.tagName, 'SELECT');
    input.value = input.children.find((option) => option.textContent === label).getAttribute('value');
    input.fire('keydown', { key: 'Enter' });
    return sent[0].value;
  };
  assert.equal(pick('yes_no', null, 'Yes'), true);
  assert.equal(pick('yes_no', true, 'No'), false);
  assert.equal(pick('yes_no', true, 'No value'), null);
  assert.equal(pick('choice', null, 'Closed'), 'Closed');
  assert.equal(pick('choice', 'Open', 'No value'), null);
});

test('a choice that is no longer offered stays chosen until the person changes it', () => {
  const { input, sent } = setup('choice', 'Retired');
  input.fire('keydown', { key: 'Enter' });
  assert.deepEqual(sent, [finish('Retired', 'enter')]);
});

test('Enter saves, Escape cancels, and leaving saves', () => {
  const { input, sent, button } = setup('text', 'Acme');
  input.value = 'Acme 2';
  assert.equal(input.fire('keydown', { key: 'Enter' }).defaultPrevented, true);
  assert.equal(input.fire('keydown', { key: 'Escape' }).defaultPrevented, true);
  button.focus();
  assert.deepEqual(sent, [finish('Acme 2', 'enter'), { event: 'cancel_cell' }, finish('Acme 2', 'leave')]);
});

test('an Enter held down, or one that picks a suggestion of an input method, does not save', () => {
  const { input, sent } = setup('text', 'Acme');
  input.fire('keydown', { key: 'Enter', repeat: true });
  input.fire('keydown', { key: 'Enter', isComposing: true });
  assert.deepEqual(sent, []);
});

test('switching to another window does not leave the cell', () => {
  const { input, sent } = setup('text', 'Acme');
  // The browser sends blur, but the input stays the page's active element.
  input.fire('blur');
  assert.deepEqual(sent, []);
});

test('a half-typed date is refused, not saved as empty', () => {
  const { input, sent } = setup('date', '2026-12-03');
  input.value = '';
  input.validity = { badInput: true };
  input.fire('keydown', { key: 'Enter' });
  assert.notEqual(sent[0].value, '');
  assert.equal(typeof sent[0].value, 'string');
});

test('after the same refusal twice, with no redraw, leaving still saves', () => {
  const { input, sent, show, button } = setup('number', '1');
  input.value = 'abc';
  input.fire('keydown', { key: 'Enter' });
  show({ reason: 'Enter a decimal number.' });
  input.value = 'abcd';
  // The same refusal again: Rust sends no screen, so nothing is drawn.
  input.fire('keydown', { key: 'Enter' });
  input.value = '12';
  button.focus();
  assert.deepEqual(sent.at(-1), finish('12', 'leave'));
});

test('a redraw leaves the typed text alone and shows the reason beside it', () => {
  const { input, show, td } = setup('number', '1');
  input.value = 'abc';
  show({ reason: 'Enter a decimal number.' });
  assert.equal(td.querySelector('input'), input);
  assert.equal(input.value, 'abc');
  const reason = td.querySelector('.cell-reason');
  assert.equal(reason.textContent, 'Enter a decimal number.');
  assert.equal(input.getAttribute('aria-describedby'), reason.getAttribute('id'));
  assert.equal(input.getAttribute('aria-invalid'), 'true');
  show();
  assert.equal(reason.hidden, true);
  assert.equal(input.hasAttribute('aria-describedby'), false);
});

test('while it is being saved a cell takes no input and sends nothing', () => {
  const { input, show, sent, button, editor } = setup('text', 'Acme');
  show({ saving: true });
  assert.equal(input.readOnly, true);
  input.fire('keydown', { key: 'Enter' });
  button.focus();
  assert.deepEqual(sent, []);
  assert.equal(editor.state(), null);
  assert.equal(editor.leave(), null);
});

test('a select being saved keeps the focus and its value', () => {
  const { input, show } = setup('choice', 'Open');
  show({ saving: true });
  assert.equal(document.activeElement, input);
  assert.equal(input.fire('mousedown').defaultPrevented, true);
  assert.equal(input.fire('keydown', { key: 'ArrowDown' }).defaultPrevented, true);
  assert.equal(input.fire('keydown', { key: 'Tab' }).defaultPrevented, false);
});

test('the state says whether the text changed, and leave() hands a value over once', () => {
  const { input, editor, show } = setup('text', 'Acme');
  assert.deepEqual(editor.state(), { row: 'r', column: 'c', name: 'Amount', changed: false, refused: false });
  input.value = 'Acme 2';
  assert.equal(editor.state().changed, true);
  assert.deepEqual(editor.leave(), finish('Acme 2', 'leave'));
  assert.equal(editor.leave(), null);
  show({ reason: 'No.' });
  assert.equal(editor.state().refused, true);
  assert.equal(editor.leave(), null, 'a refused value is not sent again by itself');
  input.value = 'Acme 3';
  assert.deepEqual(editor.leave(), finish('Acme 3', 'leave'));
});

test('a press elsewhere saves when it ends, so what it presses does not move under it', () => {
  const { input, sent, button, runTimers } = setup('text', 'Acme');
  input.value = 'Acme 2';
  button.pressDown();
  assert.deepEqual(sent, []);
  button.pressUp();
  runTimers();
  assert.deepEqual(sent, [finish('Acme 2', 'leave')]);
});

test('a press whose click already finished the cell does not save twice', () => {
  const { input, sent, button, runTimers, editor } = setup('text', 'Acme');
  input.value = 'Acme 2';
  button.pressDown();
  button.pressUp();
  assert.deepEqual(editor.leave(), finish('Acme 2', 'leave'));
  runTimers();
  assert.deepEqual(sent, []);
});

test('a value picked in a list that swallowed the release is saved once on leaving', () => {
  for (const swallow of [
    // Tab comes next, and goes on to the next control.
    (input) => input.fire('keydown', { key: 'Tab' }),
    // The list says that another value was picked, and the next control takes the focus by itself.
    (input) => input.fire('change'),
  ]) {
    const { input, sent, button, runTimers } = setup('choice', 'Open');
    input.pressDown();
    input.value = '2';
    swallow(input);
    button.focus();
    runTimers();
    assert.deepEqual(sent, [finish('Closed', 'leave')]);
  }
});

test('a tap elsewhere saves after its click, though the focus moves once the finger is up', () => {
  const { input, sent, button, runTimers } = setup('text', 'Acme');
  input.value = 'Acme 2';
  button.fire('pointerdown');
  button.fire('pointerup');
  runTimers();
  button.mouseDown();
  assert.deepEqual(sent, []);
  button.mouseUp();
  assert.deepEqual(sent, []);
  runTimers();
  assert.deepEqual(sent, [finish('Acme 2', 'leave')]);
});

test('an Escape that closes the suggestions of an input method does not cancel the cell', () => {
  const { input, sent } = setup('text', 'Acme');
  assert.equal(input.fire('keydown', { key: 'Escape', isComposing: true }).defaultPrevented, false);
  assert.deepEqual(sent, []);
});

test('closing takes the editor away without saving', () => {
  const { editor, sent, td } = setup('text', 'Acme');
  editor.closeUnless({ row: 'r', column: 'c' });
  assert.equal(editor.holds(td), true);
  editor.closeUnless(null);
  assert.equal(editor.holds(td), false);
  assert.equal(td.children.length, 0);
  assert.equal(td.hasAttribute('data-editing'), false);
  assert.equal(editor.state(), null);
  assert.deepEqual(sent, []);
});
