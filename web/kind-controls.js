// The controls that choose a column's kind and its settings, shared by the types page (new column,
// edit column) and the list page (add field, change kind), so both ask the same questions. The choice
// editor records which old choice each row came from, so a rename is sent as a rename (D-ruling 59).

import { h } from './common.js';
import { choiceProblem, choiceRenames, currencyCodeProblem } from './types-ui.js';

/** The kinds the list page offers, as `[name, label]`. */
export const KIND_CHOICES = [
  ['text', 'Text'],
  ['number', 'Number'],
  ['currency', 'Currency'],
  ['date', 'Date'],
  ['date_time', 'Date and time'],
  ['yes_no', 'Yes or no'],
  ['choice', 'Choice'],
];

/** Every kind, for the types page. */
export const ALL_KIND_CHOICES = [...KIND_CHOICES, ['person', 'Person'], ['lookup', 'Lookup']];

/** The column kind for a name of `KIND_CHOICES`, with the settings that kind asks for. */
export function kindFromChoice(name, { code = 'USD', choices = '', multiple = false } = {}) {
  switch (name) {
    case 'number':
      return { kind: 'number', decimals: null, min: null, max: null };
    case 'currency':
      return { kind: 'currency', code: String(code).trim().toUpperCase(), decimals: 2 };
    case 'date':
      return { kind: 'date', time: false };
    case 'date_time':
      return { kind: 'date', time: true };
    case 'yes_no':
      return { kind: 'yes_no', default: false };
    case 'choice':
      return {
        kind: 'choice',
        choices: String(choices).split(/\r?\n/).map((line) => line.trim()).filter(Boolean).map((value) => ({ value, colour: null })),
        multiple: Boolean(multiple),
      };
    case 'person':
      return { kind: 'person', multiple: false, groups: false };
    case 'lookup':
      return { kind: 'lookup', list: '', shown: '' };
    default:
      return { kind: 'text', multiline: false, max_length: 255 };
  }
}

/** The name in `ALL_KIND_CHOICES` of a column kind. */
export function choiceNameOf(kind) {
  if (kind?.kind === 'date') return kind.time ? 'date_time' : 'date';
  return ALL_KIND_CHOICES.some(([name]) => name === kind?.kind) ? kind.kind : 'text';
}

let lastId = 0;
const uid = (name) => `kind-${name}-${(lastId += 1)}`;

/** A labelled text box: `{ node, input }`. */
export function textControl(label, value = '', attributes = {}) {
  const id = uid('text');
  const input = h('input', { type: 'text', id, autocomplete: 'off', value: value ?? '', ...attributes });
  return { node: h('div', { class: 'field' }, h('label', { for: id }, label), input), input };
}

/** A labelled check box: `{ node, input }`. */
export function checkControl(label, checked) {
  const input = h('input', { type: 'checkbox', checked: Boolean(checked) });
  return { node: h('label', { class: 'check' }, input, ` ${label}`), input };
}

/** A labelled drop-down of `[value, text]` options: `{ node, select }`. */
export function selectControl(label, options, value) {
  const id = uid('select');
  const select = h('select', { id }, ...options.map(([name, text]) => h('option', { value: name, selected: name === value }, text)));
  return { node: h('div', { class: 'field' }, h('label', { for: id }, label), select), select };
}

function numberControl(label, value, attributes) {
  const id = uid('number');
  const input = h('input', { type: 'number', id, value: value ?? '', ...attributes });
  return { node: h('div', { class: 'field' }, h('label', { for: id }, label), input), input };
}

/**
 * The editor of a choice column's choices: one row each with a name and a colour, and buttons to move
 * and remove it, so it works without dragging. `choices` are the column's choices before the edit; the
 * rows remember which of them they came from. `read()` gives `{ value: {choices, renames} }` or
 * `{ error }`.
 */
export function choiceEditor(choices) {
  const originals = (choices ?? []).map((choice) => choice.value);
  let count = 0;
  const rows = (choices ?? []).map((choice) => ({ key: (count += 1), from: choice.value, value: choice.value, colour: choice.colour ?? '' }));
  const list = h('ul', { class: 'list', 'aria-label': 'Choices' });
  const add = h('button', { type: 'button', class: 'plain small' }, 'Add a choice');
  const node = h('fieldset', { class: 'choice-editor' },
    h('legend', {}, 'Choices'),
    list, add,
    h('small', { class: 'meta' }, 'Renaming a choice keeps the items that use it. A removed choice is flagged on the items that use it.'));

  const draw = (focusKey = null) => {
    list.replaceChildren(...rows.map((row, index) => {
      const input = h('input', { type: 'text', 'aria-label': `Choice ${index + 1}`, maxlength: '100', autocomplete: 'off', value: row.value });
      input.addEventListener('input', () => { row.value = input.value; });
      const colour = h('input', { type: 'text', 'aria-label': `Colour of choice ${index + 1} (optional)`, placeholder: 'Colour, e.g. #b42318', maxlength: '32', autocomplete: 'off', value: row.colour });
      colour.addEventListener('input', () => { row.colour = colour.value; });
      const control = (text, label, action, disabled, className = 'plain small') => {
        const button = h('button', { type: 'button', class: className, 'aria-label': label, disabled, 'data-key': `${row.key} ${action}` }, text);
        button.addEventListener('click', () => act(row, action));
        return button;
      };
      return h('li', { 'data-row': row.key },
        h('span', { class: 'grow' }, input, colour),
        h('span', { class: 'actions' },
          control('Up', `Move choice ${index + 1} up`, 'up', index === 0),
          control('Down', `Move choice ${index + 1} down`, 'down', index === rows.length - 1),
          control('Remove', `Remove choice ${index + 1}`, 'remove', false, 'ghost danger small')));
    }));
    if (focusKey) {
      const buttons = [...list.querySelectorAll('button[data-key]')];
      let target = buttons.find((button) => button.dataset.key === focusKey);
      // A move that reached an end hands focus to the other move button.
      if (target?.disabled) target = buttons.find((button) => button.dataset.key === focusKey.replace(/ (up|down)$/, (all, way) => (way === 'up' ? ' down' : ' up')));
      (target ?? add).focus();
    }
  };
  const act = (row, action) => {
    const at = rows.indexOf(row);
    if (action === 'remove') {
      rows.splice(at, 1);
      const next = rows[at] ?? rows[at - 1];
      draw(next ? `${next.key} remove` : null);
      if (!next) add.focus();
      return;
    }
    const to = at + (action === 'up' ? -1 : 1);
    if (to < 0 || to >= rows.length) return;
    rows.splice(at, 1);
    rows.splice(to, 0, row);
    draw(`${row.key} ${action}`);
  };
  add.addEventListener('click', () => {
    count += 1;
    rows.push({ key: count, from: null, value: '', colour: '' });
    draw();
    list.lastElementChild?.querySelector('input')?.focus();
  });
  draw();
  return {
    node,
    read() {
      const entries = rows.map((row) => ({ from: row.from, value: row.value.trim(), colour: row.colour.trim() || null }));
      const problem = choiceProblem(entries);
      if (problem) return { error: problem };
      return {
        value: {
          choices: entries.map(({ value, colour }) => ({ value, colour })),
          renames: choiceRenames(originals, entries),
        },
      };
    },
  };
}

const shownTextFields = (group) => {
  if (!group || group.repeating) return [];
  return [
    ...(group.fields ?? [])
      .filter((field) => field.column?.kind?.kind === 'text')
      .map((field) => ({ id: field.column.id, name: field.column.name })),
    ...(group.groups ?? []).flatMap(shownTextFields),
  ];
};

// The target list and the text field to show of a lookup. `lookups` is `{ get(), load() }`: the lists
// known so far (or null) and a loader; the choices fill in when they arrive, keeping what was picked.
function lookupSettings(kind, lookups) {
  const listId = uid('list');
  const shownId = uid('shown');
  const target = h('select', { id: listId, required: true });
  const shown = h('select', { id: shownId, required: true });
  const fill = () => {
    const lists = lookups?.get() ?? null;
    const wanted = target.value || kind.list || '';
    target.replaceChildren(
      h('option', { value: '' }, lists === null ? 'Loading lists…' : 'Choose a list…'),
      ...(lists ?? []).map((list) => h('option', { value: list.id }, `${list.name} — ${list.siteName}`)));
    if (wanted && !(lists ?? []).some((list) => list.id === wanted)) target.append(h('option', { value: wanted }, wanted));
    target.value = wanted;
    target.disabled = lists === null;
    fillShown(shown.value || (target.value === (kind.list ?? '') ? kind.shown : ''));
  };
  const fillShown = (value) => {
    const list = (lookups?.get() ?? []).find((entry) => entry.id === target.value);
    const fields = list ? shownTextFields(list.resolved?.root) : [];
    shown.replaceChildren(
      h('option', { value: '' }, 'Choose a text field…'),
      ...fields.map((field) => h('option', { value: field.id }, field.name)));
    if (value && !fields.some((field) => field.id === value)) shown.append(h('option', { value }, value));
    shown.value = value ?? '';
    shown.disabled = lookups?.get() == null;
  };
  target.addEventListener('change', () => fillShown(''));
  fill();
  if (lookups && lookups.get() === null) lookups.load().then(fill);
  return {
    nodes: [
      h('div', { class: 'field' }, h('label', { for: listId }, 'Target list'), target),
      h('div', { class: 'field' }, h('label', { for: shownId }, 'Text field to show'), shown),
    ],
    read() {
      if (!target.value || !shown.value) return { error: 'Choose the list to look up and the text field to show.' };
      return { value: { kind: 'lookup', list: target.value.trim(), shown: shown.value.trim() } };
    },
  };
}

// The settings of one kind, starting from `kind`. `{ nodes, read }`.
function settingsFor(name, kind, lookups) {
  if (name === 'text') {
    const lines = checkControl('Several lines', kind.multiline);
    const max = numberControl('Maximum characters', kind.max_length, { min: 1, max: 65536, required: true });
    return {
      nodes: [lines.node, max.node],
      read: () => ({ value: { kind: 'text', multiline: lines.input.checked, max_length: Number.parseInt(max.input.value, 10) } }),
    };
  }
  if (name === 'number') {
    const decimals = numberControl('Decimal places (leave empty for any)', kind.decimals, { min: 0, max: 18 });
    const min = textControl('Minimum (optional)', kind.min ?? '');
    const max = textControl('Maximum (optional)', kind.max ?? '');
    const optional = (input) => (input.value.trim() === '' ? null : input.value.trim());
    return {
      nodes: [decimals.node, min.node, max.node],
      read: () => ({
        value: {
          kind: 'number',
          decimals: decimals.input.value === '' ? null : Number.parseInt(decimals.input.value, 10),
          min: optional(min.input),
          max: optional(max.input),
        },
      }),
    };
  }
  if (name === 'currency') {
    const code = textControl('Currency code', kind.code, { maxlength: '3', required: true });
    const decimals = numberControl('Decimal places', kind.decimals, { min: 0, max: 4, required: true });
    return {
      nodes: [code.node, decimals.node],
      read() {
        const made = { kind: 'currency', code: code.input.value.trim().toUpperCase(), decimals: Number.parseInt(decimals.input.value, 10) };
        const problem = currencyCodeProblem(made.code);
        return problem ? { error: problem } : { value: made };
      },
    };
  }
  if (name === 'date' || name === 'date_time') return { nodes: [], read: () => ({ value: { kind: 'date', time: name === 'date_time' } }) };
  if (name === 'yes_no') {
    const on = checkControl('On by default', kind.default);
    return { nodes: [on.node], read: () => ({ value: { kind: 'yes_no', default: on.input.checked } }) };
  }
  if (name === 'choice') {
    const editor = choiceEditor(kind.choices);
    const several = checkControl('Allow several choices', kind.multiple);
    return {
      nodes: [editor.node, several.node],
      read() {
        const made = editor.read();
        if (made.error) return made;
        return { value: { kind: 'choice', choices: made.value.choices, multiple: several.input.checked }, renames: made.value.renames };
      },
    };
  }
  if (name === 'person') {
    const several = checkControl('Allow several people', kind.multiple);
    const groups = checkControl('Allow groups too', kind.groups);
    return {
      nodes: [several.node, groups.node],
      read: () => ({ value: { kind: 'person', multiple: several.input.checked, groups: groups.input.checked } }),
    };
  }
  return lookupSettings(kind, lookups);
}

/**
 * The kind picker and the settings of the chosen kind. `kind` is the column's current kind (null for a
 * new column); `kinds` the `[name, label]` pairs offered; `lookups` is `{ get(), load() }` for lookup
 * columns. `read()` gives `{ value: kind, renames }` (renames of choices, as a map old to new or null)
 * or `{ error }`. A kind other than the current one starts from its defaults and has no renames.
 */
export function kindControls(kind, { kinds = KIND_CHOICES, lookups = null } = {}) {
  const originalName = kind ? choiceNameOf(kind) : null;
  const picker = selectControl('Kind', kinds, kinds.some(([name]) => name === originalName) ? originalName : kinds[0][0]);
  const settings = h('div', { class: 'stack-wide' });
  let current = null;
  const draw = () => {
    const name = picker.select.value;
    current = settingsFor(name, name === originalName ? kind : kindFromChoice(name), lookups);
    settings.replaceChildren(...current.nodes);
  };
  picker.select.addEventListener('change', draw);
  draw();
  return {
    nodes: [picker.node, settings],
    focus: () => picker.select,
    read() {
      const made = current.read();
      if (made.error) return made;
      return { value: made.value, renames: made.renames ?? {} };
    },
  };
}
