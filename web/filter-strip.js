// The strip above the items: a chip for each filter of the open view and "Clear all", and the opening
// of the filter dialog, from a chip or from a column's filter icon.

import { h } from './common.js';
import { createLabels } from './filter-labels.js';
import { conditionText, openFilter } from './flex-filter.js';
import { childFor, keyed } from './keyed.js';
import { followView } from './same-view.js';
import { flaggedChipText } from './structure-progress.js';

/**
 * Draws the strip in `root`. `columns` maps the identifiers of all the list's columns to the columns.
 * `source` is `listSource` from list-source.js and `wasm` the WebAssembly package. `today()` gives the
 * viewer's day, written YYYY-MM-DD. `hooks.say(text)` tells the person something, and `hooks.rows()`
 * moves the focus to the items.
 *
 * Returns `{ draw(screen), open(column, opener), setFlagged(count) }`. `open` shows the filter dialog of a
 * column, given by its identifier, for the button `opener`.
 */
export function create({ root, send, columns, source, wasm, locale, today, hooks, flagged = null }) {
  const chips = h('span', { class: 'filter-chips' });
  const clearAll = h('button', { type: 'button', class: 'plain small' }, 'Clear all');
  const strip = h('div', { class: 'filter-strip', role: 'group', 'aria-label': 'Filters and sorting', tabindex: '-1', hidden: true }, chips, clearAll);
  // "Needs correcting (n)": the items a change of the list's columns left to correct. Not a filter of the
  // view, so it stands apart from the chips. `flagged.active()` and `flagged.set(on)` are the page's.
  const flaggedChip = h('button', { type: 'button', class: 'chip chip-toggle chip-warn flagged-chip', 'aria-pressed': 'false', hidden: true });
  root.replaceChildren(...(flagged ? [flaggedChip] : []), strip);
  let flaggedCount = 0;

  function drawFlagged() {
    const on = Boolean(flagged?.active());
    const text = flaggedChipText(flaggedCount);
    flaggedChip.hidden = !flagged || (!text && !on);
    flaggedChip.textContent = text || 'Needs correcting (0)';
    flaggedChip.setAttribute('aria-pressed', String(on));
  }
  flaggedChip.addEventListener('click', () => {
    flagged.set(!flagged.active());
    drawFlagged();
    hooks.say(flagged.active() ? 'Showing the items that need correcting.' : 'Showing all items again.');
  });

  // The open view as of the last drawing.
  let view = { columns: [], filters: [], sort: [] };
  const follow = followView();
  let opened = 0;
  const labels = createLabels({ source, changed: drawChips });

  clearAll.addEventListener('click', () => send({ event: 'clear_all' }));
  chips.addEventListener('click', (event) => {
    const button = event.target.closest('button');
    if (!button) return;
    const column = button.closest('.chip').dataset.key;
    if (button.dataset.command === 'open') open(column, button);
    else send({ event: 'set_filter', column, condition: null });
  });

  function makeChip({ key }) {
    const remove = `Remove the filter on ${columns.get(key).name}`;
    return h('span', { class: 'chip filter-chip' },
      h('button', { type: 'button', class: 'filter-chip-open', 'data-command': 'open' }),
      h('button', { type: 'button', class: 'chip-remove', 'data-command': 'remove', 'aria-label': remove, title: remove }, '×'));
  }

  function drawChips() {
    const focused = document.activeElement;
    const inside = strip.contains(focused);
    const before = [...chips.children].map((chip) => chip.dataset.key);
    const at = before.indexOf(focused?.closest('.chip')?.dataset.key);

    keyed(chips, view.filters.map(({ column, condition }) => ({ key: column, condition })), makeChip, (chip, { key, condition }) => {
      const column = columns.get(key);
      const text = `${column.name}: ${conditionText(condition, column, locale, labels.of(column))}`;
      const button = chip.firstElementChild;
      if (button.textContent !== text) button.textContent = text;
      // A long text is cut off.
      button.title = text;
    });
    strip.hidden = view.filters.length === 0 && view.sort.length === 0;

    if (!inside || (!strip.hidden && strip.contains(document.activeElement))) return;
    // The chip with the focus is gone: go on at the next one, else at the previous one.
    const next = [...before.slice(at + 1), ...before.slice(0, Math.max(at, 0)).reverse()].find((key) => childFor(chips, key));
    if (next) childFor(chips, next).children[1].focus();
    else hooks.rows();
  }

  // The names a chip needs that are not known. With three or more ticked it shows one name. Any of
  // them may be gone, so all are looked for until one is known.
  function findNames({ column: id, condition }) {
    if (condition.op !== 'any_of_ids') return;
    const { ids } = condition;
    const column = columns.get(id);
    const names = labels.of(column);
    if (ids.length <= 2 || !ids.some((each) => names.get(each))) labels.find(column, ids);
  }

  async function open(id, opener) {
    const column = columns.get(id);
    const openedFor = opened;
    const result = await openFilter({
      column,
      condition: view.filters.find((filter) => filter.column === id)?.condition ?? null,
      today: today(),
      labels,
      opener,
      wasm,
      locale,
    });
    if (result !== undefined) {
      // The view may have changed meanwhile, or another may have opened.
      if (opened !== openedFor) {
        hooks.say(`Another view is open now, so the filter on ${column.name} was not changed.`);
      } else if ([...view.columns, ...view.filters].some((each) => each.column === id)) {
        send({ event: 'set_filter', column: id, condition: result });
      } else {
        hooks.say(`${column.name} is no longer in this view, so its filter was not changed.`);
      }
    }
    // Each of these does nothing when its element is gone or hidden.
    opener.focus();
    if (document.activeElement !== opener) strip.focus();
    if (![opener, strip].includes(document.activeElement)) hooks.rows();
  }

  return {
    draw({ views, rows }) {
      view = views.current;
      opened = follow(view);
      labels.learn([...rows.rows, ...rows.pinned]);
      // The rows on their way may bring the names.
      if (rows.state !== 'loading') view.filters.forEach(findNames);
      drawChips();
    },
    open,
    /** Tells how many items need correcting, as the list says. */
    setFlagged(count) {
      flaggedCount = Number.isFinite(count) ? count : 0;
      drawFlagged();
    },
  };
}
