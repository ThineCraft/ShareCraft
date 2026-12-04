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

/** Reload options for an acknowledged item conflict; no second discard question is needed. */
export function conflictReloadOptions() {
  return { discard: false };
}
