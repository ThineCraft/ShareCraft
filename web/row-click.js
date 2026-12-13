// One click or two on a row. One click opens the item after a short wait, so a second click on the
// same cell can turn it into an edit instead. A click on a control inside the row, on the cell being
// edited, or one that ends a text selection, does nothing.

const CONTROLS = 'button, a, input, select, textarea, label, [data-editing]';

/** The text that is selected on the page now. */
export const selectedText = () => globalThis.getSelection?.().toString() ?? '';

const samePlace = (one, other) => one.row === other.row && one.column === other.column;

/**
 * Returns the click handler for rows, called with the event and the place that was clicked,
 * `{ row, column }`. `open(place)` runs after one click, and `edit(place)` when a second click on
 * that place comes within `wait` milliseconds. `selected` says what text is selected now.
 */
export function rowClick({
  open,
  edit,
  wait = 250,
  setTimer = globalThis.setTimeout,
  clearTimer = globalThis.clearTimeout,
  selected = selectedText,
}) {
  let first = null;
  return (event, place) => {
    if (event.button !== 0 || event.target?.closest?.(CONTROLS)) return;
    if (first && samePlace(first.place, place)) {
      // The second press of a double click selects the word under it, so a selection means nothing.
      clearTimer(first.timer);
      first = null;
      edit(place);
      return;
    }
    if (selected() !== '') return;
    const click = { place, timer: null };
    click.timer = setTimer(() => {
      if (first === click) first = null;
      open(place);
    }, wait);
    first = click;
  };
}
