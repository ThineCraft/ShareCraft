import { parseInput } from './list-values.js';

const EDITABLE_KINDS = new Set(['text', 'number', 'currency', 'date', 'yes_no', 'choice']);

const kindName = (column) => column?.kind?.kind ?? column?.kind;
const itemRecord = (row) => (row?.item && typeof row.item === 'object' ? row.item : row);

/** Whether one item-level field can be edited without opening the full item form. */
export function editable(field) {
  const column = field?.column;
  const kind = kindName(column);
  if (!column || field.uses?.hidden || field.uses?.read_only || !EDITABLE_KINDS.has(kind)) return false;
  if (kind === 'text' && column.kind?.multiline) return false;
  // A date and time is edited in the form, in the viewer's own time zone, not as raw UTC text.
  if (kind === 'date' && column.kind?.time) return false;
  return kind !== 'choice' || !column.kind?.multiple;
}

/** Captures the identity, optimistic version and raw text for one grid edit. */
export function startEdit(row, field) {
  const item = itemRecord(row);
  const value = item?.values?.[field.column.id];
  const edit = {
    itemId: item?.id ?? null,
    columnId: field.column.id,
    version: row?.version ?? item?.version ?? null,
    text: value === null || value === undefined ? '' : String(value),
  };
  Object.defineProperty(edit, 'field', { value: field });
  return edit;
}

/** Parses edited text with the shared item-value rules and builds a one-field PATCH body. */
export function finishEdit(edit, text) {
  if (!editable(edit?.field)) return { ok: false, reason: 'Open the item to edit this field.' };
  const parsed = parseInput(edit.field.column, text);
  if (!parsed.ok) return parsed;
  return {
    ok: true,
    patch: {
      values: { [edit.columnId]: parsed.value },
      version: edit.version,
    },
  };
}

/** aria-sort belongs only to the first key in a multi-column sort. */
export function primarySortAria(view, columnId) {
  const main = view?.sort?.[0];
  if (!main || main.column !== columnId) return null;
  return main.descending ? 'descending' : 'ascending';
}
