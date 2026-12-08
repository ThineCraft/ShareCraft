/** The status announced after saving a new or edited content type. */
export const typeSavedMessage = () => 'The content type was saved.';

/** Empty for a valid ISO-style currency code, otherwise a form refusal. */
export function currencyCodeProblem(code) {
  return /^[A-Z]{3}$/.test(code) ? '' : 'Use a currency code of three capital letters.';
}

/** The accessible name of a structure editor Add button. */
export const addLocationLabel = (location) => `Add to ${location}`;

/**
 * The query body that searches a lookup column's target list by its shown column, so a default
 * can be chosen before any list uses the column.
 */
export function lookupDefaultQuery(kind, text) {
  const needle = String(text ?? '').trim();
  return {
    filters: needle ? [{ column: kind.shown, condition: { op: 'contains', text: needle } }] : [],
    offset: 0,
    limit: 100,
    tz: 'UTC',
  };
}

/** The `{id, shown, list}` lookup values offered by a target-list query answer. */
export function lookupDefaultMatches(answer, kind) {
  const rows = Array.isArray(answer?.items) ? answer.items : [];
  return rows.flatMap((row) => {
    const item = row?.item && typeof row.item === 'object' ? row.item : row;
    const shown = item?.values?.[kind.shown];
    if (typeof item?.id !== 'string' || typeof shown !== 'string') return [];
    return [{ id: item.id, shown, list: kind.list }];
  });
}

/** Keeps focus on a usable move control when the moved row reaches an end. */
export function movedFocusAction(action, disabled) {
  if (!disabled) return action;
  return action === 'up' ? 'down' : 'up';
}
