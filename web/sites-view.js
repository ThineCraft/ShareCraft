// The administrators' Sites page views: quick views with counts, sort orders and each site's
// storage meter (against its quota, or against the largest site when it has none). Pure, tested.

/** A site at or over this share of its quota is "near its quota". */
export const NEAR_QUOTA = 0.9;

const full = (site) => (site.quota ? site.used / site.quota : null);

/** The quick views, in order: `test(site)` keeps a site. */
export const SITE_VIEWS = Object.freeze([
  { key: 'all', label: 'All', test: () => true },
  { key: 'active', label: 'Active', test: (s) => s.state === 'active' },
  { key: 'archived', label: 'Archived', test: (s) => s.state === 'archived' },
  { key: 'deleted', label: 'Deleted', test: (s) => s.state === 'deleted' },
  { key: 'hubs', label: 'Hubs', test: (s) => s.is_hub && s.state !== 'deleted' },
  { key: 'ownerless', label: 'No enabled owner', test: (s) => s.state !== 'deleted' && s.owners === 0 },
  { key: 'near', label: 'Near their quota', test: (s) => s.state !== 'deleted' && (full(s) ?? 0) >= NEAR_QUOTA },
  { key: 'connected', label: 'Connected storage', test: (s) => s.state !== 'deleted' && (Number(s.connected) || 0) > 0 },
]);

const byName = (a, b) => String(a.name).localeCompare(String(b.name), undefined, { sensitivity: 'base' });

/** The sort orders. */
export const SITE_SORTS = Object.freeze([
  { key: 'name', label: 'Name', compare: byName },
  { key: 'largest', label: 'Largest first', compare: (a, b) => (b.used - a.used) || byName(a, b) },
  { key: 'fullest', label: 'Fullest first', compare: (a, b) => ((full(b) ?? -1) - (full(a) ?? -1)) || (b.used - a.used) || byName(a, b) },
]);

export function siteViewOf(key) {
  return SITE_VIEWS.find((view) => view.key === key) ?? SITE_VIEWS[0];
}
export function siteSortOf(key) {
  return SITE_SORTS.find((sort) => sort.key === key) ?? SITE_SORTS[0];
}

/** `sites` in view `view`, sorted by `sort`. A new array. */
export function sitesIn(sites, { view, sort } = {}) {
  const keep = siteViewOf(view).test;
  return (Array.isArray(sites) ? sites : []).filter(keep).sort(siteSortOf(sort).compare);
}

/** How many sites each view holds. */
export function siteViewCounts(sites) {
  const counts = {};
  for (const view of SITE_VIEWS) counts[view.key] = (sites ?? []).filter(view.test).length;
  return counts;
}

/**
 * A site's storage meter: `fraction` (0 to 1) of its quota, or of the `largest` site's use when
 * it has no quota (`relative`), and its `tone`: 'stop' at or over the quota, 'warn' near it, ''.
 */
export function usageMeter(site, largest) {
  const share = full(site);
  if (share != null) {
    return { fraction: Math.min(1, share), relative: false, tone: share >= 1 ? 'stop' : share >= NEAR_QUOTA ? 'warn' : '', percent: Math.round(share * 100) };
  }
  const fraction = largest > 0 ? Math.min(1, site.used / largest) : 0;
  return { fraction, relative: true, tone: '', percent: null };
}

/**
 * `sites` with each one's connected libraries counted from `libraries` (rows of GET
 * /api/admin/sources): `connected`, and `failing` for those out of step.
 */
export function withConnections(sites, libraries, isFailing = () => false) {
  const counts = new Map();
  for (const row of Array.isArray(libraries) ? libraries : []) {
    const id = row.site?.id;
    const entry = counts.get(id) ?? { connected: 0, failing: 0 };
    entry.connected += 1;
    if (isFailing(row)) entry.failing += 1;
    counts.set(id, entry);
  }
  return (Array.isArray(sites) ? sites : []).map((site) => ({ ...site, ...(counts.get(site.id) ?? { connected: 0, failing: 0 }) }));
}