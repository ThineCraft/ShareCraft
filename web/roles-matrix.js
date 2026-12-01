// Roles at a glance: every role against every permission, as a table at the top of Roles, so
// the differences between roles show without reading each line. Pure and tested: `roleMatrix`.

/** What each permission lets a person do, in a few words (the column headings' second line). */
export const PERM_HELP = Object.freeze({
  view: 'open and download',
  add: 'upload and create',
  edit: 'change and rename',
  delete: 'move to the recycle bin',
  manage_access: 'share and set who has access',
  manage_site: "change the site's settings",
});

/**
 * The matrix of `roles` (`[{ id, name, builtin, perms }]`) against `perms`: `[{ id, name,
 * builtin, held: [bool per perm], count }]`, built-in roles first in the order they came, then
 * custom ones by how much they allow and then by name. A permission a role holds that is not in
 * `perms` is ignored.
 */
export function roleMatrix(roles, perms) {
  const rows = (Array.isArray(roles) ? roles : []).map((role, order) => {
    const held = perms.map((perm) => (role.perms ?? []).includes(perm));
    return { id: role.id, name: role.name, builtin: Boolean(role.builtin), held, count: held.filter(Boolean).length, order };
  });
  rows.sort((a, b) => {
    if (a.builtin !== b.builtin) return a.builtin ? -1 : 1;
    if (a.builtin) return a.order - b.order;
    return b.count - a.count || String(a.name).localeCompare(String(b.name));
  });
  return rows.map(({ order, ...row }) => row);
}

/** The longest a role's name may be. */
export const ROLE_NAME_MAX = 60;

/**
 * A free name for a copy of the role `name` among `roles`: "Editor (copy)", then "Editor (copy
 * 2)" and on, cut so that it stays within ROLE_NAME_MAX. Names are compared ignoring case.
 */
export function copyName(name, roles) {
  const taken = new Set((Array.isArray(roles) ? roles : []).map((role) => String(role.name).toLocaleLowerCase()));
  for (let n = 1; ; n += 1) {
    const suffix = n === 1 ? ' (copy)' : ` (copy ${n})`;
    const candidate = `${String(name).slice(0, ROLE_NAME_MAX - suffix.length).trimEnd()}${suffix}`;
    if (!taken.has(candidate.toLocaleLowerCase())) return candidate;
  }
}