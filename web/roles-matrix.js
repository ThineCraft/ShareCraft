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
