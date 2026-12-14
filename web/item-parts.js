// What an item shows and offers in the table as well as on a card: its values, the buttons of its
// commands, and how a column is sorted and filtered.

import { choiceBadge } from './choice-badge.js';
import { h } from './common.js';
import { keyed } from './keyed.js';
import { icon } from './table-icons.js';

// The icon of each command, and its label before the item's title. Pin and Unpin are one button, so that
// it keeps the focus when the one becomes the other.
const COMMANDS = {
  edit: { icon: 'edit', label: 'Edit' },
  history: { icon: 'history', label: 'History of' },
  pin: { icon: 'pin', label: 'Pin' },
  unpin: { key: 'pin', icon: 'pin', label: 'Unpin' },
  delete: { icon: 'delete', label: 'Delete' },
};

/** A button that shows only an icon. `label` gives it its name. */
export function iconButton(name) {
  return h('button', { type: 'button', class: 'icon-button' }, icon(name));
}

/** Names a button, for screen readers and as its tooltip. */
export function label(button, text) {
  button.setAttribute('aria-label', text);
  button.title = text;
}

/** Draws the buttons of the commands a row has, in `parent`. Commands without a button are left out. */
export function drawCommands(parent, row) {
  keyed(
    parent,
    row.commands
      .filter((command) => Object.hasOwn(COMMANDS, command))
      .map((command) => ({ key: command, command, ...COMMANDS[command] })),
    (item) => {
      const button = iconButton(item.icon);
      button.dataset.row = row.id;
      return button;
    },
    (button, item) => {
      button.dataset.command = item.command;
      label(button, `${item.label} ${row.title}`);
    },
  );
}

/** Does what a button with one of the commands above, or `open`, is for. `history(row)` opens a history. */
export function runCommand({ command, row }, { send, history }) {
  switch (command) {
    case 'open':
    case 'edit':
      send({ event: 'open_row', row });
      break;
    case 'pin':
    case 'unpin':
      send({ event: 'toggle_pin', row });
      break;
    case 'delete':
      send({ event: 'delete_row', row });
      break;
    case 'history':
      history?.(row);
      break;
    default:
      break;
  }
}

/** A value's content: a badge for each choice, or plain text. */
export function valueContent(column, value, format) {
  if (column.kind.kind !== 'choice' || value === null || value === undefined) return [format.text(column, value)];
  return [value].flat().map((text) => choiceBadge(column.kind, text));
}

export const direction = (sort) => (sort.descending ? 'descending' : 'ascending');

/** The icon of a sort, after its place among the sorts. */
export function sortMark(sort) {
  return [h('span', { class: 'sort-priority' }, String(sort.priority)), icon(direction(sort))];
}

// For how long a row, card or chip that was just changed is marked.
const CHANGED_MS = 1500;

// The timer that ends the mark of an element.
const marks = new WeakMap();

/** Marks an element as just changed, for a moment. A change within that moment starts it anew. */
export function markChanged(element) {
  if (!element) return;
  clearTimeout(marks.get(element));
  element.classList.add('just-changed');
  marks.set(element, setTimeout(() => element.classList.remove('just-changed'), CHANGED_MS));
}
