// The items as chips or in lanes, in place of the table: the bar that sorts and filters, the items
// themselves (flex-chips.js and flex-lanes.js), and why a mode can't be drawn. This module keeps the focus
// with the item that has it, and turns clicks into events. In table mode nothing of it shows.

import { createColumnBar } from './column-bar.js';
import { h } from './common.js';
import { createChips } from './flex-chips.js';
import { createLanes } from './flex-lanes.js';
import { markChanged, runCommand } from './item-parts.js';
import { isSingleChoice, NO_FIELD } from './mode-settings.js';

const FIELD_GONE = 'The field these lanes came from can’t be shown. Choose another one in the view editor.';

// Whether text in `card` is selected, so that a click there only ended the selecting. Text selected
// elsewhere says nothing: it stays selected when a card that can be moved is clicked.
function hasSelection(card) {
  const selection = globalThis.getSelection?.();
  return Boolean(selection) && !selection.isCollapsed
    && (card.contains(selection.anchorNode) || card.contains(selection.focusNode));
}

/**
 * Draws in `root`. `format.text(column, value)` and `format.number(count)` write in the viewer's way.
 * `columns` maps the identifiers of all the list's columns to the columns, and `fields` are the item's own
 * visible ones, in order. `titleColumn` is the identifier of the column an item's title comes from.
 * `hooks.history(row)` opens an item's history, `hooks.filter(column, button)` a column's filter,
 * `hooks.edit(button)` the view editor, and `hooks.rows()` puts the focus on the table.
 *
 * Returns `{ draw(screen), focus(target), focusRow(row), highlight(row) }`. `focus` with the target
 * `rows` and `focusRow` put the focus on the items or on one of them, and return whether they could.
 */
export function create({ root, send, format, columns, fields, titleColumn, hooks }) {
  const bar = createColumnBar({ send, filter: hooks.filter });
  const lanes = createLanes({ send, format, titleColumn });
  const chips = createChips({ format, columns });
  const area = h('div', { class: 'items-area', role: 'group', 'aria-label': 'Items', tabindex: '-1', hidden: true }, lanes.element, chips.element);
  const why = h('p');
  const edit = h('button', { type: 'button', class: 'plain' }, 'Edit view');
  const asTable = h('button', { type: 'button', class: 'plain' }, 'Show as a table');
  const note = h('div', { class: 'note mode-note', role: 'status', hidden: true }, why, h('div', { class: 'row' }, edit, asTable));
  root.replaceChildren(bar.element, note, area);

  edit.addEventListener('click', () => hooks.edit(edit));
  asTable.addEventListener('click', () => send({ event: 'set_mode', mode: 'table' }));
  area.addEventListener('click', (event) => {
    const button = event.target.closest('button');
    const card = event.target.closest('.item-card');
    if (button?.dataset.command) runCommand(button.dataset, { send, history: hooks.history });
    else if (card && !button && !hasSelection(card)) send({ event: 'open_row', row: card.dataset.row });
  });

  // The focus.

  const ITEM = '.item-card,.item-chip';
  const itemOf = (row) => area.querySelector(`.item-card[data-row="${row}"],.item-chip[data-row="${row}"]`);
  const buttonOf = (item, command) => (item.matches('button') ? item : item.querySelector(`button[data-command="${command}"]`));
  const canHaveFocus = (element) => element.isConnected && !element.closest('[hidden]');

  // Where the focus is: the element, the item with it and the command it is on, and the items around it.
  function focusedPlace() {
    const element = document.activeElement;
    if (!root.contains(element)) return null;
    const item = element.closest(ITEM);
    const around = item?.closest('.lane') ?? area;
    return {
      element,
      command: element.closest('button')?.dataset.command,
      row: item?.dataset.row,
      rows: item ? [...around.querySelectorAll(ITEM)].map((each) => each.dataset.row) : [],
    };
  }

  // Puts the focus back when the drawing took it away: on the same element if it is still there, such as
  // that of a card in its new lane, else on the same item, on the next one that was there or the previous
  // one, else on the items as a whole.
  function restoreFocus({ element, command, row, rows }) {
    if (canHaveFocus(element)) {
      // Giving it again can scroll the page.
      if (document.activeElement !== element) element.focus();
      return;
    }
    const at = rows.indexOf(row);
    for (const id of [...rows.slice(at), ...rows.slice(0, Math.max(0, at)).reverse()]) {
      const item = itemOf(id);
      const button = item && (buttonOf(item, command) ?? buttonOf(item, 'open'));
      if (button) {
        button.focus();
        return;
      }
    }
    if (!focusItems()) hooks.rows();
  }

  function focusItems() {
    const target = [area, edit].find(canHaveFocus);
    target?.focus();
    return Boolean(target);
  }

  function reason(mode) {
    return mode === 'kanban' && fields.some(isSingleChoice) ? FIELD_GONE : NO_FIELD[mode];
  }

  return {
    draw({ views, rows, panel }) {
      const place = focusedPlace();
      const { mode } = views.current;
      const drawn = Boolean(rows.lanes || rows.chips);
      const missing = !drawn && Object.hasOwn(NO_FIELD, mode);
      root.setAttribute('aria-busy', String(drawn && rows.state === 'loading'));
      bar.element.hidden = !drawn;
      bar.draw(drawn ? rows.columns : []);
      area.hidden = !drawn;
      lanes.draw(rows, panel?.row ?? null);
      chips.draw(rows, panel?.row ?? null);
      note.hidden = !missing;
      const text = missing ? reason(mode) : '';
      if (why.textContent !== text) why.textContent = text;
      if (place) restoreFocus(place);
    },
    focus: (target) => target === 'rows' && focusItems(),
    focusRow(row) {
      const item = itemOf(row);
      if (!item || !canHaveFocus(item)) return false;
      buttonOf(item, 'open').focus();
      return true;
    },
    highlight: (row) => markChanged(itemOf(row)),
  };
}
