// The bar above chips and lanes, which have no headings: a button for each column, whose menu sorts and
// filters by it. It shows what is sorted and filtered as the table's headings do.

import { h } from './common.js';
import { direction, sortMark } from './item-parts.js';
import { drawnFrom, keyed } from './keyed.js';
import { createSharedMenu } from './shared-menu.js';
import { icon } from './table-icons.js';

// Each choice of "sort" goes one step on, as the button in the table's heading does.
function nextSort(sort) {
  if (!sort) return 'Sort descending';
  return sort.descending ? 'Sort ascending' : 'Stop sorting';
}

/**
 * Makes the bar. `filter(column, button)` opens a column's filter for the button that asked. Returns
 * `{ element, draw(columns) }`, with the columns as Rust gives them in `rows.columns`.
 */
export function createColumnBar({ send, filter }) {
  const buttons = h('div', { class: 'column-buttons' });
  const element = h('div', { class: 'column-bar', role: 'group', 'aria-label': 'Sort and filter', hidden: true }, buttons);
  const isNew = drawnFrom();
  let shown = [];

  const menu = createSharedMenu({
    root: buttons,
    id: 'column-menu',
    selector: '.column-button',
    fill(button) {
      const { column, sort, sortable } = shown.find((cell) => cell.column.id === button.dataset.key);
      return {
        label: `Sort and filter by ${column.name}`,
        entries: [
          ...(sortable ? [{ content: nextSort(sort), run: () => send({ event: 'cycle_sort', column: column.id }) }] : []),
          { content: 'Filter…', run: () => filter(column.id, button) },
        ],
      };
    },
  });
  element.append(menu.element);

  function make() {
    const button = h('button', { type: 'button', class: 'plain column-button' });
    menu.offer(button);
    return button;
  }

  function update(button, { column, sort, filtered }) {
    if (!isNew(button, [column.name, sort, filtered])) return;
    button.classList.toggle('active', Boolean(sort) || filtered);
    button.setAttribute('aria-label', [
      column.name,
      ...(sort ? [`sorted ${direction(sort)}`, `priority ${sort.priority}`] : []),
      ...(filtered ? ['filtered'] : []),
    ].join(', '));
    button.replaceChildren(
      h('span', { class: 'column-name' }, column.name),
      ...(sort ? sortMark(sort) : []),
      ...(filtered ? [icon('filter')] : []),
    );
  }

  return {
    element,
    draw(columns) {
      shown = columns;
      keyed(buttons, columns.map((cell) => ({ key: cell.column.id, ...cell })), make, update);
      menu.settle();
    },
  };
}
