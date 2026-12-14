// The names of the people and lookup items that filters tick. A view stores only their identifiers,
// so the names come from the rows on screen, from searches, or are looked for once.

// The most items one request names: as many as a query may pin.
const ITEMS_AT_ONCE = 50;

// What a name is kept under. A person has one name everywhere. An item goes by the field its lookup
// column shows, so two columns can call the same item differently.
const personKey = (id) => id;
const itemKey = (column, id) => `${column} ${id}`;
const keyOf = (column, id) => (column.kind.kind === 'person' ? personKey(id) : itemKey(column.id, id));

/**
 * Records the names of every person (`{id, name}`) and lookup item (`{id, shown}`) found in the
 * values of loaded query rows, their repeating-group entries included, into `names`.
 */
function harvest(rows, names) {
  const note = (column, value) => {
    for (const entry of Array.isArray(value) ? value : [value]) {
      if (!entry || typeof entry !== 'object' || typeof entry.id !== 'string') continue;
      if (typeof entry.name === 'string' && entry.name !== '') names.set(personKey(entry.id), entry.name);
      else if (typeof entry.shown === 'string' && entry.shown !== '') names.set(itemKey(column, entry.id), entry.shown);
    }
  };
  const walkEntry = (entry) => {
    for (const [column, value] of Object.entries(entry?.values ?? {})) note(column, value);
    for (const entries of Object.values(entry?.groups ?? {})) {
      if (Array.isArray(entries)) entries.forEach(walkEntry);
    }
  };
  for (const row of Array.isArray(rows) ? rows : []) {
    walkEntry(row?.item && typeof row.item === 'object' ? row.item : row);
  }
}

/**
 * The names known on this page, and the search for more. `source` is `listSource` from list-source.js.
 * `changed()` is called when `find` has its answers.
 *
 * - `of(column)`: the names in a person or lookup column, as `{ get(id) }`: the name, `null` when
 *   there is none to be found, or `undefined` when it is not known.
 * - `learn(rows)`: takes the names that came with rows.
 * - `search(column, text)`: the people or items a person or lookup column can hold. Resolves to
 *   `[{ id, name }]`, or to `null` when the search failed. The same search is sent once at a time.
 * - `find(column, ids, again)`: looks for the names of `ids` that are not known, each once. After a
 *   failure a name stays unknown, and only with `again` it is looked for once more. Resolves when
 *   there is an answer for all of them.
 */
export function createLabels({ source, changed = () => {} }) {
  const names = new Map();
  // The searches under way, by column and text.
  const running = new Map();
  // The request for each name that was looked for, and those whose request failed.
  const asked = new Map();
  const failed = new Set();

  async function request(column, text) {
    const person = column.kind.kind === 'person';
    const { status, body } = await (person ? source.people(column.id, text) : source.lookup(column.id, text));
    if (status !== 200) return null;
    const found = person ? body.people : body.items.map(({ id, shown }) => ({ id, name: shown }));
    for (const { id, name } of found) names.set(keyOf(column, id), name);
    return found;
  }

  function search(column, text) {
    const key = JSON.stringify([column.id, text]);
    if (!running.has(key)) running.set(key, request(column, text).finally(() => running.delete(key)));
    return running.get(key);
  }

  // Asks for items of a lookup's list by their identifiers. Resolves to whether there was an answer.
  async function nameItems(column, ids) {
    const { list, shown } = column.kind;
    const { status, body } = await source.items(list, ids);
    // The list is gone, or not for this person to see: its items have no names here.
    if (status === 404 || status === 403) return true;
    if (status !== 200) return false;
    for (const { id, values } of body.pinned) if (values[shown]) names.set(keyOf(column, id), values[shown]);
    return true;
  }

  async function ask(column, ids) {
    // People can only be searched by name, so for them it is whoever an empty search gives.
    const answered = column.kind.kind === 'person' ? await search(column, '') !== null : await nameItems(column, ids);
    for (const key of ids.map((id) => keyOf(column, id))) {
      if (names.has(key)) continue;
      if (answered) names.set(key, null);
      else failed.add(key);
    }
    changed();
  }

  return {
    of: (column) => ({ get: (id) => names.get(keyOf(column, id)) }),
    learn: (rows) => harvest(rows, names),
    search,
    find(column, ids, again = false) {
      const missing = ids.filter((id) => {
        const key = keyOf(column, id);
        return !names.has(key) && (!asked.has(key) || (again && failed.has(key)));
      });
      const size = column.kind.kind === 'person' ? missing.length : ITEMS_AT_ONCE;
      for (let at = 0; at < missing.length; at += size) {
        const part = missing.slice(at, at + size);
        const answer = ask(column, part);
        for (const key of part.map((id) => keyOf(column, id))) {
          failed.delete(key);
          asked.set(key, answer);
        }
      }
      return Promise.all(ids.map((id) => asked.get(keyOf(column, id))));
    },
  };
}
