// Quarantine (quarantine.html), for administrators: the figures above the list and its views and
// orders. Pure and tested: `quarantineSummary`, `quarantineIn`, `QUARANTINE_VIEWS`.

/** The quick views above the list. */
export const QUARANTINE_VIEWS = Object.freeze([
  { key: 'all', label: 'All', test: () => true },
  { key: 'threats', label: 'Threats found', test: (entry) => entry.scan === 'infected' },
  { key: 'unchecked', label: 'Not checked', test: (entry) => entry.scan !== 'infected' },
  { key: 'orphans', label: 'No file names it', test: (entry) => (entry.documents ?? []).length === 0 },
]);

/** The orders the list can take. */
export const QUARANTINE_SORTS = Object.freeze([
  { key: 'newest', label: 'Newest first' },
  { key: 'largest', label: 'Largest first' },
  { key: 'files', label: 'Most files first' },
]);

const viewOf = (key) => QUARANTINE_VIEWS.find((v) => v.key === key) ?? QUARANTINE_VIEWS[0];
export const quarantineSortOf = (key) => QUARANTINE_SORTS.find((s) => s.key === key) ?? QUARANTINE_SORTS[0];
export const quarantineViewOf = viewOf;

/**
 * The figures: `{ held, threats, bytes, files, live, oldest }`: how much is held, how many have a
 * threat, their size, the files holding them (and how many of those are not in the recycle bin),
 * and when the longest-held one was checked.
 */
export function quarantineSummary(entries) {
  const list = Array.isArray(entries) ? entries : [];
  let bytes = 0;
  let files = 0;
  let live = 0;
  let threats = 0;
  let oldest = null;
  for (const entry of list) {
    bytes += Number(entry.size) || 0;
    const docs = entry.documents ?? [];
    files += docs.length;
    live += docs.filter((doc) => !doc.deleted).length;
    if (entry.scan === 'infected') threats += 1;
    if (entry.scanned_at && (oldest === null || entry.scanned_at < oldest)) oldest = entry.scanned_at;
  }
  return { held: list.length, threats, bytes, files, live, oldest };
}

/** How many each view would show. */
export function quarantineCounts(entries) {
  const list = Array.isArray(entries) ? entries : [];
  return Object.fromEntries(QUARANTINE_VIEWS.map((view) => [view.key, list.filter(view.test).length]));
}

/** The entries `view` keeps, in `sort` order. */
export function quarantineIn(entries, { view = 'all', sort = 'newest' } = {}) {
  const chosen = viewOf(view);
  const at = (entry) => entry.scanned_at ?? '';
  const order = {
    newest: (a, b) => at(b).localeCompare(at(a)),
    largest: (a, b) => (Number(b.size) || 0) - (Number(a.size) || 0) || at(b).localeCompare(at(a)),
    files: (a, b) => (b.documents ?? []).length - (a.documents ?? []).length || at(b).localeCompare(at(a)),
  }[quarantineSortOf(sort).key];
  return (Array.isArray(entries) ? entries : []).filter(chosen.test).sort(order);
}