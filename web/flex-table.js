// The list table: draws the screen's columns and rows, and turns clicks and keys into events. Rust
// decides what the table shows. Every row, cell and button is kept for as long as its item or column
// is there, and drawn again only where it changed, so the focus, typed text and selected text stay.
// The widths are in column-widths.js, the open cell in cell-editor.js, and the line above the table in
// flex-pager.js. In the modes chips and kanban, flex-cards.js shows the items and the table is hidden;
// what is said of the items, above and under them, is for every mode.

import { createCellEditor } from './cell-editor.js';
import { contentWidths, createColumnWidths } from './column-widths.js';
import { h } from './common.js';
import { readOnlyGroup } from './item-groups.js';
import { direction, drawCommands, iconButton, label, markChanged, runCommand, sortMark, valueContent } from './item-parts.js';
import { childFor, drawnFrom, keyed } from './keyed.js';
import { rowClick } from './row-click.js';
import { viewKey } from './same-view.js';
import { icon } from './table-icons.js';

/** What the empty table says: that there are no items, or that none match the filters. */
export function emptyMessage(filtered) {
  return filtered ? 'No items match the filters.' : 'There are no items.';
}

/**
 * Draws the table in `root`. `problem` is an element above the items of every mode, near the pager: it
 * shows why they could not be read, with Refresh. `send(event)` passes an event on.
 * `format.text(column, value)` writes a value in the viewer's locale and time zone. `groups` are the
 * groups of the list's type, for the details under a row. `hooks.history(row)` opens an item's history
 * and `hooks.filter(column, button)`
 * a column's filter, and `hooks.rows()` puts the focus on the items while the table is hidden; a missing
 * one does nothing. `measure` is for tests.
 *
 * Returns `{ draw(screen), cell, focus(target), focusRow(row), highlight(row) }`; `cell` is what
 * table-port.js needs to know of the open cell. `focusRow` puts the focus on a row's number and returns
 * whether it could.
 */
export function create({ root, problem, send, format, groups = [], hooks = {}, measure = contentWidths }) {
  const cols = h('colgroup');
  const namesRow = h('tr');
  const toolsRow = h('tr');
  const body = h('tbody');
  const table = h('table', { class: 'banded flex-table' }, cols, h('thead', {}, namesRow, toolsRow), body);
  const scroll = h('div', { class: 'scroll list-scroll', role: 'group', 'aria-label': 'Items', tabindex: '-1' }, table);
  const message = h('p', { class: 'meta rows-message', role: 'status' });
  const refresh = h('button', { type: 'button', class: 'plain', 'data-command': 'refresh', hidden: true }, 'Refresh');
  root.replaceChildren(scroll, message);
  // Always there, as a part of the page that appears with its text is not read aloud.
  const reason = h('p', { role: 'status' });
  problem.classList.add('rows-problem');
  problem.replaceChildren(reason, refresh);

  const editor = createCellEditor({ send });
  const widths = createColumnWidths({ table, cols, send, measure });

  // The rows on screen, with the columns and the details, as of the last drawing.
  let shown = { view: null, rows: [], columns: [], details: [], cell: null };
  let viewsFailed = false;

  const drawn = drawnFrom();
  // Whether something was drawn that can make a column's content wider.
  let contentChanged = true;
  function isNew(element, source) {
    const changed = drawn(element, source);
    contentChanged ||= changed;
    return changed;
  }

  // Events.

  // A button carries what it does in `data-command`, and the row or column it does it to.
  root.addEventListener('click', (event) => {
    const button = event.target.closest?.('button[data-command]');
    if (!button) return;
    const { command, row, column } = button.dataset;
    switch (command) {
      case 'details':
        send({ event: 'toggle_details', row });
        break;
      case 'sort':
        send({ event: 'cycle_sort', column });
        break;
      case 'filter':
        hooks.filter?.(column, button);
        break;
      default:
        runCommand({ command, row }, { send, history: hooks.history });
        break;
    }
  });

  // Without the views there are no rows to read again.
  refresh.addEventListener('click', () => send({ event: viewsFailed ? 'retry_save' : 'refresh' }));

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
    sorter.replaceChildren(...(sort ? sortMark(sort) : [icon('sort')]));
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
          ({ key, cell }) => h(
            'td',
            // The style of the print goes by the kind of value.
            { 'aria-hidden': key === 'space' ? 'true' : null, 'data-kind': cell?.column.kind.kind },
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
      if (isNew(td, value)) td.replaceChildren(...valueContent(cell.column, value, format));
    } else if (key === 'number') {
      if (!isNew(td, [row.number, row.title])) return;
      keyed(td, [{ key: 'open' }], () => h('button', { type: 'button', class: 'link-button', 'data-command': 'open', 'data-row': row.id }), (button) => {
        label(button, row.number === null ? `Open pinned item: ${row.title}` : `Open item ${row.number}: ${row.title}`);
        button.replaceChildren(row.number === null ? icon('pin') : String(row.number));
      });
    } else if (key === 'chevron') {
      const buttons = row.commands.includes('details') ? [{ key: 'details' }] : [];
      if (!isNew(td, [buttons.length, open, row.title])) return;
      keyed(td, buttons, () => iconButton('chevron'), (button) => {
        button.dataset.command = 'details';
        button.dataset.row = row.id;
        label(button, `${open ? 'Hide' : 'Show'} details of ${row.title}`);
        button.setAttribute('aria-expanded', String(open));
      });
    } else if (key === 'commands') {
      if (isNew(td, [row.commands, row.title])) drawCommands(td.firstElementChild, row);
    }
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

  // Writing the same text again would have it read aloud again.
  function write(element, text) {
    if (element.textContent !== text) element.textContent = text;
  }

  function drawMessage(rows, views) {
    root.setAttribute('aria-busy', String(rows.state === 'loading'));
    // In kanban mode the items are in the lanes. Without lanes, flex-cards.js says why.
    const empty = views.current.mode === 'kanban'
      ? Boolean(rows.lanes) && rows.total === 0 && rows.lanes.lanes.every((lane) => lane.total === 0)
      : rows.rows.length === 0 && rows.pinned.length === 0;
    const failed = rows.state === 'failed';
    let text = '';
    if (rows.state === 'loading') text = 'Loading…';
    else if (!failed && empty) text = emptyMessage(views.current.filters.length > 0);
    write(message, text);
    write(reason, failed ? rows.message ?? 'The items could not be read.' : '');
    const focused = document.activeElement === refresh;
    refresh.hidden = !failed;
    if (!focused || !refresh.hidden) return;
    if (scroll.hidden) hooks.rows?.();
    else scroll.focus();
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
      scroll.hidden = ['chips', 'kanban'].includes(views.current.mode);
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
          drawn.forget(td);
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
    highlight: (row) => markChanged(childFor(body, row)),
  };
}
