const MAX_GROUP_DEPTH = 5;
const MAX_FIELDS = 200;

const clone = (value) => {
  if (Array.isArray(value)) return value.map(clone);
  if (value !== null && typeof value === 'object') {
    return Object.fromEntries(Object.entries(value).map(([key, entry]) => [key, clone(entry)]));
  }
  return value;
};

const fieldUse = (columnId) => ({
  column: columnId,
  required: false,
  hidden: false,
  default: null,
  read_only: false,
  indexed: false,
  unique: false,
});

const findGroup = (groups, id) => {
  for (const group of groups) {
    if (group.id === id) return group;
    const nested = findGroup(group.groups, id);
    if (nested) return nested;
  }
  return null;
};

const groupLevel = (groups, id, level = 1) => {
  for (const group of groups) {
    if (group.id === id) return level;
    const nested = groupLevel(group.groups, id, level + 1);
    if (nested !== null) return nested;
  }
  return null;
};

const countFields = (node) => node.fields.length + node.groups.reduce((total, group) => total + countFields(group), 0);

const hasColumn = (node, columnId) =>
  node.fields.some((field) => field.column === columnId) || node.groups.some((group) => hasColumn(group, columnId));

const removeFrom = (node, id) => {
  const fieldIndex = node.fields.findIndex((field) => field.column === id);
  if (fieldIndex !== -1) {
    node.fields.splice(fieldIndex, 1);
    return true;
  }
  const groupIndex = node.groups.findIndex((group) => group.id === id);
  if (groupIndex !== -1) {
    node.groups.splice(groupIndex, 1);
    return true;
  }
  return node.groups.some((group) => removeFrom(group, id));
};

const moveWithin = (node, id, delta) => {
  for (const [items, idOf] of [[node.fields, (field) => field.column], [node.groups, (group) => group.id]]) {
    const index = items.findIndex((item) => idOf(item) === id);
    if (index !== -1) {
      const destination = index + delta;
      if (destination >= 0 && destination < items.length) {
        const [item] = items.splice(index, 1);
        items.splice(destination, 0, item);
      }
      return true;
    }
  }
  return node.groups.some((group) => moveWithin(group, id, delta));
};

const updateUse = (node, columnId, patch) => {
  const index = node.fields.findIndex((field) => field.column === columnId);
  if (index !== -1) {
    node.fields[index] = { ...node.fields[index], ...clone(patch), column: columnId };
    return true;
  }
  return node.groups.some((group) => updateUse(group, columnId, patch));
};

const same = (left, right) => {
  if (Object.is(left, right)) return true;
  if (Array.isArray(left) || Array.isArray(right)) {
    return Array.isArray(left) && Array.isArray(right) && left.length === right.length && left.every((value, index) => same(value, right[index]));
  }
  if (left === null || right === null || typeof left !== 'object' || typeof right !== 'object') return false;
  const leftKeys = Object.keys(left);
  const rightKeys = Object.keys(right);
  return leftKeys.length === rightKeys.length && leftKeys.every((key) => Object.hasOwn(right, key) && same(left[key], right[key]));
};

/** The editable tree (`{ fields, groups }` of FieldUse records) of a resolved type's root group. */
export function fromResolved(root) {
  const group = (node) => ({
    fields: (node.fields ?? []).map((field) => clone(field.uses)),
    groups: (node.groups ?? []).map((child) => ({
      id: child.id,
      name: child.name,
      repeating: child.repeating,
      ...group(child),
    })),
  });
  return group(root);
}

/** A blank base type at `level`. */
export function emptyType(level) {
  return { level: clone(level), name: '', fields: [], groups: [] };
}

/** Adds `column` to the item (`groupId` null) or a group, with a default FieldUse. */
export function addField(type, groupId, column) {
  if (countFields(type) >= MAX_FIELDS) throw new RangeError('A type may have at most 200 fields.');
  if (!column?.id) throw new TypeError('A column with an id is required.');
  if (hasColumn(type, column.id)) throw new Error(`Column ${column.id} is already in the type.`);

  const result = clone(type);
  const target = groupId === null ? result : findGroup(result.groups, groupId);
  if (!target) throw new Error(`Group ${groupId} is not in the type.`);
  target.fields.push(fieldUse(column.id));
  return result;
}

/** Adds a group below the item (`parentId` null) or another group. */
export function addGroup(type, parentId, name, repeating) {
  const parentLevel = parentId === null ? 0 : groupLevel(type.groups, parentId);
  if (parentLevel === null) throw new Error(`Group ${parentId} is not in the type.`);
  if (parentLevel + 1 > MAX_GROUP_DEPTH) throw new RangeError('Groups may be nested at most 5 levels deep.');

  const result = clone(type);
  const parent = parentId === null ? result : findGroup(result.groups, parentId);
  parent.groups.push({ id: globalThis.crypto.randomUUID(), name, repeating: Boolean(repeating), fields: [], groups: [] });
  return result;
}

/** Removes a field by column id, or a group and all of its descendants. */
export function removeNode(type, id) {
  const result = clone(type);
  removeFrom(result, id);
  return result;
}

/** Moves a field or group by `delta` inside its own sibling array. */
export function moveNode(type, id, delta) {
  const result = clone(type);
  moveWithin(result, id, delta);
  return result;
}

/** Applies a partial FieldUse update without permitting its column id to change. */
export function setUse(type, columnId, patch) {
  const result = clone(type);
  updateUse(result, columnId, patch);
  return result;
}

/** Switches a group between single and repeating; the server decides whether an existing group may change. */
export function setGroupRepeating(type, groupId, repeating) {
  const result = clone(type);
  const group = findGroup(result.groups, groupId);
  if (group) group.repeating = Boolean(repeating);
  return result;
}

const indexChildren = (node) => ({
  fields: new Map(node.fields.map((field) => [field.column, field])),
  groups: new Map(node.groups.map((group) => [group.id, group])),
});

const removedChanges = (parent, edited, changes) => {
  const editedIndex = indexChildren(edited);
  for (const field of parent.fields) {
    if (!editedIndex.fields.has(field.column)) changes.push({ change: 'remove', id: field.column });
  }
  for (const group of parent.groups) {
    const editedGroup = editedIndex.groups.get(group.id);
    if (!editedGroup) changes.push({ change: 'remove', id: group.id });
    else removedChanges(group, editedGroup, changes);
  }
};

const addedAndChanged = (parent, edited, under, changes) => {
  const parentIndex = indexChildren(parent);
  for (const field of edited.fields) {
    const inherited = parentIndex.fields.get(field.column);
    if (!inherited) changes.push({ change: 'add_field', under, field: clone(field) });
    else if (!same(inherited, field)) changes.push({ change: 'change_use', column: field.column, field: clone(field) });
  }
  for (const group of edited.groups) {
    const inherited = parentIndex.groups.get(group.id);
    if (!inherited) changes.push({ change: 'add_group', under, group: clone(group) });
    else addedAndChanged(inherited, group, group.id, changes);
  }
};

/**
 * Returns the snake_case TypeChange records needed to turn `resolvedParent` into `edited`.
 * Sibling order is intentionally ignored because column order is a view change under D192.
 */
export function diffFromParent(resolvedParent, edited) {
  const changes = [];
  removedChanges(resolvedParent, edited, changes);
  addedAndChanged(resolvedParent, edited, null, changes);
  return changes;
}

/** The deepest group nesting level; an item with no groups has depth zero. */
export function depth(type) {
  const groupDepth = (groups) => groups.reduce((deepest, group) => Math.max(deepest, 1 + groupDepth(group.groups)), 0);
  return groupDepth(type.groups);
}
