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

/** Keeps independent list-bin cursors per stage and appends each following page. */
export function createBinPager(stages, request) {
  let pages = new Map();
  const snapshot = () => ({
    ok: true,
    entries: stages.flatMap((stage) => pages.get(stage)?.entries ?? []),
    more: stages.some((stage) => pages.get(stage)?.more),
  });
  const load = async (reset) => {
    const nextPages = reset ? new Map() : new Map(pages);
    const wanted = stages.filter((stage) => !nextPages.has(stage) || nextPages.get(stage).more);
    const answers = await Promise.all(wanted.map(async (stage) => ({
      stage,
      answer: await request(stage, nextPages.get(stage)?.next ?? null),
    })));
    const failed = answers.find(({ answer }) => !answer.ok);
    if (failed) return { ok: false, error: failed.answer.error };
    for (const { stage, answer } of answers) {
      const previous = nextPages.get(stage)?.entries ?? [];
      nextPages.set(stage, {
        entries: [...previous, ...(answer.data?.entries ?? [])],
        more: Boolean(answer.data?.more),
        next: answer.data?.next ?? null,
      });
    }
    pages = nextPages;
    return snapshot();
  };
  return {
    reset: () => load(true),
    more: () => load(false),
  };
}
