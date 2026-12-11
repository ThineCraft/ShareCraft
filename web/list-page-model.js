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

/**
 * Whether expanding a row must fetch the item again: nothing is cached, or the row's version
 * (query rows carry it) differs from the version the cached groups were read at.
 */
export function expandedNeedsFetch(cached, cachedVersion, rowVersion) {
  if (!cached) return true;
  return Boolean(rowVersion) && rowVersion !== cachedVersion;
}

/** Whether a page-level Escape should close the item panel rather than an open dialog. */
export function shouldCloseItemOnEscape(event, { panelHidden, dialogOpen }) {
  return event.key === 'Escape'
    && !panelHidden
    && !event.defaultPrevented
    && !event.target?.closest?.('dialog')
    && !dialogOpen;
}

/** Keeps a quiet structure notice current without polling more often than every ten seconds. */
export function createStructureWatcher(load, show, {
  setTimer = globalThis.setTimeout,
  clearTimer = globalThis.clearTimeout,
} = {}) {
  let pending = false;
  let timer = null;

  const cancel = () => {
    if (timer === null) return;
    clearTimer(timer);
    timer = null;
  };
  const schedule = () => {
    cancel();
    if (!pending) return;
    timer = setTimer(async () => {
      timer = null;
      await refresh();
    }, 10_000);
  };
  const apply = (value) => {
    pending = Boolean(value);
    show(pending);
    schedule();
  };
  const refresh = async () => {
    cancel();
    try {
      const result = await load();
      if (result?.ok) apply(result.pending);
      else schedule();
      return result;
    } catch {
      schedule();
      return { ok: false };
    }
  };

  return { apply, refresh };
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
