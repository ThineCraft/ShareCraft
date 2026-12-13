// The list table: draws the screen's columns and rows, and turns clicks and keys into events. Rust
// decides what the table shows. Every row, cell and button is kept for as long as its item or column
// is there, and drawn again only where it changed, so the focus, typed text and selected text stay.
// The widths are in column-widths.js, the open cell in cell-editor.js, and the line above the table in
// flex-pager.js. Chips and lanes replace the table; while they are on screen it is hidden.

import { createCellEditor } from './cell-editor.js';
import { choiceBadge } from './choice-badge.js';
import { contentWidths, createColumnWidths } from './column-widths.js';
import { h } from './common.js';
import { readOnlyGroup } from './item-groups.js';
import { childFor, keyed } from './keyed.js';
import { rowClick } from './row-click.js';
import { viewKey } from './same-view.js';
import { icon } from './table-icons.js';

/** What the empty table says: that there are no items, or that none match the filters. */
export function emptyMessage(filtered) {
  return filtered ? 'No items match the filters.' : 'There are no items.';
}

// The buttons of a row's last column: the icon, and the label before the item's title. Pin and Unpin
// are one button, so that it keeps the focus when the one becomes the other.
const ROW_BUTTONS = {
  edit: { icon: 'edit', label: 'Edit' },
  history: { icon: 'history', label: 'History of' },
  pin: { icon: 'pin', label: 'Pin' },
  unpin: { key: 'pin', icon: 'pin', label: 'Unpin' },
  delete: { icon: 'delete', label: 'Delete' },
};

/**
 * Draws the table in `root`. `send(event)` passes an event on. `format.text(column, value)` writes a
 * value in the viewer's locale and time zone. `groups` are the groups of the list's type, for the
 * details under a row. `hooks.history(row)` opens an item's history and `hooks.filter(column, button)`
 * a column's filter; a missing one does nothing. `measure` is for tests.
 *
 * Returns `{ draw(screen), cell, focus(target), focusRow(row), highlight(row) }`; `cell` is what
 * table-port.js needs to know of the open cell. `focusRow` puts the focus on a row's number and returns
 * whether it could.
 */
export function create({ root, send, format, groups = [], hooks = {}, measure = contentWidths }) {
  const cols = h('colgroup');
  const namesRow = h('tr');
  const toolsRow = h('tr');
  const body = h('tbody');
  const table = h('table', { class: 'banded flex-table' }, cols, h('thead', {}, namesRow, toolsRow), body);
  const scroll = h('div', { class: 'scroll list-scroll', role: 'group', 'aria-label': 'Items', tabindex: '-1' }, table);
  const message = h('p', { class: 'meta rows-message', role: 'status' });
  const refresh = h('button', { type: 'button', class: 'plain', 'data-command': 'refresh', hidden: true }, 'Refresh');
  root.replaceChildren(scroll, message, refresh);

  const editor = createCellEditor({ send });
  const widths = createColumnWidths({ table, cols, send, measure });

  // The rows on screen, with the columns and the details, as of the last drawing.
  let shown = { view: null, rows: [], columns: [], details: [], cell: null };
  let viewsFailed = false;

  // What each element was last drawn from, as JSON.
  const drawn = new WeakMap();
  // Whether something was drawn that can make a column's content wider.
  let contentChanged = true;
  function isNew(element, source) {
    const text = JSON.stringify(source) ?? '';
    if (drawn.get(element) === text) return false;
    drawn.set(element, text);
    contentChanged = true;
    return true;
  }

  // Events.

  // A button carries what it does in `data-command`, and the row or column it does it to.
  root.addEventListener('click', (event) => {
    const button = event.target.closest?.('button[data-command]');
    if (!button) return;
    const { command, row, column } = button.dataset;
    switch (command) {
      case 'open':
      case 'edit':
        send({ event: 'open_row', row });
        break;
      case 'details':
        send({ event: 'toggle_details', row });
        break;
      case 'pin':
      case 'unpin':
        send({ event: 'toggle_pin', row });
        break;
      case 'delete':
        send({ event: 'delete_row', row });
        break;
      case 'history':
        hooks.history?.(row);
        break;
      case 'sort':
        send({ event: 'cycle_sort', column });
        break;
      case 'filter':
        hooks.filter?.(column, button);
        break;
      case 'refresh':
        // Without the views there are no rows to read again.
        send({ event: viewsFailed ? 'retry_save' : 'refresh' });
        break;
      default:
        break;
    }
  });

  const click = rowClick({ open: ({ row }) => send({ event: 'open_row', row }), edit: editOrOpen });
  body.addEventListener('click', (event) => {
    const row = event.target.closest?.('tr[data-row]')?.dataset.row;
    if (row) click(event, { row, column: event.target.closest('td').dataset.key });
  });
  body.addEventListener('keydown', (event) => {
    const { target: td, key } = event;
    if (td.tagName !== 'TD' || (key !== 'Enter' && key !== 'F2')) return;
    event.preventDefault();
    // An Enter that saved the cell may still be held down.
    if (!event.repeat) editOrOpen({ row: td.closest('tr').dataset.row, column: td.dataset.key });
  });

  function editOrOpen({ row, column }) {
    if (shown.columns.find((cell) => cell.column.id === column)?.editable) {
      send({ event: 'start_cell', row, column });
      // A cell whose value was refused stays open, and the new one doesn't open.
      editor.focus();
    } else {
      send({ event: 'open_row', row });
    }
  }

  // Drawing.

  function iconButton(name) {
    return h('button', { type: 'button', class: 'icon-button' }, icon(name));
  }

  function label(button, text) {
    button.setAttribute('aria-label', text);
    button.title = text;
  }

  // The headings. Their labels, icons and buttons are updated in place.
  function drawHeadings(items) {
    keyed(cols, items, () => h('col'), () => {});
    keyed(namesRow, items, makeName, (th, { cell }) => {
      if (!cell) return;
      if (isNew(th, cell.column.name)) th.firstElementChild.textContent = cell.column.name;
      // Assistive technology expects one sorted column, so the first key has it.
      if (cell.sort?.priority === 1) th.setAttribute('aria-sort', direction(cell.sort));
      else th.removeAttribute('aria-sort');
    });
    keyed(toolsRow, items, makeTools, (td, { cell }) => {
      if (cell && isNew(td, [cell.column.name, cell.sort, cell.sortable, cell.filtered])) drawTools(td, cell);
    });
  }

  const direction = (sort) => (sort.descending ? 'descending' : 'ascending');

  function makeName({ key, cell }) {
    if (cell) {
      return h('th', { scope: 'col', 'data-column': key }, h('span', {}), widths.handle(key));
    }
    if (key === 'space') return h('td', { 'aria-hidden': 'true' });
    const text = { number: 'No.', chevron: 'Details', commands: 'Actions' }[key];
    return h('th', { scope: 'col' }, h('span', { class: key === 'number' ? null : 'visually-hidden' }, text));
  }

  function makeTools({ key, cell }) {
    if (!cell) return h('td', { 'aria-hidden': key === 'space' ? 'true' : null });
    return h('td', {}, ...['sort', 'filter'].map((command) => {
      const button = iconButton(command);
      button.dataset.command = command;
      button.dataset.column = key;
      return button;
    }));
  }

  function drawTools(td, { column, sort, sortable, filtered }) {
    const [sorter, filter] = td.children;
    sorter.hidden = !sortable;
    sorter.classList.toggle('active', Boolean(sort));
    label(sorter, `Sort by ${column.name}${sort ? `, ${direction(sort)}, priority ${sort.priority}` : ''}`);
    sorter.replaceChildren(
      ...(sort ? [h('span', { class: 'sort-priority' }, String(sort.priority))] : []),
      icon(sort ? direction(sort) : 'sort'),
    );
    filter.classList.toggle('active', filtered);
    label(filter, `Filter ${column.name}${filtered ? ', filtered' : ''}`);
  }

  // `openRow` is the item that is open in the panel.
  function drawRows(items, pinned, openRow) {
    const details = new Map(shown.details.map((detail) => [detail.row, detail]));
    keyed(
      body,
      shown.rows.flatMap((row) => [
        { key: row.id, row },
        ...(details.has(row.id) ? [{ key: `details ${row.id}`, detail: details.get(row.id) }] : []),
      ]),
      ({ row }) => (row ? h('tr', { 'data-row': row.id }) : h('tr', { class: 'details-row' }, h('td'))),
      (tr, { row, detail }) => {
        if (detail) {
          drawDetails(tr.firstElementChild, detail, items.length);
          return;
        }
        tr.classList.toggle('pinned', pinned.has(row.id));
        tr.classList.toggle('open-row', row.id === openRow);
        if (row.id === openRow) tr.setAttribute('aria-current', 'true');
        else tr.removeAttribute('aria-current');
        keyed(
          tr,
          items,
          ({ key }) => h(
            'td',
            { 'aria-hidden': key === 'space' ? 'true' : null },
            key === 'commands' ? h('div', { class: 'row-buttons' }) : null,
          ),
          (td, item) => drawCell(td, item, row, details.has(row.id)),
        );
      },
    );
  }

  function drawDetails(td, detail, span) {
    td.colSpan = span;
    if (!isNew(td, detail)) return;
    // Entries read before stay while they are read again, and after that failed.
    const entries = detail.groups ?? (detail.state === 'ready' ? {} : null);
    const text = detail.message ?? (entries ? null : 'Loading…');
    td.replaceChildren(
      ...(text ? [h('p', { class: 'meta' }, text)] : []),
      ...(entries ? [h('div', { class: 'list-expanded-content' },
        ...groups.map((group) => readOnlyGroup(group, entries, format.text)))] : []),
    );
  }

  function drawCell(td, { key, cell }, row, open) {
    if (cell) {
      if (editor.holds(td)) return;
      if (cell.editable) td.tabIndex = 0;
      else td.removeAttribute('tabindex');
      const value = row.values[key];
      if (isNew(td, value)) td.replaceChildren(...contentOf(cell.column, value));
    } else if (key === 'number') {
      if (!isNew(td, [row.number, row.title])) return;
      keyed(td, [{ key: 'open' }], () => h('button', { type: 'button', class: 'link-button', 'data-command': 'open', 'data-row': row.id }), (button) => {
        label(button, row.number === null ? `Open pinned item: ${row.title}` : `Open item ${row.number}: ${row.title}`);
        button.replaceChildren(row.number === null ? icon('pin') : String(row.number));
      });
    } else if (key === 'chevron') {
      const buttons = row.commands.includes('details') ? [{ key: 'details' }] : [];
      if (!isNew(td, [buttons.length, open, row.title])) return;
      keyed(td, buttons, () => rowButton('chevron', 'details', row), (button) => {
        label(button, `${open ? 'Hide' : 'Show'} details of ${row.title}`);
        button.setAttribute('aria-expanded', String(open));
      });
    } else if (key === 'commands') {
      if (!isNew(td, [row.commands, row.title])) return;
      const known = row.commands.filter((command) => Object.hasOwn(ROW_BUTTONS, command));
      keyed(
        td.firstElementChild,
        known.map((command) => ({ key: command, command, ...ROW_BUTTONS[command] })),
        (item) => rowButton(item.icon, item.command, row),
        (button, item) => {
          button.dataset.command = item.command;
          label(button, `${item.label} ${row.title}`);
        },
      );
    }
  }

  function rowButton(name, command, row) {
    const button = iconButton(name);
    button.dataset.command = command;
    button.dataset.row = row.id;
    return button;
  }

  // A value's content: a badge for each choice, or plain text.
  function contentOf(column, value) {
    if (column.kind.kind !== 'choice' || value === null || value === undefined) {
      return [format.text(column, value)];
    }
    return [value].flat().map((text) => choiceBadge(column.kind, text));
  }

  // The columns keep their widths while a cell is open: they must not move under the typing.
  function drawWidths() {
    const measureNow = contentChanged && !shown.cell;
    if (measureNow) contentChanged = false;
    widths.draw(shown.view, shown.columns, measureNow);
  }

  // A site's font can arrive after the first drawing.
  document.fonts.addEventListener('loadingdone', () => {
    contentChanged = true;
    // Before the first drawing there is nothing to measure, and a hidden table cannot be measured.
    if (cols.children.length > 0 && !scroll.hidden) drawWidths();
  });

  function drawMessage(rows, views) {
    root.setAttribute('aria-busy', String(rows.state === 'loading'));
    const empty = rows.rows.length === 0 && rows.pinned.length === 0 && !rows.lanes;
    let text = '';
    if (rows.state === 'loading') text = 'Loading…';
    else if (rows.state === 'failed') text = rows.message ?? 'The items could not be read.';
    else if (empty) text = emptyMessage(views.current.filters.length > 0);
    // Writing the same text again would have it read aloud again.
    if (message.textContent !== text) message.textContent = text;
    const focused = document.activeElement === refresh;
    refresh.hidden = rows.state !== 'failed';
    if (focused && refresh.hidden) scroll.focus();
  }

  // The focus.

  // Where in the rows the focus is: the row, the cell, and the button in it if it is on one.
  function focusedPlace() {
    const at = document.activeElement;
    const row = at?.closest?.('tr[data-row]');
    if (!row || !body.contains(row)) return null;
    return {
      row: row.dataset.row,
      cell: at.closest('td').dataset.key,
      button: at.closest('button[data-command]')?.dataset.key ?? null,
    };
  }

  // Puts the focus back when the drawing took its element away: to the same place in its row, else
  // in the next row that was and still is there, else the previous one, else to the table's area.
  function restoreFocus(place, rowsBefore) {
    if (!place || body.contains(document.activeElement)) return;
    const at = rowsBefore.indexOf(place.row);
    for (const row of [...rowsBefore.slice(at), ...rowsBefore.slice(0, at).reverse()]) {
      const td = childFor(childFor(body, row), place.cell);
      (place.button ? td?.querySelector(`button[data-key="${place.button}"]`) : td)?.focus();
      if (body.contains(document.activeElement)) return;
    }
    scroll.focus();
  }

  return {
    draw({ views, rows, panel }) {
      const place = focusedPlace();
      const rowsBefore = shown.rows.map((row) => row.id);
      const pinned = new Set(rows.pinned.map((row) => row.id));
      shown = {
        view: viewKey(views.current),
        rows: [...rows.pinned, ...rows.rows.filter((row) => !pinned.has(row.id))],
        columns: rows.columns,
        details: rows.details,
        cell: rows.cell,
      };
      viewsFailed = views.state === 'failed';
      scroll.hidden = Boolean(rows.lanes || rows.chips);
      editor.closeUnless(rows.cell);
      if (scroll.hidden) {
        // A hidden table cannot be measured.
        contentChanged = true;
      } else {
        const items = [
          { key: 'number' },
          { key: 'chevron' },
          ...rows.columns.map((cell) => ({ key: cell.column.id, cell })),
          { key: 'commands' },
          { key: 'space' },
        ];
        drawHeadings(items);
        drawRows(items, pinned, panel?.row ?? null);
        drawWidths();
        editor.show(rows.cell, ({ row, column }) => {
          const td = childFor(childFor(body, row), column);
          if (!td) return null;
          // The editor replaces what was drawn here, so the value is drawn anew once it closes.
          drawn.delete(td);
          return { td, column: rows.columns.find((cell) => cell.column.id === column).column };
        });
        restoreFocus(place, rowsBefore);
      }
      drawMessage(rows, views);
    },
    cell: { state: editor.state, leave: editor.leave },
    focus(target) {
      if (target === 'rows') scroll.focus();
    },
    focusRow(row) {
      const button = childFor(body, row)?.querySelector('button[data-command=open]');
      button?.focus();
      return Boolean(button) && document.activeElement === button;
    },
    highlight(row) {
      const tr = childFor(body, row);
      if (!tr) return;
      tr.classList.add('just-changed');
      setTimeout(() => tr.classList.remove('just-changed'), 1500);
    },
  };
}
