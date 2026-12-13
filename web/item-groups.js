// An item's groups: what their entries and Add buttons are called, and the repeating groups to read and
// not to change, as both list pages show them under a row.

import { h } from './common.js';

/** Names one group entry without changing the group's chosen display name. */
export const entryLabel = (name, index) => `${name} ${index + 1}`;

/** Names an Add button, including the parent entry when the group is nested. */
export function addButtonName(groupName, parentGroupName = null, parentIndex = null) {
  const where = parentGroupName === null || parentIndex === null
    ? ''
    : ` to ${entryLabel(parentGroupName, parentIndex)}`;
  return `Add ${groupName}${where}`;
}

/**
 * The entries of `group`, a group of the resolved type, as a table with the groups inside it.
 * `storedGroups` holds the item's entries by group, and `text(column, value)` writes a value.
 */
export function readOnlyGroup(group, storedGroups, text) {
  const entries = Array.isArray(storedGroups?.[group.id]) ? storedGroups[group.id] : [];
  const visible = (group.fields ?? []).filter((field) => field.column && !field.uses?.hidden);
  const hasNested = (group.groups ?? []).length > 0;
  const headings = visible.map((field) => h('th', { scope: 'col' }, field.column.name));
  if (hasNested) headings.push(h('th', { scope: 'col' }, 'Groups'));
  const rows = entries.map((entry) => {
    const cells = visible.map((field) => h('td', {}, text(field.column, entry.values?.[field.column.id])));
    if (hasNested) {
      cells.push(h('td', { class: 'list-nested-groups' },
        ...group.groups.map((nested) => readOnlyGroup(nested, entry.groups ?? {}, text))));
    }
    if (cells.length === 0) cells.push(h('td', { class: 'meta' }, 'Entry'));
    return h('tr', {}, ...cells);
  });
  if (rows.length === 0) {
    rows.push(h('tr', {}, h('td', { colspan: Math.max(1, headings.length), class: 'meta' }, `No ${group.name.toLowerCase()}.`)));
  }
  return h('section', { class: 'list-expanded-group' },
    h('h3', {}, group.name),
    h('div', { class: 'scroll' }, h('table', { class: 'banded list-nested-table' },
      h('thead', {}, h('tr', {}, ...(headings.length ? headings : [h('th', { scope: 'col' }, group.name)]))),
      h('tbody', {}, ...rows))));
}
