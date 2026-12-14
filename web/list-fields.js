// The fields and columns of a list's content type, as `GET /lists/{id}` gives it in `resolved`.

/** Resolves route fields that carry full column records, while retaining ID-only compatibility. */
export function hydrateResolved(source, columns) {
  return { ...source, root: hydrateGroup(source.root, columns) };
}

function hydrateGroup(group, columns) {
  return {
    ...group,
    fields: (group.fields ?? []).map((field) => ({
      ...field,
      column: field.column && typeof field.column === 'object'
        ? field.column
        : columns.get(field.column) ?? null,
    })),
    groups: (group.groups ?? []).map((child) => hydrateGroup(child, columns)),
  };
}

/** The non-hidden item-level fields used as list table columns. */
export function visibleRootFields(resolved) {
  return resolved.root.fields.filter((field) => !field.uses.hidden && field.column);
}

/** Adds the columns of `group` and of the groups in it to the map `columns`, by identifier. */
export const collectColumns = (group, columns) => {
  for (const field of group?.fields ?? []) {
    if (field.column && typeof field.column === 'object') columns.set(field.column.id, field.column);
  }
  for (const child of group?.groups ?? []) collectColumns(child, columns);
  return columns;
};
