// What the tests of the item panel share: forms as Rust gives them, and the panel on a real port with a
// pretend client that edits its form the way Rust does. This file holds no tests of its own; its name
// keeps it out of the package.

import { h } from './common.js';
import { create } from './item-panel.js';
import { standInPage } from './page-stand-in.test.mjs';
import { createPort } from './table-port.js';

export const settle = () => new Promise((resolve) => setImmediate(resolve));

const CHOICES = [{ value: 'Open', colour: '#0a0' }, { value: 'Closed', colour: null }];
export const KINDS = {
  text: { kind: 'text', multiline: false, max_length: 20 },
  memo: { kind: 'text', multiline: true, max_length: 500 },
  number: { kind: 'number', decimals: 2, min: null, max: null },
  currency: { kind: 'currency', code: 'EUR', decimals: 2 },
  date: { kind: 'date', time: false },
  moment: { kind: 'date', time: true },
  yes_no: { kind: 'yes_no', default: false },
  choice: { kind: 'choice', multiple: false, choices: CHOICES },
  choices: { kind: 'choice', multiple: true, choices: CHOICES },
  person: { kind: 'person', multiple: false, groups: false },
  people: { kind: 'person', multiple: true, groups: false },
  lookup: { kind: 'lookup', list: 'suppliers', shown: 'name' },
};

/** A field of a form. `id` is its column and, with a capital, its name. */
export const field = (id, kind, value = null, uses = {}, error = null) => ({
  column: { id, name: id[0].toUpperCase() + id.slice(1), kind: KINDS[kind] },
  uses: { required: false, hidden: false, read_only: false, default: null, ...uses },
  value,
  error,
});
export const entry = (key, fields, groups = []) => ({ key, id: key.startsWith('new:') ? null : key, fields, groups });
export const group = (id, name, entries, repeating = true) => ({ id, name, repeating, entries });
export const formOf = (fields, groups = []) => ({ id: 'a', version: 'v1', fields, groups });
export const panelOf = (form, more = {}) => ({
  row: 'a', heading: 'Edit item', title: 'PO-2001', form, read_only: false, saving: false, dirty: false,
  message: null, conflict: null, revision: 1, ...more,
});

// The entries and fields of a form, at any depth.
function* entriesIn(groups) {
  for (const each of groups) {
    for (const one of each.entries) {
      yield { group: each, one };
      yield* entriesIn(one.groups);
    }
  }
}

export function fieldAt(form, { entry: key, column }) {
  const inScope = ({ fields, groups }) => fields.find((each) => each.column.id === column)
    ?? groups.filter((each) => !each.repeating).map((each) => inScope(each.entries[0])).find(Boolean);
  return inScope(key === null ? form : [...entriesIn(form.groups)].find(({ one }) => one.key === key).one);
}

// Changes the form as Rust does for the events that edit it.
function edit(event, screen) {
  const { panel } = screen;
  if (!panel?.form) return;
  const found = (key) => [...entriesIn(panel.form.groups)].find(({ one }) => one.key === key);
  if (event.event === 'set_typed' || event.event === 'set_value') {
    const at = fieldAt(panel.form, event.place);
    at.value = event.event === 'set_typed' ? event.text || null : event.value;
    at.error = at.uses.required && !at.value ? 'This value is required.' : null;
    panel.dirty = true;
  } else if (event.event === 'add_entry') {
    const holder = event.parent === null ? panel.form : found(event.parent).one;
    const into = holder.groups.find((each) => each.id === event.group);
    screen.added = (screen.added ?? 0) + 1;
    into.entries.push(screen.entryOf(into, `new:${screen.added}`));
    panel.revision += 1;
  } else if (event.event === 'move_entry') {
    const { entries } = found(event.key).group;
    entries.splice(event.to, 0, ...entries.splice(entries.findIndex((each) => each.key === event.key), 1));
    panel.revision += 1;
  } else if (event.event === 'remove_entry') {
    const { entries } = found(event.key).group;
    entries.splice(entries.findIndex((each) => each.key === event.key), 1);
    panel.revision += 1;
  }
}

/**
 * The panel of a list page. `panel` is what is open at the start. `client(event, screen)` does what Rust
 * does beyond editing the form: it may change `screen.panel` and returns the effects. What is searched
 * or sent waits in `requests`. `cell` is the open cell of the table, and the other `options` take the
 * place of what the panel is created with.
 */
export function setup(panel = null, client = () => [], { cell = { state: () => null, leave: () => null }, ...options } = {}) {
  const { body } = standInPage();
  const rowButton = h('button', { type: 'button' }, '1');
  const newButton = h('button', { type: 'button' }, 'New item');
  const rows = h('div', { tabindex: '-1' });
  const page = h('div', { class: 'page' }, newButton, rowButton, rows);
  const root = h('div');
  body.append(page, root);
  const seen = [];
  const said = [];
  const requests = [];
  const asked = (request) => new Promise((resolve) => requests.push({ request, resolve }));
  const screen = { panel: null, entryOf: () => entry('new:0', []) };
  const narrow = { matches: false, addEventListener: (_, run) => { narrow.changed = run; } };
  const stored = new Map();
  // What was called of the two other views, and whether the last one read still holds what it read.
  const views = { history: [], bin: [], filled: false };
  const viewOf = (name) => (parts) => {
    views[`${name}Parts`] = parts;
    const read = (how) => () => {
      views[name].push(how);
      views.filled = true;
    };
    const clear = () => {
      views.filled = false;
    };
    return { open: read('open'), reload: read('reload'), clear };
  };
  const part = create({
    root,
    send: (event, sending) => port.send(event, sending),
    format: { text: (column, value) => String(value ?? '') },
    source: {
      people: (column, text) => asked(['people', column, text]),
      lookup: (column, text) => asked(['lookup', column, text]),
    },
    timeZone: 'Europe/Amsterdam',
    typeName: 'Purchase order',
    can: { add: true, edit: true, delete: true },
    history: viewOf('history'),
    bin: viewOf('bin'),
    hooks: {
      say: (text) => said.push(text),
      focusRow: (row) => {
        if (row !== 'a' || !rowButton.isConnected) return false;
        rowButton.focus();
        return true;
      },
      focusRows: () => rows.focus(),
    },
    storage: { getItem: (key) => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value), removeItem: (key) => stored.delete(key) },
    narrow,
    ...options,
  });
  const port = createPort({
    client: {
      handle(text) {
        const { new_id: _, ...event } = JSON.parse(text);
        seen.push(event);
        edit(event, screen);
        const effects = client(event, screen) ?? [];
        return JSON.stringify({ screen: { panel: screen.panel }, effects });
      },
    },
    source: { send: (request) => asked(request) },
    draw: (drawn) => part.draw(drawn),
    cell,
    hooks: { say: (text) => said.push(text), ask: () => part.askDiscard(), focus: part.focus },
    newId: () => 'fresh',
  });
  // Shows `next` as the panel. A test works with the copy it returns, which is the client's own.
  const show = (next) => {
    screen.panel = next;
    part.draw(JSON.parse(JSON.stringify({ panel: next })));
  };
  const all = (selector) => root.querySelectorAll(selector);
  const button = (name, within = body) => within.querySelectorAll('button')
    .find((each) => (each.getAttribute('aria-label') ?? each.textContent) === name && !each.closest('[hidden]'));
  // The field called `name`, the `nth` of that name, and the control in it.
  const fieldNamed = (name, nth = 0) => all('.panel-field')
    .filter((each) => each.querySelector('.field-name').textContent === name)[nth];
  const control = (name, nth = 0) => fieldNamed(name, nth)
    .querySelectorAll('input, textarea, button')
    .find((each) => !each.classList.contains('open-large'));
  if (panel) show(panel);
  return {
    body, root, page, part, screen, seen, said, requests, narrow, stored, views, rowButton, newButton, rows, show, all, button, fieldNamed, control,
    send: (event) => port.send(event),
    type(name, text, nth = 0) {
      const input = control(name, nth);
      input.value = text;
      input.fire('input');
      return input;
    },
    key: (target, key, more = {}) => target.fire('keydown', { key, ...more }),
    events: () => seen.splice(0),
    async answer(status, answer) {
      requests.shift().resolve({ status, body: answer });
      await settle();
    },
  };
}
