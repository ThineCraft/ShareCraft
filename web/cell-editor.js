// Editing a value in its cell: the control for its kind, what was typed in it, and when that is sent.
// Rust opens and closes the cell and decides whether a value can be used; this module never does.

import { h } from './common.js';

const REASON_ID = 'cell-reason';

// The choices of a select, each with the value it stands for. A stored value that is no longer
// offered is kept among them, so that leaving the cell does not lose it.
function choicesOf(kind, value) {
  const offered = kind.kind === 'yes_no'
    ? [{ label: 'Yes', value: true }, { label: 'No', value: false }]
    : kind.choices.map((choice) => ({ label: choice.value, value: choice.value }));
  const choices = [{ label: 'No value', value: null }, ...offered];
  if (!choices.some((choice) => choice.value === value)) choices.push({ label: String(value), value });
  return choices;
}

// The control for a column's kind, holding `value`. `read()` gives what FinishCell takes: the text
// as typed, or for yes/no and choices the value itself.
function controlFor(column, value) {
  const { kind } = column;
  const label = `Edit ${column.name}`;
  if (kind.kind === 'yes_no' || kind.kind === 'choice') {
    const choices = choicesOf(kind, value);
    const select = h(
      'select',
      { 'aria-label': label },
      ...choices.map((choice, index) => h('option', { value: index }, choice.label)),
    );
    select.value = String(choices.findIndex((choice) => choice.value === value));
    return { element: select, read: () => choices[Number(select.value)].value };
  }
  const input = h('input', {
    type: kind.kind === 'date' ? 'date' : 'text',
    inputmode: kind.kind === 'number' || kind.kind === 'currency' ? 'decimal' : null,
    'aria-label': label,
  });
  input.value = String(value ?? '');
  // A date typed in part reads as empty. This text is refused, where empty would clear the value.
  return { element: input, read: () => (input.validity?.badInput ? 'unfinished' : input.value) };
}

/**
 * The editor of the one open cell. `send(event)` passes `finish_cell` and `cancel_cell` on. Returns:
 *
 * - `closeUnless(cell)`: takes the editor away unless it is of `cell`, the screen's open cell.
 * - `show(cell, place)`: opens the editor of `cell`, or shows how it fares now. What is typed is left
 *   alone. `place(cell)` gives `{ td, column }`, or nothing when the cell is not on screen.
 * - `holds(td)`: whether the editor is in `td`.
 * - `focus()`: puts the focus back in it.
 * - `state()`: `{ row, column, name, changed, refused }`, or `null` when no cell is open or its
 *   value is being saved. `changed` says whether closing it would lose something.
 * - `leave()`: the event that finishes the cell because the person went on to something else, or
 *   `null` when there is nothing to finish or this value was handed over before.
 */
export function createCellEditor({ send, setTimer = globalThis.setTimeout }) {
  let open = null;
  // Whether a press is going on, and whether it took the focus out of the cell.
  let pressed = false;
  let left = false;

  function finish(by) {
    const value = open.read();
    open.given = { value };
    left = false;
    return { event: 'finish_cell', value, by };
  }

  function leave() {
    if (!open || open.saving || (open.given && open.given.value === open.read())) return null;
    return finish('leave');
  }

  // Finishing redraws the table and can show a reason, which moves the rows below. While the person
  // presses something that would move it away under the pointer and lose the click, so it waits.
  // These are mouse events because a finger's press moves the focus only once the finger is up: the
  // browser then sends mousedown, mouseup and click.
  document.addEventListener('mousedown', () => {
    pressed = true;
  }, true);
  // The list of a select can swallow the release, so a key also ends the press, as does a choice.
  for (const end of ['mouseup', 'pointercancel', 'keydown']) document.addEventListener(end, release, true);
  function release() {
    pressed = false;
    // The click comes after this, and finishes the cell itself when it sends an event.
    if (left) setTimer(finishLeft, 0);
  }
  function finishLeft() {
    if (!left) return;
    left = false;
    const event = open && document.activeElement !== open.element ? leave() : null;
    if (event) send(event);
  }

  function start(cell, td, column) {
    const { element, read } = controlFor(column, cell.value);
    const reason = h('span', { id: REASON_ID, class: 'cell-reason', role: 'alert', hidden: true });
    const box = h('div', { class: 'cell-editor' }, element, reason);
    const started = {
      row: cell.row, column: cell.column, name: column.name, td, element, read, reason,
      first: read(), given: null, saving: false, refused: false,
    };
    open = started;
    left = false;
    element.addEventListener('keydown', (event) => {
      if (started.saving) {
        if (event.key !== 'Tab') event.preventDefault();
      } else if (event.isComposing) {
        // The key is for the input method.
      } else if (event.key === 'Enter') {
        event.preventDefault();
        // An Enter held down since the cell was opened must not close it again.
        if (!event.repeat) send(finish('enter'));
      } else if (event.key === 'Escape') {
        event.preventDefault();
        send({ event: 'cancel_cell' });
      }
    });
    // Not for an input: its change comes during the press that takes the focus away.
    if (element.tagName === 'SELECT') element.addEventListener('change', release);
    // A select cannot be read-only, and disabling it would take the focus away.
    element.addEventListener('mousedown', (event) => {
      if (started.saving) event.preventDefault();
    });
    element.addEventListener('blur', () => {
      // In another window the page keeps its active element: the person has not left the cell.
      if (open !== started || started.saving || document.activeElement === element) return;
      if (pressed) left = true;
      else send(finish('leave'));
    });
    td.dataset.editing = '';
    // What the cell showed stays in it unseen: column-widths.js measures that instead of the editor.
    started.stored = h('span', { hidden: true }, ...td.childNodes);
    td.replaceChildren(box, started.stored);
    element.focus();
    element.select?.();
  }

  return {
    closeUnless(cell) {
      if (!open || (cell && cell.row === open.row && cell.column === open.column)) return;
      const { td, stored } = open;
      open = null;
      td.replaceChildren(...stored.childNodes);
      delete td.dataset.editing;
    },
    show(cell, place) {
      if (!cell) return;
      if (!open) {
        const found = place(cell);
        if (!found) return;
        start(cell, found.td, found.column);
      }
      const { element, reason } = open;
      open.saving = cell.saving;
      open.refused = Boolean(cell.reason);
      element.readOnly = cell.saving;
      element.setAttribute('aria-busy', String(cell.saving));
      element.setAttribute('aria-invalid', String(open.refused));
      if (open.refused) element.setAttribute('aria-describedby', REASON_ID);
      else element.removeAttribute('aria-describedby');
      if (reason.textContent !== (cell.reason ?? '')) reason.textContent = cell.reason ?? '';
      reason.hidden = !open.refused;
    },
    holds: (td) => open?.td === td,
    focus: () => open?.element.focus(),
    state() {
      if (!open || open.saving) return null;
      const { row, column, name, refused } = open;
      return { row, column, name, changed: open.read() !== open.first, refused };
    },
    leave,
  };
}
