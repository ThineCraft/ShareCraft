// The part of the view editor for the mode that is on: the field on a chip and the one that colours it,
// or the field the lanes come from and the order of the lanes.

import { choiceBadge } from './choice-badge.js';
import { h } from './common.js';
import { labelled } from './dialog-fields.js';
import { orderList } from './order-list.js';

/** Why there is nothing to choose, or to draw, in a mode. */
export const NO_FIELD = {
  chips: 'This list has no field to show on chips.',
  kanban: 'This list has no choice field to make lanes from.',
};

/** Whether a field can colour chips and make lanes: it holds one choice. */
export const isSingleChoice = ({ kind }) => kind?.kind === 'choice' && !kind.multiple;

function picker(label, options, value) {
  const select = h('select', {}, ...options.map(([id, name]) => h('option', { value: id }, name)));
  select.value = value;
  return labelled(label, select);
}

const named = (fields) => fields.map(({ id, name }) => [id, name]);

/**
 * The settings of `mode`, or `null` for the table, which has none. `fields` are the item's own visible
 * fields as `{ id, name, kind }`. `chips` are the settings the chips are drawn with now and `kanban` the
 * view's, or `null`. `changed()` is called with every change. `announce` is for the order of the lanes
 * (order-list.js).
 *
 * Returns `{ element, focus(), read() }`. `read` gives `{ chips, kanban }` for the event `edit_view`, with
 * `null` for what stays as it is.
 */
export function modeSettings({ mode, fields, chips, kanban, changed, announce }) {
  if (mode === 'chips') return chipSettings({ fields, chips, changed });
  if (mode === 'kanban') return laneSettings({ fields, kanban, changed, announce });
  return null;
}

const nothingToChoose = (mode) => ({
  element: h('p', {}, NO_FIELD[mode]),
  focus() {},
  read: () => ({ chips: null, kanban: null }),
});

function chipSettings({ fields, chips, changed }) {
  if (fields.length === 0 || !chips) return nothingToChoose('chips');
  const label = picker('Text on a chip', named(fields), chips.label);
  const colour = picker('Colour', [['', 'No colour'], ...named(fields.filter(isSingleChoice))], chips.colour ?? '');
  for (const { control } of [label, colour]) control.addEventListener('change', changed);
  return {
    element: h('div', { class: 'mode-settings' }, label.element, colour.element),
    focus: label.focus,
    read() {
      const next = { label: label.read(), colour: colour.read() || null };
      const same = next.label === chips.label && next.colour === (chips.colour ?? null);
      return { chips: same ? null : next, kanban: null };
    },
  };
}

function laneSettings({ fields, kanban, changed, announce }) {
  const offered = fields.filter(isSingleChoice);
  if (offered.length === 0) return nothingToChoose('kanban');

  // As Rust draws them: the view's own order first, and then what is not in it in the field's.
  function startOrder(field) {
    const values = field.kind.choices.map(({ value }) => value);
    const own = (kanban?.column === field.id ? kanban.order : []).filter((value) => values.includes(value));
    return [...new Set([...own, ...values])];
  }

  // What was arranged for each field while the editor is open.
  const orders = new Map(offered.map((field) => [field.id, startOrder(field)]));
  let shown = offered.find(({ id }) => id === kanban?.column) ?? offered[0];
  const before = JSON.stringify([kanban?.column, orders.get(shown.id)]);

  const column = picker('Lanes from', named(offered), shown.id);
  const hint = h('p', { class: 'meta', id: 'view-lanes-hint' }, 'The order of the lanes. Drag a handle to move a lane, or use the arrow keys, Home and End on it. Items without a value come last.');
  const lanes = orderList({
    label: 'Lanes',
    hint: hint.id,
    content: (lane) => choiceBadge(shown.kind, lane.name),
    changed,
    announce,
  });
  const keep = () => orders.set(shown.id, lanes.rows().map(({ name }) => name));
  // Fields can share a choice, whose colours may differ, so a lane's row belongs to its field.
  const show = () => lanes.show(orders.get(shown.id).map((name) => ({ id: `${shown.id} ${name}`, name })));
  show();
  column.control.addEventListener('change', () => {
    keep();
    shown = offered.find(({ id }) => id === column.read());
    show();
    changed();
  });

  return {
    element: h('div', { class: 'mode-settings' },
      column.element,
      hint,
      lanes.element),
    focus: column.focus,
    read() {
      keep();
      const next = { column: shown.id, order: orders.get(shown.id) };
      return { chips: null, kanban: JSON.stringify([next.column, next.order]) === before ? null : next };
    },
  };
}
