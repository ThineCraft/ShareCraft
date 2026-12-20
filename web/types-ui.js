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

const number = (count, language = 'en') => new Intl.NumberFormat(language).format(count);
const plural = (count, one, many, language) => `${number(count, language)} ${count === 1 ? one : many}`;

/**
 * The renames a choice editor's rows make: `{ old: new }` for a renamed choice and `{ old: null }` for a
 * removed one. `original` are the choices' values before the edit; `rows` are `{from, value}` where `from`
 * is the old value a row came from (null for a row added now). Reordering and colours record nothing.
 */
export function choiceRenames(original, rows) {
  const kept = new Map(rows.filter((row) => row.from != null).map((row) => [row.from, row.value]));
  const renames = {};
  // A row added with the value of a removed choice is that choice again: it is kept, not removed.
  const typedAgain = new Set(rows.filter((row) => row.from == null).map((row) => row.value));
  for (const old of original) {
    if (!kept.has(old)) {
      if (!typedAgain.has(old)) renames[old] = null;
    }
    else if (kept.get(old) !== old) renames[old] = kept.get(old);
  }
  return renames;
}

/** Empty when the choice rows can be saved, otherwise the sentence for the person. */
export function choiceProblem(rows) {
  if (rows.length === 0) return 'Give at least one choice.';
  const seen = new Set();
  for (const row of rows) {
    if (row.value === '') return 'A choice cannot be empty.';
    if (seen.has(row.value)) return `The choice “${row.value}” appears twice.`;
    seen.add(row.value);
  }
  return '';
}

/** Whether two column kinds are the same, setting for setting and choice for choice (order counts). */
export function kindsEqual(left, right) {
  if (Object.is(left, right)) return true;
  if (Array.isArray(left) || Array.isArray(right)) {
    return Array.isArray(left) && Array.isArray(right) && left.length === right.length
      && left.every((value, index) => kindsEqual(value, right[index]));
  }
  if (left === null || right === null || typeof left !== 'object' || typeof right !== 'object') return false;
  const keys = Object.keys(left);
  return keys.length === Object.keys(right).length && keys.every((key) => Object.hasOwn(right, key) && kindsEqual(left[key], right[key]));
}

/**
 * The question asked before a kind change that is not in place: how many types, lists and items the new
 * column replaces the old one in, and how many values will not convert. `check` is the answer of
 * `POST /api/columns/{id}/check`.
 */
export function kindChangeConfirmText(name, check, language = 'en') {
  const where = `${plural(check.types, 'type', 'types', language)} (${plural(check.lists, 'list', 'lists', language)}, ${plural(check.items, 'item', 'items', language)})`;
  const head = `This makes a new column that replaces ${name} in ${where}.`;
  if (!check.unconvertible) return `${head} Every value will convert.`;
  const values = plural(check.unconvertible, 'value', 'values', language);
  return check.counted === false
    ? `${head} At least ${values} will not convert and will be flagged. The rest were not counted.`
    : `${head} ${values} will not convert and will be flagged.`;
}

/**
 * Saves a column of the gallery. A change of kind or choices is checked first; one that is not in place
 * asks `confirm(text)` before the PATCH. A change that stays in place, and one of the name, description
 * or group alone, goes straight to the PATCH. `request` is `api`; resolves to `{ ok, data, replaced }`, or
 * `{ ok: false, cancelled: true }`, or the failed answer.
 */
export async function saveColumnChange({ request, column, details, kind, renames = {}, confirm }) {
  const body = { ...details };
  if (kind && !kindsEqual(kind, column.kind)) {
    body.kind = kind;
    if (Object.keys(renames).length > 0) body.choice_renames = renames;
    const checked = await request('POST', `/columns/${encodeURIComponent(column.id)}/check`, {
      kind,
      choice_renames: body.choice_renames ?? {},
    });
    if (!checked.ok) return checked;
    if (checked.data?.in_place !== true && !(await confirm(kindChangeConfirmText(details.name || column.name, checked.data)))) {
      return { ok: false, cancelled: true };
    }
  }
  const answer = await request('PATCH', `/columns/${encodeURIComponent(column.id)}`, body);
  if (!answer.ok) return answer;
  return { ok: true, data: answer.data, replaced: Boolean(answer.data?.replaced) };
}

/** "Used by N lists", from `GET /api/types/{id}/usage`; empty when the answer is not there. */
export function usageText(usage, language = 'en') {
  if (!usage || typeof usage.lists !== 'number') return '';
  return `Used by ${plural(usage.lists, 'list', 'lists', language)}`;
}

const LIST_STATES = Object.freeze({ waiting: 'waiting', running: 'updating', done: 'updated', failed: 'failed' });

/**
 * What a type's card says while its newest update runs, from `GET /api/types/{id}/progress`:
 * `{ header: "4 of 7 lists updated", lines: [{ id, name, text, failed }], active }`, or null when there is no
 * update or all of it finished. `active` is true while any list may still wait or run: a visible one, or one the
 * person cannot see (it is counted in `of` and not done, and its state is not known).
 */
export function progressLines(progress, language = 'en') {
  if (!progress?.job || !(progress.done < progress.of)) return null;
  const lists = Array.isArray(progress.lists) ? progress.lists : [];
  const lines = lists.map((list) => {
    const state = LIST_STATES[list.state] ?? list.state;
    const detail = list.state === 'running' && list.total > 0
      ? `, ${number(list.copied, language)} of ${number(list.total, language)} items`
      : list.state === 'failed' && list.error ? `: ${list.error}` : '';
    return { id: list.id, name: list.name, text: `${list.name}: ${state}${detail}`, failed: list.state === 'failed' };
  });
  const hidden = progress.of - lists.length;
  if (hidden > 0) lines.push({ id: null, text: `${plural(hidden, 'more list', 'more lists', language)} you cannot see`, failed: false });
  return {
    header: `${number(progress.done, language)} of ${plural(progress.of, 'list', 'lists', language)} updated`,
    lines,
    active: progress.of - progress.done - lists.filter((list) => list.state === 'failed').length > 0,
  };
}

/** Keeps focus on a usable move control when the moved row reaches an end. */
export function movedFocusAction(action, disabled) {
  if (!disabled) return action;
  return action === 'up' ? 'down' : 'up';
}
