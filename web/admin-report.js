// The configuration report page: reads the settings, people, roles, sites, groups and connected libraries the Admin
// centre already shows and lays them out as banded tables made to print (or save as PDF).

import { PERMS, api, formatSize, h, messageFor, organisationChrome, permLabel, requireMe, setupTopbar, showMessage } from './common.js';
import { mountAdminShell } from './admin-shell.js';
import { reportAdmins, reportFacts, reportGroups, reportSites, reportStorage } from './admin-report-text.js';
import { roleMatrix } from './roles-matrix.js';

const $ = (id) => document.getElementById(id);

const me = await requireMe();
setupTopbar(me, $('error'));
mountAdminShell({ me, current: 'overview' });
await organisationChrome();

if (!me.is_admin) {
  $('status').textContent = 'Only administrators can see the configuration report.';
} else {
  $('status').textContent = 'Gathering the report…';
  const paths = { overview: '/admin/overview', sharing: '/settings/sharing', regional: '/settings/regional', files: '/settings/files', users: '/admin/users', roles: '/roles', sites: '/admin/sites', groups: '/groups', sources: '/admin/sources' };
  const answers = await Promise.all(Object.values(paths).map((path) => api('GET', path)));
  const failed = answers.find((answer) => !answer.ok);
  if (failed) {
    $('status').textContent = '';
    showMessage($('error'), messageFor(failed.error));
  } else {
    const data = Object.fromEntries(Object.keys(paths).map((key, index) => [key, answers[index].data]));
    data.generated = new Intl.DateTimeFormat(undefined, { dateStyle: 'full', timeStyle: 'short' }).format(new Date());
    draw(data);
    $('status').textContent = '';
    $('print').hidden = false;
    $('print').addEventListener('click', () => print());
  }
}

/** A banded table with a caption heading, column headings and rows of cells. */
function table(caption, headings, rows, { numeric = [] } = {}) {
  return h('section', { class: 'report-section' },
    h('h2', {}, caption),
    rows.length === 0
      ? h('p', { class: 'meta' }, 'None.')
      : h('table', { class: 'banded report-table' },
        h('thead', {}, h('tr', {}, ...headings.map((heading, index) => h('th', { scope: 'col', class: numeric.includes(index) ? 'num' : null }, heading)))),
        h('tbody', {}, ...rows.map((cells) => h('tr', {}, ...cells.map((cell, index) => h(index === 0 ? 'th' : 'td', index === 0 ? { scope: 'row' } : { class: numeric.includes(index) ? 'num' : null }, cell)))))));
}

function draw(data) {
  const sections = reportFacts(data).map((section) => table(section.title, ['', 'Value'], section.rows.map((row) => [row.label, row.value])));
  for (const section of sections) section.querySelector('thead')?.classList.add('visually-hidden');
  const language = document.documentElement.lang || undefined;
  $('content').replaceChildren(
    ...sections,
    table('Administrators', ['Name', 'Email', 'State', 'Last signed in'], reportAdmins(data.users).map((a) => [a.name, a.email, a.state, a.lastSignIn])),
    table('Roles', ['Role', ...PERMS.map(permLabel)], roleMatrix(data.roles, PERMS).map((role) => [`${role.name}${role.builtin ? ' (built in)' : ''}`, ...role.held.map((held) => (held ? 'Yes' : '—'))])),
    table('Sites', ['Site', 'Kind', 'State', 'Used', 'Quota', 'Owners'], reportSites(data.sites).map((site) => [site.name, site.kind, site.state, formatSize(site.used, language), site.quota ? formatSize(site.quota, language) : 'None', String(site.owners)]), { numeric: [3, 4, 5] }),
    table('Groups', ['Group', 'Belongs to', 'Members'], reportGroups(data.groups).map((group) => [group.name, group.place, String(group.members)]), { numeric: [2] }),
    table('Connected libraries', ['Library', 'Site', 'Storage', 'Reads from', 'Changes', 'Health'], reportStorage(data.sources.libraries).map((row) => [row.library, row.site, row.storage, row.place, row.mode, row.health])),
  );
  $('content').hidden = false;
}
