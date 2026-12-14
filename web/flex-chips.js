// The chips view: a small button for each item, with one field's value on it and the choice of another
// beside its colour. Pinned items come first. The colour is only a mark: the choice is there in words.

import { h } from './common.js';
import { drawnFrom, keyed } from './keyed.js';
import { icon } from './table-icons.js';

/**
 * Makes the chips. `columns` maps the identifiers of all the list's columns to the columns.
 *
 * Returns `{ element, draw(rows, openRow) }`. `rows` is the screen's part about the items, and `openRow`
 * the item that is open in the panel. With `rows.chips` null, there are no chips.
 */
export function createChips({ format, columns }) {
  const element = h('ul', { class: 'item-chips', hidden: true });
  const isNew = drawnFrom();

  const make = ({ key }) => h('li', {}, h('button', { type: 'button', class: 'item-chip', 'data-command': 'open', 'data-row': key }));

  function update(li, { text, choice, colour, pinned, open }) {
    const button = li.firstElementChild;
    button.classList.toggle('open-row', open);
    if (open) button.setAttribute('aria-current', 'true');
    else button.removeAttribute('aria-current');
    if (!isNew(button, [text, choice, colour, pinned])) return;
    const beside = choice === text ? null : choice;
    const name = [text, beside, pinned ? 'pinned' : null].filter(Boolean).join(', ');
    button.setAttribute('aria-label', name);
    // A long text is cut off.
    button.title = name;
    const mark = choice ? h('span', { class: 'choice-mark', 'aria-hidden': 'true' }) : null;
    if (colour) mark.style.backgroundColor = colour;
    button.replaceChildren(...[
      pinned ? icon('pin') : null,
      mark,
      h('span', { class: 'chip-text' }, text),
      beside ? h('span', { class: 'chip-choice' }, beside) : null,
    ].filter(Boolean));
  }

  return {
    element,
    draw({ chips, rows, pinned }, openRow) {
      element.hidden = !chips;
      const titles = new Map([...pinned, ...rows].map((row) => [row.id, row.title]));
      const atTop = new Set(pinned.map((row) => row.id));
      const column = columns.get(chips?.label);
      keyed(element, (chips?.chips ?? []).map((chip) => ({
        key: chip.row,
        text: format.text(column, chip.label).trim() || titles.get(chip.row),
        choice: chip.choice,
        colour: chip.colour,
        pinned: atTop.has(chip.row),
        open: chip.row === openRow,
      })), make, update);
    },
  };
}
