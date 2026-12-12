// One click or two on a row. One click opens the item after a short wait, so a second click can
// turn it into an edit instead. A click on a control inside the row, or one that ends a text
// selection, does nothing.

const CONTROLS = 'button, a, input, select, textarea, label';

/**
 * Returns the click handler for a row. `open` runs after one click, and `edit` when a second
 * click comes within `wait` milliseconds. `selected` says what text is selected now.
 */
export function rowClick({
  open,
  edit,
  wait = 250,
  setTimer = globalThis.setTimeout,
  clearTimer = globalThis.clearTimeout,
  selected = () => globalThis.getSelection?.().toString() ?? '',
}) {
  let timer = null;
  return (event) => {
    if (event.button !== 0) return;
    if (event.target?.closest?.(CONTROLS)) return;
    if (selected() !== '') return;
    if (timer !== null) {
      clearTimer(timer);
      timer = null;
      edit();
      return;
    }
    timer = setTimer(() => {
      timer = null;
      open();
    }, wait);
  };
}
