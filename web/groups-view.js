// How a group is summed up on the folded Groups list: where it belongs, how many are in it and
// the first few faces. Pure and tested: `groupSummary`.

/** How many faces a folded group shows before "+N". */
export const FACES = 5;

/**
 * The summary line of `group` (`{ name, site, member_count, can_manage }`) and its `members`
 * (`[{ id, name, email }]`, absent when the viewer cannot see them): `{ kind, count, faces,
 * more, empty }`. `faces` are the first FACES members by name; `more` how many are left out.
 */
export function groupSummary(group, members) {
  const total = Number(group?.member_count) || 0;
  const list = Array.isArray(members) ? [...members] : [];
  list.sort((a, b) => String(a.name || a.email).localeCompare(String(b.name || b.email)));
  const faces = list.slice(0, FACES);
  return {
    kind: group?.site ? `Site: ${group.site.name}` : 'Organisation',
    count: total === 0 ? 'No members' : `${total} ${total === 1 ? 'member' : 'members'}`,
    faces,
    more: Math.max(0, (Array.isArray(members) ? list.length : total) - faces.length),
    empty: total === 0,
  };
}
