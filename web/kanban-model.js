const copy = (value) => structuredClone(value);
const itemRecord = (row) => (row?.item && typeof row.item === 'object' ? row.item : row);
const versionOf = (row) => row?.version ?? itemRecord(row)?.version ?? null;

/** Writable, visible, single-choice fields at the item level. */
export function kanbanColumns(resolved) {
  return (resolved?.root?.fields ?? []).filter((field) => {
    const kind = field.column?.kind;
    return field.column
      && !field.uses?.hidden
      && !field.uses?.read_only
      && kind?.kind === 'choice'
      && !kind.multiple;
  });
}

/** Groups rows in stored lane order, then current choice order, ending with No value. */
export function lanes(view, field, items) {
  const choices = field?.column?.kind?.choices ?? [];
  const byValue = new Map(choices.map((choice) => [choice.value, choice]));
  const preferred = view?.kanban?.column === field?.column?.id ? view.kanban.order ?? [] : [];
  const values = [];
  const seen = new Set();
  for (const value of [...preferred, ...choices.map((choice) => choice.value)]) {
    if (!byValue.has(value) || seen.has(value)) continue;
    seen.add(value);
    values.push(value);
  }
  const result = values.map((value) => ({
    value,
    label: value,
    colour: byValue.get(value)?.colour ?? null,
    items: [],
  }));
  const empty = { value: null, label: 'No value', colour: null, items: [] };
  const lanesByValue = new Map(result.map((lane) => [lane.value, lane]));
  for (const row of items ?? []) {
    const value = itemRecord(row)?.values?.[field.column.id] ?? null;
    (lanesByValue.get(value) ?? empty).items.push(row);
  }
  return [...result, empty];
}

/** Builds the same one-field optimistic patch as a grid edit, or no-op for its current lane. */
export function drop(item, field, laneValue) {
  const current = itemRecord(item)?.values?.[field.column.id] ?? null;
  if (current === laneValue) return null;
  return {
    values: { [field.column.id]: laneValue },
    version: versionOf(item),
  };
}

/**
 * The sentence for a drop the server refused with `invalid_value`, naming the field through
 * `nameOf(columnId)` when it can; null for any other refusal.
 */
export function dropRefusal(result, nameOf = () => null) {
  if (result?.error !== 'invalid_value') return null;
  const reason = typeof result.data?.reason === 'string' && result.data.reason
    ? result.data.reason
    : 'Check this item’s values.';
  const name = result.data?.column ? nameOf(result.data.column) : null;
  return `The card was not moved. ${name ? `${name}: ` : ''}${reason}`;
}

/** Replaces one query row with the current item/version carried by a save or 409 answer. */
export function replaceItem(items, answer) {
  if (!answer?.item?.id) return copy(items ?? []);
  return (items ?? []).map((row) => itemRecord(row)?.id === answer.item.id
    ? { item: copy(answer.item), version: answer.version }
    : copy(row));
}

