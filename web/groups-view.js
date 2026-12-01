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

/** The quick views above the list of every group. */
export const GROUP_VIEWS = Object.freeze([
  { key: 'all', label: 'All', test: () => true },
  { key: 'organisation', label: 'Organisation', test: (group) => !group.site },
  { key: 'site', label: 'Site groups', test: (group) => Boolean(group.site) },
  { key: 'empty', label: 'Empty', test: (group) => (Number(group.member_count) || 0) === 0 },
]);

/** The view named `key`, or All. */
export function groupViewOf(key) {
  return GROUP_VIEWS.find((view) => view.key === key) ?? GROUP_VIEWS[0];
}

/** How many each view would show. */
export function groupViewCounts(groups) {
  const list = Array.isArray(groups) ? groups : [];
  return Object.fromEntries(GROUP_VIEWS.map((view) => [view.key, list.filter(view.test).length]));
}

/**
 * Every member of every group the viewer can see members of, as CSV (UTF-8, CRLF): group,
 * where it belongs, name, email. `membersOf(group)` gives a group's members or undefined.
 */
export function groupsCsv(groups, membersOf) {
  const cell = (value) => {
    let text = String(value ?? '');
    if (/^[=+\-@\t\r]/.test(text)) text = `'${text}`;
    return `"${text.replace(/"/g, '""')}"`;
  };
  const lines = [['Group', 'Belongs to', 'Name', 'Email']];
  for (const group of Array.isArray(groups) ? groups : []) {
    for (const member of membersOf(group) ?? []) {
      lines.push([group.name, group.site ? `Site: ${group.site.name}` : 'Organisation', member.name, member.email]);
    }
  }
  return lines.map((line) => line.map(cell).join(',')).join('\r\n') + '\r\n';
}