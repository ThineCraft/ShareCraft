const MIN_COLUMN_WIDTH = 60;
const MAX_COLUMN_WIDTH = 800;
const MAX_SORT_KEYS = 5;
const MAX_PINS = 50;

export const RELATIVE_PERIODS = Object.freeze([
  Object.freeze({ id: 'today', label: 'Today' }),
  Object.freeze({ id: 'yesterday', label: 'Yesterday' }),
  Object.freeze({ id: 'this_week', label: 'This week' }),
  Object.freeze({ id: 'last_week', label: 'Last week' }),
  Object.freeze({ id: 'this_month', label: 'This month' }),
  Object.freeze({ id: 'last_month', label: 'Last month' }),
  Object.freeze({ id: 'this_year', label: 'This year' }),
  Object.freeze({ id: 'last_year', label: 'Last year' }),
]);

const relativeLabels = new Map(RELATIVE_PERIODS.map(({ id, label }) => [id, label]));

const copy = (value) => structuredClone(value);

const sameJson = (left, right) => {
  if (Object.is(left, right)) return true;
  if (left === null || right === null || typeof left !== 'object' || typeof right !== 'object') {
    return false;
  }
  if (Array.isArray(left) || Array.isArray(right)) {
    return Array.isArray(left)
      && Array.isArray(right)
      && left.length === right.length
      && left.every((value, index) => sameJson(value, right[index]));
  }
  const keys = Object.keys(left);
  return keys.length === Object.keys(right).length
    && keys.every((key) => Object.hasOwn(right, key) && sameJson(left[key], right[key]));
};

/** A local, unsaved view of the visible item fields in their type order. */
export function defaultView(resolved) {
  const fields = resolved?.root?.fields ?? [];
  return {
    id: null,
    name: 'All items',
    parent: null,
    columns: fields
      .filter((field) => field.column && typeof field.column === 'object' && !field.uses?.hidden)
      .map((field) => ({ column: field.column.id, width: null })),
    filters: [],
    sort: [],
    page_size: 50,
    mode: 'table',
    kanban: null,
    pinned: [],
  };
}

/** The serialized condition operators accepted by one column kind. */
export function conditionsFor(column) {
  const kind = column?.kind?.kind ?? column?.kind;
  switch (kind) {
    case 'text':
      return ['contains'];
    case 'number':
    case 'currency':
      return ['range'];
    case 'date':
      return ['between', 'relative'];
    case 'yes_no':
      return ['is'];
    case 'choice':
      return ['any_of'];
    case 'person':
    case 'lookup':
      return ['any_of_ids'];
    default:
      return [];
  }
}

/** Removes settings that no longer fit the resolved type. */
export function fitToType(view, resolved) {
  const next = copy(view);
  const visible = new Map(
    (resolved?.root?.fields ?? [])
      .filter((field) => field.column && typeof field.column === 'object' && !field.uses?.hidden)
      .map((field) => [field.column.id, field.column]),
  );
  const filterCount = next.filters.length;
  const sortCount = next.sort.length;

  next.columns = next.columns.filter((entry) => visible.has(entry.column));
  next.filters = next.filters.filter((filter) => {
    const column = visible.get(filter.column);
    return column && conditionsFor(column).includes(filter.condition?.op);
  });
  next.sort = next.sort.filter((key) => visible.has(key.column));

  return {
    view: next,
    dropped: filterCount - next.filters.length + sortCount - next.sort.length,
  };
}

/** Replaces one column's filter, or removes it when `condition` is null. */
export function setFilter(view, columnId, condition) {
  const next = copy(view);
  const index = next.filters.findIndex((filter) => filter.column === columnId);
  if (condition === null) {
    if (index !== -1) next.filters.splice(index, 1);
    return next;
  }
  const filter = { column: columnId, condition: copy(condition) };
  if (index === -1) next.filters.push(filter);
  else next.filters[index] = filter;
  return next;
}

/** Cycles one key through ascending, descending and off. */
export function cycleSort(view, columnId, additive) {
  const next = copy(view);
  const index = next.sort.findIndex((key) => key.column === columnId);
  const current = index === -1 ? null : next.sort[index];

  if (!additive) {
    if (current === null) next.sort = [{ column: columnId, descending: false }];
    else if (!current.descending) next.sort = [{ column: columnId, descending: true }];
    else next.sort = [];
    return next;
  }

  if (current === null) {
    if (next.sort.length < MAX_SORT_KEYS) next.sort.push({ column: columnId, descending: false });
  } else if (!current.descending) {
    next.sort[index] = { column: columnId, descending: true };
  } else {
    next.sort.splice(index, 1);
  }
  return next;
}

/** Moves a visible column by `delta` positions, stopping at either end. */
export function moveColumn(view, columnId, delta) {
  const next = copy(view);
  const index = next.columns.findIndex((entry) => entry.column === columnId);
  if (index === -1 || !Number.isFinite(delta)) return next;
  const target = Math.max(0, Math.min(next.columns.length - 1, index + Math.trunc(delta)));
  if (target === index) return next;
  const [entry] = next.columns.splice(index, 1);
  next.columns.splice(target, 0, entry);
  return next;
}

/** Hides a visible column, or adds a hidden column at the end. */
export function toggleColumn(view, columnId) {
  const next = copy(view);
  const index = next.columns.findIndex((entry) => entry.column === columnId);
  if (index === -1) next.columns.push({ column: columnId, width: null });
  else next.columns.splice(index, 1);
  return next;
}

/** Sets a whole-pixel column width within the stored 60..800 limit. */
export function setWidth(view, columnId, px) {
  const next = copy(view);
  const column = next.columns.find((entry) => entry.column === columnId);
  if (!column || !Number.isFinite(px)) return next;
  column.width = Math.max(MIN_COLUMN_WIDTH, Math.min(MAX_COLUMN_WIDTH, Math.round(px)));
  return next;
}

/** Adds or removes a pinned item, refusing a fifty-first pin. */
export function togglePin(view, itemId) {
  const next = copy(view);
  const index = next.pinned.indexOf(itemId);
  if (index !== -1) next.pinned.splice(index, 1);
  else if (next.pinned.length < MAX_PINS) next.pinned.push(itemId);
  return next;
}

/** Copies current parent settings while retaining the personal view's identity and link. */
export function resetToParent(personal, parent) {
  return {
    id: personal.id,
    name: personal.name,
    parent: personal.parent,
    columns: copy(parent.columns),
    filters: copy(parent.filters),
    sort: copy(parent.sort),
    page_size: parent.page_size,
    mode: parent.mode,
    kanban: copy(parent.kanban),
    pinned: copy(parent.pinned),
  };
}

/** Builds the query body, omitting unchanged overrides when the saved view is available. */
export function toQuery(view, offset, tz, saved) {
  const compareSaved = Boolean(view.id && saved);
  return {
    ...(view.id ? { view: view.id } : {}),
    ...(!compareSaved || !sameJson(view.filters, saved.filters) ? { filters: copy(view.filters) } : {}),
    ...(!compareSaved || !sameJson(view.sort, saved.sort) ? { sort: copy(view.sort) } : {}),
    offset,
    limit: view.page_size,
    tz,
  };
}

const collectColumns = (group, columns) => {
  for (const field of group?.fields ?? []) {
    if (field.column && typeof field.column === 'object') columns.set(field.column.id, field.column);
  }
  for (const child of group?.groups ?? []) collectColumns(child, columns);
  return columns;
};

const shownNumber = (value, locale) => {
  const number = Number(value);
  return Number.isFinite(number) ? new Intl.NumberFormat(locale).format(number) : String(value);
};

const boundedText = (minimum, maximum, locale, format = (value) => shownNumber(value, locale)) => {
  const hasMinimum = minimum !== null && minimum !== undefined && minimum !== '';
  const hasMaximum = maximum !== null && maximum !== undefined && maximum !== '';
  if (hasMinimum && hasMaximum) return `${format(minimum)}–${format(maximum)}`;
  if (hasMinimum) return `At least ${format(minimum)}`;
  if (hasMaximum) return `At most ${format(maximum)}`;
  return 'Any value';
};

const conditionText = (condition, locale) => {
  switch (condition?.op) {
    case 'contains':
      return String(condition.text ?? '');
    case 'range':
      return boundedText(condition.min, condition.max, locale);
    case 'between':
      return boundedText(condition.from, condition.to, locale, String);
    case 'relative':
      return relativeLabels.get(condition.period) ?? String(condition.period ?? '');
    case 'is':
      return condition.value ? 'Yes' : 'No';
    case 'any_of':
      return (condition.values ?? []).join(', ');
    case 'any_of_ids':
      return (condition.ids ?? []).join(', ');
    default:
      return '';
  }
};

/** Gives each active filter a concise, localized chip label. */
export function filterChips(view, resolved, locale) {
  const columns = collectColumns(resolved?.root, new Map());
  return view.filters.flatMap((filter) => {
    const column = columns.get(filter.column);
    if (!column) return [];
    return [{ columnId: filter.column, text: `${column.name}: ${conditionText(filter.condition, locale)}` }];
  });
}
