// The list table: draws the screen's rows, columns, pager and cell editor, and turns clicks and keys
// into events. Rust decides what the table shows; this module draws it, keeps each row, heading and
// button element for as long as its item or column is there (so focus and typed text stay put),
// and sends what the person does. Chips and lanes replace the table later, and while they are on
// screen the table is hidden.

import { rowClick } from './row-click.js';
import { icon } from './table-icons.js';

export const WIDTH_LIMITS = { min: 60, max: 800 };
const WIDTH_STEP = 10;
const EDITABLE_KINDS = new Set(['text', 'number', 'currency', 'date']);
const REASON_ID = 'cell-reason';

/**
 * The pager's entries for `page` of `pages`: the first and last pages and those next to the current
 * one, with `null` where pages are left out.
 */
export function pageNumbers(page, pages) {
  const wanted = new Set([1, pages]);
  for (let number = page - 1; number <= page + 1; number += 1) {
    if (number >= 1 && number <= pages) wanted.add(number);
  }
  const sorted = [...wanted].sort((a, b) => a - b);
  const entries = [];
  sorted.forEach((number, index) => {
    if (index > 0 && number - sorted[index - 1] > 1) entries.push(null);
    entries.push(number);
  });
  return entries;
}

/** What the empty table says: that there are no items, or that none match the filters. */
export function emptyMessage(filtered) {
  return filtered ? 'No items match the filters.' : 'There are no items.';
}

/** The width after an arrow key, within the limits; `null` for any other key. */
export function widthAfterKey(width, key) {
  if (key !== 'ArrowLeft' && key !== 'ArrowRight') return null;
  return clampWidth(width + (key === 'ArrowRight' ? WIDTH_STEP : -WIDTH_STEP));
}

const clampWidth = (px) => Math.min(WIDTH_LIMITS.max, Math.max(WIDTH_LIMITS.min, Math.round(px)));

/**
 * Makes the children of `parent` the elements for `items`, in order. An element is kept for each
 * key and drawn again with `update`; a new one comes from `make`. Elements no longer wanted are
 * removed.
 */
function keyed(parent, items, make, update) {
  const kept = new Map([...parent.children].map((child) => [child.dataset.key, child]));
  const elements = items.map((item) => {
    let element = kept.get(item.key);
    if (element) kept.delete(item.key);
    else {
      element = make(item);
      element.dataset.key = item.key;
    }
    update(element, item);
    return element;
  });
  for (const stale of kept.values()) stale.remove();
  elements.forEach((element, index) => {
    if (parent.children[index] !== element) parent.insertBefore(element, parent.children[index] ?? null);
  });
}

/**
 * The table's drawing, in `root`. `send(event)` passes an event on. `format` holds `text(column,
 * value)`, `editText(column, value)` and `number(count)`, in the viewer's locale and time zone.
 * `hooks.history(row)` opens an item's history; later tasks supply it. Returns
 * `{ draw(screen), unfinished(), focus(target), highlight(row) }`.
 */
export function create({ root, send, format, hooks = {} }) {
  const doc = root.ownerDocument;
  const el = (tag, attributes = {}, ...children) => {
    const node = doc.createElement(tag);
    for (const [name, value] of Object.entries(attributes)) {
      if (value !== null && value !== undefined) node.setAttribute(name, value);
    }
    node.append(...children);
    return node;
  };

  const summary = el('p', { class: 'table-summary meta' });
  const previous = el('button', { type: 'button', class: 'plain', 'data-command': 'page', 'aria-label': 'Previous page' }, 'Previous');
  const numbers = el('span', { class: 'page-numbers' });
  const next = el('button', { type: 'button', class: 'plain', 'data-command': 'page', 'aria-label': 'Next page' }, 'Next');
  const pager = el('nav', { class: 'pager', 'aria-label': 'Item pages' }, previous, numbers, next);

  const scroll = el('div', { class: 'scroll list-scroll', tabindex: '-1' });
  const namesRow = el('tr');
  const toolsRow = el('tr');
  const body = el('tbody');
  const table = el('table', { class: 'banded list-table' }, el('thead', {}, namesRow, toolsRow), body);
  scroll.append(table);

  const message = el('p', { class: 'meta rows-message', role: 'status' });
  const refresh = el('button', { type: 'button', class: 'plain', 'data-command': 'refresh', hidden: '' }, 'Refresh');
  const readout = el('p', { class: 'meta width-readout', hidden: '' });
  root.replaceChildren(summary, pager, scroll, message, refresh, readout);

  // The parts of each heading that are updated in place: its label, or its buttons.
  const headParts = new WeakMap();
  // The cell being edited: `{ row, column, input, reason, td, settled }`, or null.
  let editor = null;
  let refocus = null;
  // The rows on screen, with the columns and the details, as of the last draw.
  let shown = { rows: [], columns: [], details: [] };

  // A button carries what it does in `data-command`; the rest of the page's buttons are wired here.
  root.addEventListener('click', (event) => {
    const button = event.target.closest?.('button[data-command]');
    if (!button) return;
    const { command, row, column, page } = button.dataset;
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
      case 'page':
        send({ event: 'go_to_page', page: Number(page) });
        break;
      case 'refresh':
        send({ event: 'refresh' });
        break;
      default:
        // Filters come with Task 12; a command this build does not know does nothing.
        break;
    }
  });

  // One click or two on a row: one opens the item, two start the cell that was clicked.
  let clicked = null;
  const click = rowClick({
    open: () => clicked && send({ event: 'open_row', row: clicked.row }),
    edit: () => clicked && editOrOpen(clicked),
  });
  body.addEventListener('click', (event) => {
    const tr = event.target.closest?.('tr[data-row]');
    if (!tr) return;
    const cell = event.target.closest?.('td[data-column]');
    clicked = { row: tr.dataset.row, column: cell?.dataset.column ?? null };
    click(event);
  });
  // Enter or F2 on a focused cell starts editing it, as a double click does.
  body.addEventListener('keydown', (event) => {
    const td = event.target;
    if (td.tagName !== 'TD' || !td.dataset.column) return;
    if (event.key !== 'Enter' && event.key !== 'F2') return;
    event.preventDefault();
    editOrOpen({ row: td.closest('tr').dataset.row, column: td.dataset.column });
  });

  function editOrOpen({ row, column }) {
    const head = shown.columns.find((cell) => cell.column.id === column);
    if (head?.editable && EDITABLE_KINDS.has(head.column.kind.kind)) {
      send({ event: 'start_cell', row, column });
    } else {
      send({ event: 'open_row', row });
    }
  }

  // A heading's edge: dragged, double-clicked to fit, or moved with the arrow keys. The drag sends
  // its width once, when it ends.
  function resizeHandle(th) {
    const handle = el('span', {
      class: 'resize',
      role: 'separator',
      tabindex: '0',
      'aria-orientation': 'vertical',
      'aria-valuemin': String(WIDTH_LIMITS.min),
      'aria-valuemax': String(WIDTH_LIMITS.max),
    });
    let drag = null;
    handle.addEventListener('pointerdown', (event) => {
      if (event.button !== 0) return;
      event.preventDefault();
      handle.setPointerCapture?.(event.pointerId);
      drag = { start: event.clientX, width: th.offsetWidth };
      readout.hidden = false;
    });
    handle.addEventListener('pointermove', (event) => {
      if (!drag) return;
      drag.width = clampWidth(drag.width + event.clientX - drag.start);
      drag.start = event.clientX;
      th.style.width = `${drag.width}px`;
      readout.textContent = `${drag.width} px`;
    });
    const endDrag = () => {
      if (!drag) return;
      const { width } = drag;
      drag = null;
      readout.hidden = true;
      send({ event: 'set_width', column: th.dataset.column, px: width });
    };
    handle.addEventListener('pointerup', endDrag);
    handle.addEventListener('pointercancel', endDrag);
    handle.addEventListener('dblclick', () => {
      send({ event: 'set_width', column: th.dataset.column, px: fitWidth(th) });
    });
    handle.addEventListener('keydown', (event) => {
      const width = widthAfterKey(th.offsetWidth, event.key);
      if (width === null) return;
      event.preventDefault();
      send({ event: 'set_width', column: th.dataset.column, px: width });
    });
    return handle;
  }

  // The width that fits a column's heading and cells, as the list page measured it before.
  function fitWidth(th) {
    const cells = [...body.querySelectorAll(`td[data-column="${th.dataset.column}"]`)];
    return clampWidth(Math.max(th.scrollWidth + 32, ...cells.map((cell) => cell.scrollWidth + 24)));
  }

  function openEditor(td, cell) {
    const head = shown.columns.find((item) => item.column.id === cell.column);
    const input = el('input', { type: 'text', class: 'cell-input', 'aria-label': head?.column.name ?? 'Value' });
    input.value = head ? format.editText(head.column, cell.value) : String(cell.value ?? '');
    const reason = el('span', { id: REASON_ID, class: 'cell-reason', role: 'alert' });
    td.replaceChildren(input, reason);
    const current = { row: cell.row, column: cell.column, input, reason, td, settled: false };
    input.addEventListener('keydown', (event) => {
      if (input.readOnly) return;
      if (event.key === 'Enter') {
        event.preventDefault();
        current.settled = true;
        send({ event: 'finish_cell', value: input.value, by: 'enter' });
      } else if (event.key === 'Escape') {
        event.preventDefault();
        current.settled = true;
        send({ event: 'cancel_cell' });
      }
    });
    input.addEventListener('blur', () => {
      if (editor !== current || current.settled || input.readOnly) return;
      current.settled = true;
      send({ event: 'finish_cell', value: input.value, by: 'leave' });
    });
    editor = current;
    input.focus();
  }

  function closeEditor() {
    const closing = editor;
    editor = null;
    if (doc.activeElement === closing.input) refocus = closing.td;
    closing.input.remove();
    closing.reason.remove();
  }

  // Shows the cell being edited: whether it is being saved, and why it was refused. What is typed
  // in it is left alone.
  function syncEditor(cell) {
    if (!cell) return;
    if (editor && (editor.row !== cell.row || editor.column !== cell.column)) closeEditor();
    if (!editor) {
      const td = body.querySelector(`tr[data-row="${cell.row}"] td[data-column="${cell.column}"]`);
      if (!td) return;
      openEditor(td, cell);
    }
    editor.input.readOnly = cell.saving;
    editor.settled = cell.saving;
    if (cell.reason) editor.input.setAttribute('aria-describedby', REASON_ID);
    else editor.input.removeAttribute('aria-describedby');
    editor.reason.textContent = cell.reason ?? '';
    editor.reason.hidden = !cell.reason;
  }

  function badge(text, colour) {
    const mark = el('span', { class: 'choice-mark', 'aria-hidden': 'true' });
    if (colour) mark.style.backgroundColor = colour;
    return el('span', { class: 'choice-badge' }, mark, doc.createTextNode(text));
  }

  // A value's content: a badge for each choice, in its colour beside the text, or plain text.
  function cellContent(column, value) {
    if (column.kind.kind === 'choice' && value !== null && value !== undefined) {
      const values = Array.isArray(value) ? value : [value];
      return values.map((item) => {
        const choice = column.kind.choices?.find((entry) => entry.value === item);
        return badge(String(item), choice?.colour ?? null);
      });
    }
    return [doc.createTextNode(format.text(column, value))];
  }

  const ICON = { sort: 'sort', filter: 'filter', details: 'chevron', edit: 'edit', history: 'history', pin: 'pin', unpin: 'pin', delete: 'delete' };
  function commandButton(command, label, { row = null, column = null } = {}) {
    return el(
      'button',
      { type: 'button', class: 'icon-button', 'data-command': command, 'data-row': row, 'data-column': column, 'aria-label': label, title: label },
      icon(ICON[command], doc),
    );
  }

  function draw(screen) {
    const { rows } = screen;
    const replaced = Boolean(rows.lanes || rows.chips);
    summary.hidden = replaced;
    pager.hidden = replaced;
    scroll.hidden = replaced;
    shown = { rows: [...rows.pinned, ...rows.rows], columns: rows.columns, details: rows.details };
    if (editor && (!rows.cell || rows.cell.row !== editor.row || rows.cell.column !== editor.column)) {
      closeEditor();
    }
    drawSummary(rows);
    drawHeadings(rows.columns);
    drawRows(rows);
    syncEditor(rows.cell);
    if (refocus) {
      refocus.focus();
      refocus = null;
    }
    drawMessage(rows, screen);
  }

  function drawSummary(rows) {
    summary.textContent = `Total items: ${format.number(rows.total)}.`;
    previous.disabled = rows.page <= 1;
    next.disabled = rows.page >= rows.pages;
    previous.dataset.page = String(rows.page - 1);
    next.dataset.page = String(rows.page + 1);
    keyed(
      numbers,
      pageNumbers(rows.page, rows.pages).map((number, index) => (number === null
        ? { key: `gap${index}`, number }
        : { key: `page${number}`, number })),
      (item) => (item.number === null
        ? el('span', { class: 'gap', 'aria-hidden': 'true' }, '…')
        : el('button', { type: 'button', class: 'plain', 'data-command': 'page' })),
      (element, item) => {
        if (item.number === null) return;
        element.dataset.page = String(item.number);
        element.setAttribute('aria-label', `Page ${item.number}`);
        element.textContent = String(item.number);
        if (item.number === rows.page) element.setAttribute('aria-current', 'page');
        else element.removeAttribute('aria-current');
      },
    );
  }

  // The names row and the row of sort and filter icons. Each heading keeps its buttons, so the focus
  // stays on a button the person has pressed.
  function drawHeadings(columns) {
    const items = [{ key: 'number' }, { key: 'chevron' }, ...columns.map((cell) => ({ key: cell.column.id, cell })), { key: 'commands' }];
    keyed(
      namesRow,
      items,
      (item) => (item.cell ? makeNameHeading(item.key) : el('th', { scope: 'col' })),
      (th, item) => {
        if (item.cell) updateNameHeading(th, item.cell);
        else th.replaceChildren(item.key === 'number' ? doc.createTextNode('No.') : srOnly(item.key === 'chevron' ? 'Details' : 'Actions'));
      },
    );
    keyed(
      toolsRow,
      items,
      (item) => (item.cell ? makeToolsHeading(item.key) : el('th')),
      (th, item) => {
        if (item.cell) updateToolsHeading(th, item.cell);
      },
    );
  }

  function srOnly(text) {
    return el('span', { class: 'visually-hidden' }, text);
  }

  function makeNameHeading(id) {
    const label = el('span', { class: 'heading-name' });
    const th = el('th', { scope: 'col', 'data-column': id }, label);
    th.append(resizeHandle(th));
    headParts.set(th, { label });
    return th;
  }

  function updateNameHeading(th, cell) {
    th.dataset.column = cell.column.id;
    headParts.get(th).label.textContent = cell.column.name;
    if (cell.sort) th.setAttribute('aria-sort', cell.sort.descending ? 'descending' : 'ascending');
    else th.removeAttribute('aria-sort');
    th.style.width = cell.width ? `${cell.width}px` : '';
    th.querySelector('.resize').setAttribute('aria-label', `Resize ${cell.column.name}`);
    th.querySelector('.resize').setAttribute('aria-valuenow', String(cell.width ?? th.offsetWidth));
  }

  function makeToolsHeading(id) {
    const sort = commandButton('sort', 'Sort', { column: id });
    const priority = el('span', { class: 'sort-priority' });
    sort.append(priority);
    const filter = commandButton('filter', 'Filter', { column: id });
    const th = el('th', { 'data-column': id }, sort, filter);
    headParts.set(th, { sort, priority, filter });
    return th;
  }

  function updateToolsHeading(th, cell) {
    const { sort, priority, filter } = headParts.get(th);
    const { name } = cell.column;
    sort.hidden = !cell.sortable;
    const sortLabel = cell.sort
      ? `Sort by ${name}, ${cell.sort.descending ? 'largest first' : 'smallest first'}, priority ${cell.sort.priority}`
      : `Sort by ${name}`;
    sort.setAttribute('aria-label', sortLabel);
    sort.title = sortLabel;
    sort.classList.toggle('active', Boolean(cell.sort));
    priority.textContent = cell.sort ? String(cell.sort.priority) : '';
    const filterLabel = cell.filtered ? `Filter ${name}, filtered` : `Filter ${name}`;
    filter.setAttribute('aria-label', filterLabel);
    filter.title = filterLabel;
    filter.classList.toggle('active', cell.filtered);
  }

  function drawRows(rows) {
    const pinned = new Set(rows.pinned.map((row) => row.id));
    const detailed = new Set(shown.details.map((entry) => entry.row));
    const items = [];
    for (const row of shown.rows) {
      items.push({ key: row.id, row, pinned: pinned.has(row.id) });
      if (detailed.has(row.id)) {
        items.push({ key: `details:${row.id}`, detail: shown.details.find((entry) => entry.row === row.id) });
      }
    }
    keyed(
      body,
      items,
      (item) => (item.detail ? el('tr', { class: 'details-row' }, el('td')) : el('tr')),
      (tr, item) => {
        if (item.detail) {
          drawDetails(tr, item.detail);
          return;
        }
        tr.dataset.row = item.row.id;
        tr.classList.toggle('pinned', item.pinned);
        const cells = [
          { key: 'number' },
          { key: 'chevron' },
          ...shown.columns.map((cell) => ({ key: cell.column.id, cell })),
          { key: 'commands' },
        ];
        keyed(tr, cells, () => el('td'), (td, cell) => drawCell(td, cell, item.row));
      },
    );
  }

  function drawDetails(tr, detail) {
    const td = tr.firstElementChild;
    td.colSpan = shown.columns.length + 3;
    td.textContent = detail.state === 'loading'
      ? 'Loading…'
      : detail.message ?? 'Open the item to see its repeating groups.';
  }

  function drawCell(td, cell, row) {
    if (cell.key === 'number') {
      if (row.number === null || row.number === undefined) {
        td.replaceChildren();
        return;
      }
      const button = el('button', { type: 'button', class: 'link-button', 'data-command': 'open', 'data-row': row.id, 'aria-label': `Open item ${row.number}` }, doc.createTextNode(String(row.number)));
      td.replaceChildren(button);
      return;
    }
    if (cell.key === 'chevron') {
      if (!row.commands.includes('details')) {
        td.replaceChildren();
        return;
      }
      const open = shown.details.some((entry) => entry.row === row.id);
      const button = commandButton('details', open ? 'Hide repeating groups' : 'Show repeating groups', { row: row.id });
      button.setAttribute('aria-expanded', String(open));
      td.replaceChildren(button);
      return;
    }
    if (cell.key === 'commands') {
      const buttons = row.commands.flatMap((command) => {
        const label = `${{ edit: 'Edit', history: 'History of', pin: 'Pin', unpin: 'Unpin', delete: 'Delete' }[command]} ${row.title}`;
        return ICON[command] && command !== 'details' ? [commandButton(command, label, { row: row.id })] : [];
      });
      td.replaceChildren(...buttons);
      return;
    }
    // A column's value. The cell being edited keeps its input and reason.
    const { column } = cell.cell;
    td.dataset.column = column.id;
    if (editor && editor.td === td) return;
    td.replaceChildren(...cellContent(column, row.values[column.id]));
    if (cell.cell.editable && EDITABLE_KINDS.has(column.kind.kind)) td.tabIndex = 0;
    else td.removeAttribute('tabindex');
  }

  function drawMessage(rows, screen) {
    root.toggleAttribute('aria-busy', rows.state === 'loading');
    refresh.hidden = rows.state !== 'failed';
    const empty = rows.rows.length === 0 && rows.pinned.length === 0;
    const filtered = (screen.views?.current?.filters?.length ?? 0) > 0;
    if (rows.state === 'loading') message.textContent = 'Loading…';
    else if (rows.state === 'failed') message.textContent = rows.message ?? 'The items could not be read.';
    else if (empty && !(rows.lanes || rows.chips)) message.textContent = emptyMessage(filtered);
    else message.textContent = '';
    message.hidden = message.textContent === '';
  }

  return {
    draw,
    // The value of the cell being typed in, while it is open and not being saved; otherwise `null`.
    unfinished() {
      if (!editor || editor.settled || editor.input.readOnly) return null;
      return { row: editor.row, column: editor.column, value: editor.input.value };
    },
    focus(target) {
      if (target === 'rows') scroll.focus();
    },
    highlight(row) {
      const tr = body.querySelector(`tr[data-row="${row}"]`);
      if (!tr) return;
      tr.classList.add('just-changed');
      setTimeout(() => tr.classList.remove('just-changed'), 1500);
    },
  };
}
