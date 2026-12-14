// A list in a dialog whose rows a person puts in order: the columns of a view, and its lanes.

import { h } from './common.js';
import { dragOrder } from './drag-order.js';
import { keyed } from './keyed.js';
import { icon } from './table-icons.js';

/**
 * Makes the list called `label`. Its rows are `{ id, name, … }`, and `content(row)` makes what a row
 * shows after its handle. `hint` is the identifier of the element that says how to move a row. After a
 * move `changed()` is called, and `announce(text)` reads aloud where the row is.
 *
 * Returns `{ element, rows(), show(rows) }`: the rows in the order they are in now, and a way to put
 * others in their place.
 */
export function orderList({ label, hint, content, changed, announce }) {
  const element = h('ul', { class: 'list view-columns', 'aria-label': label });
  let rows = [];

  const draw = () => keyed(
    element,
    rows.map((row) => ({ key: row.id, row })),
    ({ row }) => h('li', { class: 'view-column' },
      h('button', { type: 'button', class: 'drag-handle', 'aria-label': row.name, 'aria-describedby': hint, title: 'Move' }, icon('drag')),
      content(row)),
    () => {},
  );

  dragOrder(element, {
    handle: '.drag-handle',
    item: '.view-column',
    onMove(from, to) {
      rows.splice(to, 0, ...rows.splice(from, 1));
      changed();
      draw();
    },
    announce,
  });

  return {
    element,
    rows: () => [...rows],
    show(next) {
      rows = [...next];
      draw();
    },
  };
}
