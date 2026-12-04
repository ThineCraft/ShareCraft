const clone = (value) => {
  if (Array.isArray(value)) return value.map(clone);
  if (value !== null && typeof value === 'object') {
    return Object.fromEntries(Object.entries(value).map(([key, entry]) => [key, clone(entry)]));
  }
  return value;
};

const initialValue = ({ column, uses }, values) => {
  if (Object.hasOwn(values, column.id)) return clone(values[column.id]);
  if (uses.default !== null && uses.default !== undefined) return clone(uses.default);
  if (column.kind.kind === 'yes_no') return column.kind.default;
  return null;
};

const fieldsFor = (definitions, values = {}) => definitions.map((definition) => ({
  column: clone(definition.column),
  uses: clone(definition.uses),
  value: initialValue(definition, values),
}));

const groupsFor = (definitions, stored = {}, parentEntryId = null) => definitions.map((definition) => {
  const entries = stored[definition.id] ?? [];
  return {
    id: definition.id,
    name: definition.name,
    repeating: definition.repeating,
    definition: clone(definition),
    entries: entries.length === 0 && !definition.repeating
      ? [newEntry(definition, parentEntryId)]
      : entries.map((entry) => entryFor(definition, entry, parentEntryId)),
  };
});

const entryFor = (definition, stored, parentEntryId) => ({
  id: stored.id,
  parentEntryId,
  fields: fieldsFor(definition.fields, stored.values),
  groups: groupsFor(definition.groups, stored.groups, stored.id),
});

/** Builds the drawable, nested field-and-entry model for an open item. */
export function formModel(resolved, item = null) {
  const stored = item ?? {};
  return {
    id: stored.id ?? null,
    version: stored.version ?? null,
    type: { id: resolved.id, version: resolved.version },
    fields: fieldsFor(resolved.root.fields, stored.values),
    groups: groupsFor(resolved.root.groups, stored.groups),
  };
}

const newEntry = (definition, parentEntryId) => {
  const id = globalThis.crypto.randomUUID();
  return {
    id,
    parentEntryId,
    fields: fieldsFor(definition.fields),
    groups: groupsFor(definition.groups, {}, id),
  };
};

const addToGroup = (groups, groupId, parentEntryId) => {
  for (const group of groups) {
    if (group.id === groupId && parentEntryId === null) {
      if (group.entries.length >= 1000) throw new RangeError('A repeating group may have at most 1,000 entries.');
      group.entries.push(newEntry(group.definition, null));
      return true;
    }
    for (const entry of group.entries) {
      for (const nested of entry.groups) {
        if (nested.id === groupId && entry.id === parentEntryId) {
          if (nested.entries.length >= 1000) throw new RangeError('A repeating group may have at most 1,000 entries.');
          nested.entries.push(newEntry(nested.definition, entry.id));
          return true;
        }
      }
      if (addToGroup(entry.groups, groupId, parentEntryId)) return true;
    }
  }
  return false;
};

/** Adds a lasting entry to a root group or beneath `parentEntryId`. */
export function addEntry(model, groupId, parentEntryId) {
  const result = clone(model);
  if (!addToGroup(result.groups, groupId, parentEntryId)) throw new Error(`Group ${groupId} is not available below that entry.`);
  return result;
}

const editEntryArray = (groups, entryId, edit) => {
  for (const group of groups) {
    const index = group.entries.findIndex((entry) => entry.id === entryId);
    if (index !== -1) {
      edit(group.entries, index);
      return true;
    }
    for (const entry of group.entries) {
      if (editEntryArray(entry.groups, entryId, edit)) return true;
    }
  }
  return false;
};

/** Moves an entry by `delta` inside its group while preserving every entry id. */
export function moveEntry(model, entryId, delta) {
  const result = clone(model);
  editEntryArray(result.groups, entryId, (entries, index) => {
    const destination = index + delta;
    if (destination < 0 || destination >= entries.length) return;
    const [entry] = entries.splice(index, 1);
    entries.splice(destination, 0, entry);
  });
  return result;
}

/** Removes an entry and its nested entries. */
export function removeEntry(model, entryId) {
  const result = clone(model);
  editEntryArray(result.groups, entryId, (entries, index) => entries.splice(index, 1));
  return result;
}

const valuesFor = (fields) => Object.fromEntries(fields.map((field) => [field.column.id, clone(field.value)]));

const inputGroups = (groups) => Object.fromEntries(groups.map((group) => [
  group.id,
  group.entries.map((entry) => ({
    id: entry.id,
    values: valuesFor(entry.fields),
    groups: inputGroups(entry.groups),
  })),
]));

/** Serializes the open form to the exact `{values, groups}` item-input shape. */
export function toInput(model) {
  return { values: valuesFor(model.fields), groups: inputGroups(model.groups) };
}
