const clone = (value) => {
  if (Array.isArray(value)) return value.map(clone);
  if (value !== null && typeof value === 'object') {
    return Object.fromEntries(Object.entries(value).map(([key, entry]) => [key, clone(entry)]));
  }
  return value;
};

const entryName = (name) => {
  const singular = name.endsWith('ies')
    ? `${name.slice(0, -3)}y`
    : /(ches|shes|xes|zes|ses)$/i.test(name)
      ? name.slice(0, -2)
      : name.endsWith('s') && !/(ss|us|is)$/i.test(name)
        ? name.slice(0, -1)
        : name;
  return singular.charAt(0).toLowerCase() + singular.slice(1);
};

/** Names an Add button, including the parent entry when the group is nested. */
export function addButtonName(groupName, parentGroupName = null, parentIndex = null) {
  const where = parentGroupName === null || parentIndex === null
    ? ''
    : ` to ${entryName(parentGroupName)} ${parentIndex + 1}`;
  return `Add ${groupName}${where}`;
}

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

const groupsFor = (definitions, stored = {}, parentEntryId = null, parentEntryKey = null, path = 'root') => definitions.map((definition) => {
  const entries = stored[definition.id] ?? [];
  const groupPath = `${path}/${definition.id}`;
  return {
    id: definition.id,
    name: definition.name,
    repeating: definition.repeating,
    parentEntryKey,
    definition: clone(definition),
    entries: entries.length === 0 && !definition.repeating
      ? [newEntry(definition, parentEntryId, parentEntryKey, null, `${groupPath}/0`)]
      : entries.map((entry, index) => entryFor(definition, entry, parentEntryId, parentEntryKey, `${groupPath}/${index}`)),
  };
});

const localKey = (id, path) => id ?? `local:${path}`;

const entryFor = (definition, stored, parentEntryId, parentEntryKey, path) => {
  const id = stored.id ?? null;
  const key = localKey(id, path);
  return {
    id,
    key,
    parentEntryId,
    parentEntryKey,
    fields: fieldsFor(definition.fields, stored.values),
    groups: groupsFor(definition.groups, stored.groups, id, key, key),
  };
};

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

const newEntry = (definition, parentEntryId, parentEntryKey, id, path = id) => {
  const key = localKey(id, path);
  return {
    id,
    key,
    parentEntryId,
    parentEntryKey,
    fields: fieldsFor(definition.fields),
    groups: groupsFor(definition.groups, {}, id, key, key),
  };
};

const groupBelow = (groups, groupId, parentEntryKey) => {
  for (const group of groups) {
    if (group.id === groupId && parentEntryKey === null) return group;
    for (const entry of group.entries) {
      for (const nested of entry.groups) {
        if (nested.id === groupId && entry.key === parentEntryKey) return nested;
      }
      const found = groupBelow(entry.groups, groupId, parentEntryKey);
      if (found) return found;
    }
  }
  return null;
};

const addToGroup = (groups, groupId, parentEntryKey) => {
  for (const group of groups) {
    if (group.id === groupId && parentEntryKey === null) {
      if (group.entries.length >= 1000) throw new RangeError('A repeating group may have at most 1,000 entries.');
      group.entries.push(newEntry(group.definition, null, null, globalThis.crypto.randomUUID()));
      return true;
    }
    for (const entry of group.entries) {
      for (const nested of entry.groups) {
        if (nested.id === groupId && entry.key === parentEntryKey) {
          if (nested.entries.length >= 1000) throw new RangeError('A repeating group may have at most 1,000 entries.');
          nested.entries.push(newEntry(nested.definition, entry.id, entry.key, globalThis.crypto.randomUUID()));
          return true;
        }
      }
      if (addToGroup(entry.groups, groupId, parentEntryKey)) return true;
    }
  }
  return false;
};

/** Adds a lasting entry to a root group or beneath the stable local `parentEntryKey`. */
export function addEntry(model, groupId, parentEntryKey) {
  const group = groupBelow(model.groups, groupId, parentEntryKey);
  if (!group) throw new Error(`Group ${groupId} is not available below that entry.`);
  if (!group.repeating) return model;
  const result = clone(model);
  addToGroup(result.groups, groupId, parentEntryKey);
  return result;
}

const groupContainingEntry = (groups, entryKey) => {
  for (const group of groups) {
    if (group.entries.some((entry) => entry.key === entryKey)) return group;
    for (const entry of group.entries) {
      const found = groupContainingEntry(entry.groups, entryKey);
      if (found) return found;
    }
  }
  return null;
};

const editEntryArray = (groups, entryKey, edit) => {
  for (const group of groups) {
    const index = group.entries.findIndex((entry) => entry.key === entryKey);
    if (index !== -1) {
      edit(group.entries, index);
      return true;
    }
    for (const entry of group.entries) {
      if (editEntryArray(entry.groups, entryKey, edit)) return true;
    }
  }
  return false;
};

/** Moves an entry by `delta` inside its group while preserving every entry id. */
export function moveEntry(model, entryKey, delta) {
  if (groupContainingEntry(model.groups, entryKey)?.repeating === false) return model;
  const result = clone(model);
  editEntryArray(result.groups, entryKey, (entries, index) => {
    const destination = index + delta;
    if (destination < 0 || destination >= entries.length) return;
    const [entry] = entries.splice(index, 1);
    entries.splice(destination, 0, entry);
  });
  return result;
}

/** Removes an entry and its nested entries. */
export function removeEntry(model, entryKey) {
  if (groupContainingEntry(model.groups, entryKey)?.repeating === false) return model;
  const result = clone(model);
  editEntryArray(result.groups, entryKey, (entries, index) => entries.splice(index, 1));
  return result;
}

const valuesFor = (fields) => Object.fromEntries(fields.map((field) => [field.column.id, clone(field.value)]));

const inputGroups = (groups) => Object.fromEntries(groups.map((group) => [
  group.id,
  group.entries.map((entry) => ({
    ...(entry.id === null ? {} : { id: entry.id }),
    values: valuesFor(entry.fields),
    groups: inputGroups(entry.groups),
  })),
]));

/** Serializes the open form to the exact `{values, groups}` item-input shape. */
export function toInput(model) {
  return { values: valuesFor(model.fields), groups: inputGroups(model.groups) };
}
