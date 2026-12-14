// The widths of the table's columns. The table has a fixed layout, so every column is exactly as wide
// as its <col> says, on every row. A column the view gives no width is as wide as its content, up to a
// limit; so are the columns that hold no field. The last column, `space`, has no width and takes
// what is left. A heading's edge changes a width: dragged, double-clicked to fit, or with the arrow
// keys.

import { h } from './common.js';

export const WIDTH_LIMITS = { min: 60, max: 800 };
const STEP = 10;
/** The widest a column gets by itself. */
const WIDEST_BY_CONTENT = 320;

const clampWidth = (px) => Math.min(WIDTH_LIMITS.max, Math.max(WIDTH_LIMITS.min, Math.round(px)));

/** The width after an arrow key, within the limits; `null` for any other key. */
export function widthAfterKey(width, key) {
  if (key !== 'ArrowLeft' && key !== 'ArrowRight') return null;
  return clampWidth(width + (key === 'ArrowRight' ? STEP : -STEP));
}

/**
 * A drag that began at `x` on the edge of a column `start` wide. `move(x)` answers the width with
 * the pointer at `x`. It counts from where the drag began, so the edge is under the pointer again
 * when that comes back from beyond a limit.
 */
export function widthDrag(start, x) {
  let width = start;
  return {
    move(to) {
      width = clampWidth(start + to - x);
      return width;
    },
    get width() {
      return width;
    },
    get changed() {
      return width !== start;
    },
  };
}

/**
 * How wide the content of each column is on one line, by the column's key. It is measured on an
 * unseen copy of the table, so it does not depend on the widths now, and nothing on screen moves.
 * The open cell counts with what it shows when closed, which cell-editor.js keeps after its editor.
 */
export function contentWidths(table) {
  const copy = table.cloneNode(true);
  copy.classList.add('measuring');
  for (const editor of copy.querySelectorAll('.cell-editor')) {
    editor.nextElementSibling.hidden = false;
    editor.remove();
  }
  for (const extra of copy.querySelectorAll('colgroup, .details-row')) extra.remove();
  const box = h('div', { class: 'table-measure', 'aria-hidden': 'true', inert: true }, copy);
  table.parentElement.append(box);
  const widths = new Map([...copy.querySelector('tr').children]
    .map((heading) => [heading.dataset.key, Math.ceil(heading.getBoundingClientRect().width)]));
  box.remove();
  return widths;
}

/**
 * Keeps the widths of `table`, whose <col> elements are the children of `cols`, each with its
 * column's `data-key`. `send(event)` passes `set_width` on. Returns
 * `{ handle(id), draw(view, columns, contentChanged) }`: the edge to put in a column's heading, and
 * the drawing of the widths of `columns`, the screen's head cells. While `view` (its identifier) and
 * the columns stay the same, a width that comes from the content only grows, so the columns don't
 * shift with every page or save.
 */
export function createColumnWidths({ table, cols, send, measure = contentWidths }) {
  const handles = new Map();
  let columns = [];
  // The widest content of each column so far, and the view and columns it was measured for.
  let content = new Map();
  let measuredFor = null;
  // The edge being dragged: `{ id, pointer, at }`, where `at` is a `widthDrag`.
  let drag = null;

  const widthOf = (id) =>
    columns.find((cell) => cell.column.id === id).width
      ?? Math.min(WIDEST_BY_CONTENT, clampWidth(content.get(id)));

  function lay() {
    const shown = new Map(content);
    for (const { column } of columns) shown.set(column.id, drag?.id === column.id ? drag.at.width : widthOf(column.id));
    let total = 0;
    for (const col of cols.children) {
      if (col.dataset.key === 'space') continue;
      const width = shown.get(col.dataset.key);
      col.style.width = `${width}px`;
      total += width;
    }
    table.style.width = `${total}px`;
    for (const { column } of columns) {
      const handle = handles.get(column.id);
      const readout = handle.firstElementChild;
      handle.setAttribute('aria-label', `Resize ${column.name}`);
      handle.setAttribute('aria-valuenow', String(shown.get(column.id)));
      readout.hidden = drag?.id !== column.id;
      readout.textContent = `${shown.get(column.id)} px`;
    }
  }

  function handle(id) {
    const element = h(
      'span',
      {
        class: 'resize',
        role: 'separator',
        tabindex: '0',
        'aria-orientation': 'vertical',
        'aria-valuemin': WIDTH_LIMITS.min,
        'aria-valuemax': WIDTH_LIMITS.max,
      },
      h('span', { class: 'width-readout', 'aria-hidden': 'true', hidden: true }),
    );
    handles.set(id, element);

    const change = (px) => {
      if (px !== widthOf(id)) send({ event: 'set_width', column: id, px });
      lay();
    };
    const dragged = (event) => drag?.id === id && drag.pointer === event.pointerId;
    const cancel = () => {
      drag = null;
      lay();
    };
    element.addEventListener('pointerdown', (event) => {
      if (event.button !== 0 || drag) return;
      // Without this the press would select text. It also keeps the focus away, so that is set here:
      // Escape must reach this element.
      event.preventDefault();
      element.focus();
      element.setPointerCapture?.(event.pointerId);
      drag = { id, pointer: event.pointerId, at: widthDrag(widthOf(id), event.clientX) };
      lay();
    });
    element.addEventListener('pointermove', (event) => {
      if (!dragged(event)) return;
      drag.at.move(event.clientX);
      lay();
    });
    element.addEventListener('pointerup', (event) => {
      if (!dragged(event)) return;
      const { at } = drag;
      cancel();
      if (at.changed) change(at.width);
    });
    for (const lost of ['pointercancel', 'lostpointercapture']) {
      element.addEventListener(lost, (event) => {
        if (dragged(event)) cancel();
      });
    }
    element.addEventListener('dblclick', () => change(clampWidth(measure(table).get(id))));
    element.addEventListener('keydown', (event) => {
      if (drag) {
        if (event.key !== 'Escape') return;
        event.preventDefault();
        cancel();
        return;
      }
      const width = widthAfterKey(widthOf(id), event.key);
      if (width === null) return;
      event.preventDefault();
      change(width);
    });
    return element;
  }

  return {
    handle,
    draw(view, shown, contentChanged) {
      columns = shown;
      const now = JSON.stringify([view, columns.map((cell) => cell.column.id)]);
      if (measuredFor !== now) content = new Map();
      if (measuredFor !== now || contentChanged) {
        measuredFor = now;
        for (const [key, width] of measure(table)) content.set(key, Math.max(width, content.get(key) ?? 0));
      }
      if (drag && !columns.some((cell) => cell.column.id === drag.id)) drag = null;
      lay();
    },
  };
}
