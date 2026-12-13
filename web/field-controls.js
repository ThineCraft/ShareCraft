// The controls of the item panel's form, one for each kind of field. A control shows a value and hands
// over what the person makes of it; whether that can be used is for Rust to say.

import { choiceBadge } from './choice-badge.js';
import { h } from './common.js';
import { reasonLine } from './dialog-fields.js';
import { dialogShell, openDialog } from './flex-dialog.js';
import { keyed } from './keyed.js';
import { dateTimeInput, dateTimeValue } from './list-values.js';
import { buttonKey, setupMenu } from './menu.js';
import { nameSearch } from './name-search.js';
import { icon } from './table-icons.js';

/** Which control a column gets. `fixed` says that the value is only shown. */
export function controlKind({ kind }, fixed = false) {
  if (fixed) return 'value';
  switch (kind.kind) {
    case 'text':
      return kind.multiline ? 'memo' : 'text';
    case 'number':
    case 'currency':
      return 'number';
    case 'date':
      return kind.time ? 'moment' : 'date';
    case 'yes_no':
      return 'switch';
    case 'choice':
      return kind.multiple ? 'choices' : 'choice';
    case 'person':
    case 'lookup':
      return 'search';
    default:
      // A kind this page doesn't know yet is shown and left alone.
      return 'value';
  }
}

/**
 * The moment that `text`, from a date and time box, stands for in `timeZone`, or the text itself when
 * it is none. `drawn` is `{ value, text }`: the stored moment and how the box showed it. A box that was
 * left alone gives exactly the stored moment, whose seconds or place in a repeated hour it may not show.
 */
export function momentText(text, drawn, timeZone) {
  if (text === drawn.text) return drawn.value ?? '';
  return dateTimeValue(text, timeZone) ?? text;
}

/**
 * Makes the control of kind `type` for `column`. `ids` are `{ control, label }`: the id the control gets
 * and the id of the element with the field's name. `typed(text)` takes what was typed and `picked(value)`
 * a value chosen. `format`, `source` and `timeZone` are the panel's.
 *
 * Returns `{ element, target, show(value) }`, and where it applies `commit()`, `unfinished()`, `fit()`,
 * `say(reason)` and `dispose()`. `target` takes the focus and the reason a value was refused. `show`
 * leaves a control alone that shows the value already or is being typed in. `commit` hands over what was
 * not handed over while typing, and `unfinished` says whether there is any. `fit` sizes the control once
 * it is on the page, and `dispose` closes what it has open.
 */
export function makeControl(type, options) {
  return MAKERS[type](options);
}

const MAKERS = {
  value: shownValue,
  text: (options) => typedControl(options, lineInput(options, { type: 'text' })),
  number: numberControl,
  date: (options) => typedControl(options, lineInput(options, { type: 'date' })),
  moment: momentControl,
  memo: memoControl,
  switch: switchControl,
  choice: choiceControl,
  choices: choicesControl,
  search: searchControl,
};

function lineInput({ ids }, attributes) {
  return h('input', { id: ids.control, autocomplete: 'off', ...attributes });
}

// Anything typed: the text goes to Rust with every change. `parse` makes the text to hand over from what
// is in the box, and `write` puts a value in it.
function typedControl({ typed }, input, {
  element = input,
  parse = (text) => text,
  write = (value) => {
    input.value = String(value ?? '');
  },
  drawn = () => {},
} = {}) {
  // A date typed in part reads as empty. This text is refused, where empty would clear the value.
  const read = () => (input.validity?.badInput ? 'unfinished' : parse(input.value));
  // The text Rust has.
  let given = read();
  // Whether the person typed here since coming to the box, and the value that had to wait for that.
  let typing = false;
  let waiting = null;

  function put(value) {
    write(value);
    given = read();
    drawn();
  }

  // Returns whether there was something to hand over.
  function commit() {
    const text = read();
    if (text === given) return false;
    given = text;
    // What is handed over is newer than the value that waited.
    waiting = null;
    typed(text);
    return true;
  }

  input.addEventListener('input', () => {
    typing = true;
    waiting = null;
    drawn();
    // While a date is being typed it is no date yet. It is handed over when the person goes on.
    if (!input.validity?.badInput) commit();
  });
  input.addEventListener('blur', () => {
    // In another window the page keeps its active element: the person is still typing.
    if (!input.isConnected || document.activeElement === input) return;
    typing = false;
    if (!commit() && waiting) put(waiting.value);
    waiting = null;
  });

  return {
    element,
    target: input,
    commit,
    unfinished: () => read() !== given,
    show(value) {
      if (read() === String(value ?? '')) waiting = null;
      else if (typing && document.activeElement === input) waiting = { value };
      else put(value);
    },
  };
}

function numberControl(options) {
  const input = lineInput(options, { type: 'text', inputmode: 'decimal' });
  const { kind } = options.column;
  if (kind.kind !== 'currency') return typedControl(options, input);
  const code = h('span', { id: `${options.ids.control}-code`, class: 'currency-code' }, kind.code);
  // The currency belongs to the name of the box, as its description is for the reason.
  input.setAttribute('aria-labelledby', `${options.ids.label} ${code.id}`);
  return typedControl(options, input, { element: h('div', { class: 'control-line' }, input, code) });
}

function momentControl(options) {
  const { timeZone } = options;
  const input = lineInput(options, { type: 'datetime-local', step: '1' });
  let stored = { value: null, text: '' };
  return typedControl(options, input, {
    parse: (text) => momentText(text, stored, timeZone),
    write(value) {
      input.value = dateTimeInput(value, timeZone);
      // Read back, as the browser writes a time its own way.
      stored = { value, text: input.value };
    },
  });
}

// Whether the browser makes a text box as high as its text.
const growsByItself = () => globalThis.CSS?.supports?.('field-sizing', 'content') ?? true;

function memoControl(options) {
  const { column, ids } = options;
  const input = h('textarea', { id: ids.control, class: 'short memo', rows: '3' });
  const opener = h('button', {
    type: 'button', class: 'panel-icon open-large', 'aria-label': `Open ${column.name} large`, title: 'Open large', 'aria-haspopup': 'dialog',
  }, icon('large'));
  const fit = () => {
    if (growsByItself()) return;
    input.style.height = 'auto';
    input.style.height = `${input.scrollHeight + 2}px`;
  };
  const control = typedControl(options, input, {
    element: h('div', { class: 'control-line' }, input, opener),
    drawn: fit,
  });

  let large = null;
  let reason = null;
  opener.addEventListener('click', () => {
    const box = h('textarea', { class: 'short memo-large', 'aria-label': column.name });
    box.value = input.value;
    const line = reasonLine(box);
    line.say(reason);
    const done = h('button', { type: 'button' }, 'Done');
    const dialog = dialogShell(column.name, box, line.line, h('div', { class: 'row end' }, done));
    // What is typed here is in the form at once, so closing the dialog any way keeps it.
    box.addEventListener('input', () => {
      input.value = box.value;
      fit();
      control.commit();
    });
    done.addEventListener('click', () => dialog.close());
    dialog.addEventListener('keydown', (event) => {
      // The panel hears the same press and saves.
      if (isSave(event)) dialog.close();
    });
    large = { dialog, say: line.say };
    openDialog(dialog, opener, null, () => {
      large = null;
    });
    box.focus();
  });

  return {
    ...control,
    fit,
    say(text) {
      reason = text;
      large?.say(text);
    },
    dispose: () => large?.dialog.close(),
  };
}

/** Whether a key press is Ctrl+S, or Command+S on a Mac. */
export const isSave = (event) => (event.ctrlKey || event.metaKey) && !event.altKey && !event.shiftKey
  && event.key.toLowerCase() === 's';

function switchControl({ ids, picked }) {
  const input = h('input', { id: ids.control, type: 'checkbox', role: 'switch' });
  input.addEventListener('change', () => picked(input.checked));
  return {
    element: input,
    target: input,
    show(value) {
      input.checked = value === true;
    },
  };
}

// The values a choice field offers, and those it holds that are no longer offered, so that the person
// sees them and can take them out.
function offered(kind, held) {
  const values = kind.choices.map((choice) => choice.value);
  return [...values, ...held.filter((value) => !values.includes(value))];
}

function choiceControl({ column: { name, kind }, ids, picked }) {
  let current = null;
  const shown = h('span', { class: 'choice-shown' });
  const button = h('button', { id: ids.control, type: 'button', class: 'choice-button', 'aria-labelledby': `${ids.label} ${ids.control}` },
    shown, icon('open'));
  const menu = h('ul', { id: `${ids.control}-menu`, class: 'menu choice-menu', 'aria-label': name });

  function draw() {
    shown.replaceChildren(current === null ? h('span', { class: 'no-value' }, 'No value') : choiceBadge(kind, current));
  }

  // The list is filled when it opens: a long form has many of these.
  function fill() {
    if (!menu.hidden) return;
    const values = [null, ...offered(kind, current === null ? [] : [current])];
    menu.replaceChildren(...values.map((value) => {
      const item = h('button', { type: 'button', role: 'menuitemradio', 'aria-checked': String(value === current) },
        h('span', { class: 'radio-dot', 'aria-hidden': 'true' }),
        value === null ? h('span', { class: 'no-value' }, 'No value') : choiceBadge(kind, value));
      item.addEventListener('click', () => {
        list.close(true);
        if (value === current) return;
        current = value;
        draw();
        picked(value);
      });
      return h('li', { role: 'none' }, item);
    }));
  }
  const toChecked = () => {
    if (!menu.hidden) menu.querySelector('[aria-checked=true]')?.focus();
  };
  // Filled before the menu opens, and the value it has takes the focus after.
  button.addEventListener('click', fill);
  button.addEventListener('keydown', (event) => {
    if (buttonKey(event.key)) fill();
  });
  const list = setupMenu(button, menu);
  button.addEventListener('click', toChecked);
  button.addEventListener('keydown', toChecked);

  draw();
  return {
    element: h('div', { class: 'menu-wrap' }, button, menu),
    target: button,
    dispose: () => list.close(false),
    show(value) {
      if ((value ?? null) === current) return;
      current = value ?? null;
      draw();
    },
  };
}

function choicesControl({ column: { kind }, ids, picked }) {
  const boxes = h('fieldset', { id: ids.control, class: 'choice-set compact', 'aria-labelledby': ids.label });
  let drawn = [];
  const read = () => drawn.filter((_, index) => boxes.children[index].firstElementChild.checked);

  function show(value) {
    const held = value ?? [];
    drawn = offered(kind, held);
    keyed(boxes, drawn.map((key) => ({ key })), ({ key }) => {
      const box = h('input', { type: 'checkbox' });
      box.addEventListener('change', () => picked(read()));
      return h('label', { class: 'check' }, box, choiceBadge(kind, key));
    }, (label, { key }) => {
      label.firstElementChild.checked = held.includes(key);
    });
  }

  show([]);
  return {
    element: boxes,
    target: boxes,
    focus: () => boxes.querySelector('input')?.focus(),
    show,
  };
}

function searchControl({ column: { id, name, kind }, ids, source, picked }) {
  const lookup = kind.kind === 'lookup';
  const { element, input, show } = nameSearch({
    name,
    shown: lookup ? 'shown' : 'name',
    multiple: Boolean(kind.multiple),
    async find(text) {
      const { status, body } = await (lookup ? source.lookup(id, text) : source.people(id, text));
      if (status !== 200) return null;
      return lookup ? body.items.map((item) => ({ ...item, list: kind.list })) : body.people;
    },
    change: picked,
    input: { id: ids.control },
  });
  return { element, target: input, show };
}

function shownValue({ column, format }) {
  const element = h('div', { class: 'field-value', tabindex: '-1' });
  return {
    element,
    target: element,
    show(value) {
      const { kind } = column;
      const badges = kind.kind === 'choice' ? [value ?? []].flat() : [];
      element.replaceChildren(...(badges.length > 0
        ? badges.map((text) => choiceBadge(kind, text))
        : [valueText(column, value, format)]));
    },
  };
}

// A value as text. One that was refused while it was typed can't be formatted, and is shown as it is.
function valueText(column, value, format) {
  const { kind } = column.kind;
  const number = kind === 'number' || kind === 'currency';
  if (number && value !== null && Number.isNaN(Number(value))) return String(value);
  return format.text(column, value) || (typeof value === 'string' && value) || '—';
}
