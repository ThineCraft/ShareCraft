// The names of the people and lookup items that filters tick. A view stores only their identifiers,
// so the names come from the rows on screen, from searches, or are looked for once.

import { harvestLabels } from './view-model.js';

// The most items one request names: as many as a query may pin.
const ITEMS_AT_ONCE = 50;

/**
 * Searches the people or items a person or lookup column can hold. Resolves to `[{ id, name }]`, or
 * to `null` when the search failed. `source` is `listSource` from list-source.js.
 */
export async function searchNames(source, column, text) {
  const person = column.kind.kind === 'person';
  const { status, body } = await (person ? source.people(column.id, text) : source.lookup(column.id, text));
  if (status !== 200) return null;
  return person ? body.people : body.items.map(({ id, shown }) => ({ id, name: shown }));
}

// The names of `ids`, as far as they can be found. People can only be searched by name, so for them
// it is whoever an empty search gives.
async function namesOf(source, column, ids) {
  if (column.kind.kind === 'person') return (await searchNames(source, column, '')) ?? [];
  const { list, shown } = column.kind;
  const parts = [];
  for (let at = 0; at < ids.length; at += ITEMS_AT_ONCE) {
    parts.push(source.items(list, ids.slice(at, at + ITEMS_AT_ONCE)));
  }
  return (await Promise.all(parts))
    .flatMap(({ status, body }) => (status === 200 ? body.pinned : []))
    .flatMap(({ id, values }) => (values[shown] ? [{ id, name: values[shown] }] : []));
}

/**
 * The names known on this page. `changed()` is called when `find` has found out more.
 *
 * - `get(id)`: the name, `null` when it could not be found, or `undefined` when it is not known yet.
 * - `set(id, name)` and `learn(rows)`: names that came with a search or with rows.
 * - `find(column, ids)`: looks for the names of `ids` that are not known, each once. Resolves when
 *   there is an answer for all of them.
 */
export function createLabels({ source, changed = () => {} }) {
  const names = new Map();
  // The search for each identifier that was looked for.
  const asked = new Map();

  return {
    get: (id) => names.get(id),
    set: (id, name) => names.set(id, name),
    learn: (rows) => harvestLabels(rows, names),
    find(column, ids) {
      const missing = ids.filter((id) => !names.has(id) && !asked.has(id));
      if (missing.length > 0) {
        const search = namesOf(source, column, missing).then((found) => {
          for (const { id, name } of found) names.set(id, name);
          for (const id of missing) if (!names.has(id)) names.set(id, null);
          changed();
        });
        for (const id of missing) asked.set(id, search);
      }
      return Promise.all(ids.map((id) => asked.get(id)));
    },
  };
}
