// The filter dialogs, one for each kind of field, and the words a filter is described with. Rust
// decides whether a filter can be used: the dialog hands over what was entered as it was typed, and
// shows the reason that comes back.

import { choiceBadge } from './choice-badge.js';
import { h } from './common.js';
import { dialogShell, openDialog } from './flex-dialog.js';
import { keyed } from './keyed.js';
import { formatValue } from './list-values.js';
import { createPickerSearch } from './picker-search.js';
import { RELATIVE_PERIODS } from './view-model.js';

// The most people or items that can be ticked.
const MOST_TICKED = 200;
// The most decimals a limit is shown with.
const MOST_DECIMALS = 20;
const UNKNOWN = { person: 'Unknown person', lookup: 'Unknown item' };
const A_DAY = /^\d{4}-\d{2}-\d{2}$/;

// Words.

/** Whether none, some or all of `total` entries are ticked. */
export function selectAllState(total, ticked) {
  if (ticked === 0) return 'none';
  return ticked < total ? 'some' : 'all';
}

// One day, or a span of days in which the year is written once if it is the same. A stored moment is
// left as it is.
function daysText(first, last, locale) {
  const write = (day, year) => (A_DAY.test(day)
    ? new Intl.DateTimeFormat(locale, { day: 'numeric', month: 'short', year, timeZone: 'UTC' }).format(new Date(day))
    : day);
  const end = write(last, 'numeric');
  if (first === last) return end;
  return `${write(first, first.slice(0, 4) === last.slice(0, 4) ? undefined : 'numeric')} to ${end}`;
}

const listText = (names) => (names.length > 2 ? `${names[0]} and ${names.length - 1} more` : names.join(', '));

const nameText = (id, kind, labels) => {
  const name = labels.get(id);
  return name === undefined ? '…' : name ?? UNKNOWN[kind];
};

/**
 * A filter in a few words, such as "Last 3 months". `labels.get(id)` gives the name of a person or an
 * item: `null` when it can't be found, `undefined` while it is not known.
 */
export function conditionText(condition, column, locale, labels) {
  switch (condition.op) {
    case 'contains':
      return condition.text;
    case 'range': {
      // As in the cells, but with all its decimals when it has more than the column.
      const write = (value) => {
        const own = /\.(\d*?)0*$/.exec(value)?.[1].length ?? 0;
        const decimals = Math.max(column.kind.decimals ?? 0, Math.min(own, MOST_DECIMALS));
        return formatValue({ ...column, kind: { ...column.kind, decimals } }, value, locale);
      };
      const { min, max } = condition;
      if (min !== null && max !== null) return `${write(min)}–${write(max)}`;
      return min !== null ? `At least ${write(min)}` : `At most ${write(max)}`;
    }
    case 'between': {
      const { from, to } = condition;
      if (from !== null && to !== null) return daysText(from, to, locale);
      return from !== null ? `On or after ${daysText(from, from, locale)}` : `On or before ${daysText(to, to, locale)}`;
    }
    case 'relative':
      return RELATIVE_PERIODS.find(({ id }) => id === condition.period).label;
    case 'relative_count': {
      const { direction, count, unit } = condition;
      return `${direction === 'last' ? 'Last' : 'Next'} ${count} ${unit}${count === 1 ? '' : 's'}`;
    }
    case 'is':
      return condition.value ? 'Yes' : 'No';
    case 'any_of':
      return listText(condition.values);
    case 'any_of_ids': {
      // Names that are known come first, so that they are the ones shown.
      const known = condition.ids.filter((id) => labels.get(id));
      const others = condition.ids.filter((id) => !labels.get(id));
      return listText([...known, ...others].map((id) => nameText(id, column.kind.kind, labels)));
    }
    default:
      return '';
  }
}

// Fields.

// An Enter meant for the dialog: the one that opened it may still be held down, and one can be for an
// input method.
const isEnter = (event) => event.key === 'Enter' && !event.repeat && !event.isComposing;

// The inputs in which Enter is not OK: in the search box it searches.
const NOT_OK = ['checkbox', 'search'];

let lastId = 0;

// A line for the reason `control` was refused. It keeps its place while empty, so that nothing moves.
function reasonLine(control) {
  lastId += 1;
  const line = h('p', { id: `filter-reason-${lastId}`, class: 'filter-reason', role: 'alert' });
  return {
    line,
    say(reason) {
      line.textContent = reason ?? '';
      if (reason) {
        control.setAttribute('aria-invalid', 'true');
        control.setAttribute('aria-describedby', line.id);
      } else {
        control.removeAttribute('aria-invalid');
        control.removeAttribute('aria-describedby');
      }
    },
  };
}

// A control with its label and its reason. `alone()` is the draft with this field only, which tells
// whose reason it is when Rust refuses the whole. `before` and `after` stand beside the control.
function field(label, control, alone, { before = null, after = null } = {}) {
  const { line, say } = reasonLine(control);
  control.id = `${line.id}-control`;
  return {
    element: h('div', { class: 'filter-field' },
      h('label', { for: control.id }, label),
      h('div', { class: 'filter-line' }, before, control, after),
      line),
    control,
    alone,
    say,
    focus: () => control.focus(),
    // A date typed in part reads as empty. This text is refused, where empty would mean no limit.
    read: () => (control.validity?.badInput ? 'unfinished' : control.value),
  };
}

function textBox(attributes, value) {
  const input = h('input', { type: 'text', autocomplete: 'off', ...attributes });
  input.value = value ?? '';
  return input;
}

function choose(options, value, label = null) {
  const select = h('select', { 'aria-label': label }, ...options.map(([id, text]) => h('option', { value: id }, text)));
  select.value = value;
  return select;
}

// Checkboxes for `draw(keys)`, with one above that ticks them all. `ticked` is the set of ticked keys,
// and `content(key)` what stands beside a checkbox. No more than `most` can be ticked.
function tickList({ name, allText, ticked, content, className = '', most = Infinity, alone }) {
  const all = h('input', { type: 'checkbox' });
  const list = h('ul', { class: `list filter-list ${className}`, 'aria-label': name });
  const { line, say } = reasonLine(all);
  let shown = [];

  function draw(keys = shown) {
    shown = keys;
    keyed(
      list,
      keys.map((key) => ({ key })),
      () => h('li', {}, h('label', { class: 'check' }, h('input', { type: 'checkbox' }), h('span', {}))),
      (li, { key }) => {
        const [box, text] = li.firstElementChild.children;
        box.checked = ticked.has(key);
        text.replaceChildren(content(key));
      },
    );
    const state = selectAllState(keys.length, keys.filter((key) => ticked.has(key)).length);
    all.checked = state === 'all';
    all.indeterminate = state === 'some';
    all.disabled = keys.length === 0;
  }

  function change(keys, on) {
    let full = false;
    for (const key of keys) {
      if (!on) ticked.delete(key);
      else if (ticked.has(key) || ticked.size < most) ticked.add(key);
      else full = true;
    }
    say(full ? `You can choose at most ${most}.` : null);
    draw();
  }
  // With no room for more ticks, the box can only take them away.
  all.addEventListener('change', () => change(shown, all.checked && ticked.size < most));
  list.addEventListener('change', ({ target }) => change([target.closest('li').dataset.key], target.checked));

  return {
    element: h('div', { role: 'group', 'aria-label': name }, h('label', { class: 'check filter-all' }, all, h('span', {}, allText)), list, line),
    draw,
    alone,
    say,
    focus: () => all.focus(),
  };
}

// The editors. Each is made from `{ column, condition, days, labels }` and has:
// `element`; `draft()`, what is entered, as Rust reads it; `fields()`, those in use, to show reasons
// at; `focus()`, where typing starts; and `stop()`, if it waits for anything.

function textEditor({ condition }) {
  const draft = () => ({ kind: 'contains', text: text.read() });
  const empty = h('button', { type: 'button', class: 'plain', 'aria-label': 'Empty the box' }, 'Empty');
  const text = field('Contains', textBox({}, condition?.text), draft, { after: empty });
  empty.addEventListener('click', () => {
    text.control.value = '';
    text.say(null);
    text.focus();
  });
  return { element: text.element, draft, fields: () => [text], focus: text.focus };
}

function rangeEditor({ condition }) {
  const draft = (low, high) => ({ kind: 'range', min: low, max: high });
  const min = field('Greater than or equal to', textBox({ inputmode: 'decimal' }, condition?.min), () => draft(min.read(), ''));
  const max = field('Less than or equal to', textBox({ inputmode: 'decimal' }, condition?.max), () => draft('', max.read()));
  return {
    element: h('div', {}, min.element, max.element),
    draft: () => draft(min.read(), max.read()),
    fields: () => [min, max],
    focus: min.focus,
  };
}

// A date box, or a plain one for a stored moment, which a date box can't show.
const dateBox = (value) => textBox({ type: !value || A_DAY.test(value) ? 'date' : 'text' }, value);

function dateEditor({ condition, days }) {
  const mode = choose([['between', 'Dates'], ['relative', 'Named period'], ['relative_count', 'Last or next']], condition?.op ?? 'between');
  const between = (first, last) => ({ kind: 'between', from: first, to: last });
  const from = field('On or after', dateBox(condition?.from), () => between(from.read(), ''));
  const to = field('On or before', dateBox(condition?.to), () => between('', to.read()));
  const period = field('Period', choose(RELATIVE_PERIODS.map(({ id, label }) => [id, label]), condition?.period ?? 'today'), () => draft());
  const direction = choose([['last', 'Last'], ['next', 'Next']], condition?.direction ?? 'last', 'Last or next');
  const unit = choose([['week', 'weeks'], ['month', 'months'], ['year', 'years']], condition?.unit ?? 'month', 'Weeks, months or years');
  const count = field('How many', textBox({ inputmode: 'numeric' }, condition?.count ?? 1), () => draft(), { before: direction, after: unit });

  const fields = { between: [from, to], relative: [period], relative_count: [count] };
  const drafts = {
    between: () => between(from.read(), to.read()),
    relative: () => ({ kind: 'relative', period: period.read() }),
    relative_count: () => ({ kind: 'relative_count', direction: direction.value, count: count.read(), unit: unit.value }),
  };
  const draft = () => drafts[mode.value]();

  const panels = Object.entries(fields).map(([id, used]) => [id, h('div', {}, ...used.map((each) => each.element))]);
  const shownDays = h('p', { class: 'meta filter-days', role: 'status' });
  const element = h('div', {}, h('label', { class: 'filter-mode' }, 'Filter by', mode), ...panels.map(([, panel]) => panel), shownDays);
  function sync() {
    for (const [id, panel] of panels) panel.hidden = id !== mode.value;
    shownDays.textContent = days(draft());
  }
  element.addEventListener('input', sync);
  sync();
  return { element, draft, fields: () => fields[mode.value], focus: () => mode.focus() };
}

function yesNoEditor({ condition }) {
  const draft = () => ({ kind: 'is', value: { true: true, false: false }[value.read()] ?? null });
  const value = field('Value', choose([['', 'Any'], ['true', 'Yes'], ['false', 'No']], String(condition?.value ?? '')), draft);
  return { element: value.element, draft, fields: () => [value], focus: value.focus };
}

function choiceEditor({ column, condition }) {
  const ticked = new Set(condition?.values);
  // A ticked choice the field no longer has is listed too, so that OK doesn't drop it.
  const values = [...new Set([...column.kind.choices.map((choice) => choice.value), ...ticked])];
  const draft = () => ({ kind: 'any_of', values: values.filter((value) => ticked.has(value)) });
  const ticks = tickList({
    name: column.name, allText: 'Select all', ticked, content: (value) => choiceBadge(column.kind, value), alone: draft,
  });
  ticks.draw(values);
  return { element: ticks.element, draft, fields: () => [ticks], focus: ticks.focus };
}

// People or items, found by name. What is ticked stands on top of the matches after each search; until
// the next one every entry keeps its place.
function pickEditor({ column, condition, labels }) {
  const ticked = new Set(condition?.ids);
  const draft = () => ({ kind: 'any_of_ids', ids: [...ticked] });
  const input = h('input', { type: 'search', autocomplete: 'off', 'aria-label': `Search ${column.name}`, placeholder: 'Search by name' });
  const status = h('p', { class: 'meta filter-status', role: 'status' });
  const ticks = tickList({
    name: column.name,
    allText: 'Select all (visible)',
    ticked,
    content: (id) => nameText(id, column.kind.kind, labels),
    className: 'filter-matches',
    most: MOST_TICKED,
    alone: draft,
  });

  // Looks for the names of what is ticked, also those whose request failed before.
  const findNames = () => labels.find(column, [...ticked], true).then(() => ticks.draw());
  // Set by Enter: once a search gets its answer, the names are looked for again too.
  let retrying = false;

  const search = createPickerSearch({
    find(text) {
      status.textContent = 'Searching…';
      return labels.search(column, text);
    },
    draw(found) {
      const matches = found ?? [];
      if (found) status.textContent = matches.length > 0 ? '' : 'No matches.';
      else status.textContent = 'The search didn’t work. Try again.';
      const focused = ticks.element.contains(document.activeElement);
      ticks.draw([...new Set([...ticked, ...matches.map(({ id }) => id)])]);
      // The entry that had the focus may be gone.
      if (focused && !ticks.element.contains(document.activeElement)) input.focus();
      if (found && retrying) {
        retrying = false;
        findNames();
      }
    },
  });
  input.addEventListener('input', () => search.debounce(input.value.trim()));
  input.addEventListener('keydown', (event) => {
    if (!isEnter(event)) return;
    retrying = true;
    search.now(input.value.trim());
  });

  ticks.draw([...ticked]);
  findNames();
  search.now('');
  return {
    element: h('div', {}, input, status, ticks.element),
    draft,
    fields: () => [ticks],
    focus: () => input.focus(),
    stop: search.cancel,
  };
}

const EDITORS = {
  text: textEditor,
  number: rangeEditor,
  currency: rangeEditor,
  date: dateEditor,
  yes_no: yesNoEditor,
  choice: choiceEditor,
  person: pickEditor,
  lookup: pickEditor,
};

/**
 * Asks for the filter of `column`, starting from `condition`, the stored one or `null`. Resolves to
 * the new condition, to `null` to clear it, or to `undefined` when nothing is to change.
 *
 * `today` is the viewer's day, written YYYY-MM-DD. `labels` is from filter-labels.js and also
 * searches for people and items. `opener` is the button that opens the dialog. `wasm` is the
 * WebAssembly package.
 */
export function openFilter({ column, condition, today, labels, opener, wasm, locale }) {
  const ask = (draft) => JSON.parse(wasm.filter_condition(JSON.stringify(column.kind), JSON.stringify(draft)));
  // The days a relative date stands for now; empty for anything else.
  const days = (draft) => {
    const entered = ask(draft).condition;
    const found = entered && JSON.parse(wasm.relative_days(JSON.stringify(entered), today));
    return found ? daysText(found.first, found.last, locale) : '';
  };
  const editor = EDITORS[column.kind.kind]({ column, condition, days, labels });
  const before = JSON.stringify(editor.draft());

  const clear = h('button', { type: 'button', class: 'plain' }, 'Clear');
  const cancel = h('button', { type: 'button', class: 'plain' }, 'Cancel');
  const ok = h('button', { type: 'button' }, 'OK');
  const dialog = dialogShell(`Filter for: ${column.name}`, editor.element, h('div', { class: 'row end' }, clear, cancel, ok));

  let answer;
  let refused = [];
  function close(given) {
    answer = given;
    dialog.close();
  }
  function finish() {
    const draft = editor.draft();
    // A stored filter left alone stays exactly as it is, also if it can't be entered like that here.
    if (condition && JSON.stringify(draft) === before) return close(condition);
    const result = ask(draft);
    if (result.ok) return close(result.condition);
    refused = editor.fields();
    const reasons = refused.map((each) => ask(each.alone()).reason);
    // Each is right by itself, so they don't go together.
    if (!reasons.some(Boolean)) reasons[reasons.length - 1] = result.reason;
    refused.forEach((each, index) => each.say(reasons[index]));
    refused[reasons.findIndex(Boolean)].focus();
  }

  clear.addEventListener('click', () => close(null));
  cancel.addEventListener('click', () => close(undefined));
  ok.addEventListener('click', finish);
  dialog.addEventListener('input', () => {
    for (const each of refused) each.say(null);
    refused = [];
  });
  dialog.addEventListener('keydown', (event) => {
    const { target } = event;
    if (!isEnter(event) || target.tagName !== 'INPUT' || NOT_OK.includes(target.getAttribute('type'))) return;
    event.preventDefault();
    finish();
  });

  return new Promise((resolve) => {
    openDialog(dialog, opener, editor.stop, () => resolve(answer));
    editor.focus();
  });
}
