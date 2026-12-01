// The configuration report (admin-report.html): the organisation's settings, administrators,
// security checklist, roles, sites and groups on one page made to print or save as PDF, for an
// audit or a hand-over. This module turns the answers of the read routes into the report's
// sections. Pure and tested: `reportFacts`, `reportSites`, `reportGroups`.

import { countText } from './admin-shell.js';
import { securityChecks, securityScore } from './admin-insights.js';
import { kindOf, sourceHealth } from './storage-view.js';

const yesNo = (value) => (value ? 'Yes' : 'No');

/**
 * The fact sections, `[{ title, rows: [{ label, value }] }]`, from `data`: `{ overview, sharing,
 * regional, files, users, generated }` (`generated` already in words). The scanner shows only
 * whether one is set up, never its address.
 */
export function reportFacts(data) {
  const o = data?.overview ?? {};
  const users = Array.isArray(data?.users) ? data.users : [];
  const admins = users.filter((user) => user.is_admin && !user.disabled);
  const disabled = users.filter((user) => user.disabled).length;
  const checks = securityChecks(o);
  const score = securityScore(checks);
  const blocked = data?.files?.blocked_file_types ?? [];
  return [
    {
      title: 'Summary',
      rows: [
        { label: 'Generated', value: data?.generated ?? '' },
        { label: 'People', value: `${countText(users.length, ['person', 'people'])}, ${countText(admins.length, ['administrator', 'administrators'])}${disabled ? `, ${disabled} disabled` : ''}` },
        { label: 'Security checklist', value: `${score.passed} of ${score.total} checks pass` },
      ],
    },
    {
      title: 'Sharing and file safety',
      rows: [
        { label: 'Links for anyone allowed', value: yesNo(data?.sharing?.anyone_links) },
        { label: 'Longest link for anyone', value: countText(Number(data?.sharing?.anyone_link_max_days) || 0, ['day', 'days']) },
        { label: 'Blocked file types', value: blocked.length ? blocked.join(', ') : 'None' },
        { label: 'Malware scanner', value: o.scanner ? 'Set up' : 'Not set up' },
        { label: 'Default language', value: data?.regional?.default_language ?? '' },
        { label: 'Default time zone', value: data?.regional?.default_time_zone ?? '' },
      ],
    },
    {
      title: 'Security checklist',
      rows: checks.map((check) => ({ label: check.title, value: `${check.ok ? 'Passes' : 'Fails'}: ${check.detail}` })),
    },
  ];
}

/** The administrators, enabled first then by name: `[{ name, email, state, lastSignIn }]`. */
export function reportAdmins(users) {
  return (Array.isArray(users) ? users : [])
    .filter((user) => user.is_admin)
    .sort((a, b) => Number(a.disabled) - Number(b.disabled) || String(a.name || a.email).localeCompare(String(b.name || b.email)))
    .map((user) => ({
      name: user.name || user.email,
      email: user.email,
      state: user.disabled ? 'Disabled' : 'Enabled',
      lastSignIn: user.last_sign_in ? String(user.last_sign_in).slice(0, 10) : 'Never',
    }));
}

/** The sites that are not deleted, largest first: `[{ name, kind, state, used, quota, owners }]` (bytes). */
export function reportSites(sites) {
  return (Array.isArray(sites) ? sites : [])
    .filter((site) => site.state !== 'deleted')
    .sort((a, b) => (Number(b.used) || 0) - (Number(a.used) || 0) || String(a.name).localeCompare(String(b.name)))
    .map((site) => ({
      name: site.name,
      kind: site.is_hub ? 'Hub' : site.kind === 'communication' ? 'Communication' : 'Team',
      state: site.state === 'archived' ? 'Archived' : 'Active',
      used: Number(site.used) || 0,
      quota: site.quota ?? null,
      owners: Number(site.owners) || 0,
    }));
}

/** The groups: organisation groups first, then by site and name: `[{ name, place, members }]`. */
export function reportGroups(groups) {
  return (Array.isArray(groups) ? groups : [])
    .map((group) => ({ name: group.name, place: group.site ? group.site.name : 'Organisation', members: Number(group.member_count) || 0, org: !group.site }))
    .sort((a, b) => Number(b.org) - Number(a.org) || a.place.localeCompare(b.place) || a.name.localeCompare(b.name))
    .map(({ org, ...group }) => group);
}

/**
 * The connected libraries, by site then library: `[{ library, site, storage, place, mode,
 * health }]`. `place` names where it reads from (never a secret); `health` is in words.
 */
export function reportStorage(libraries, now = Date.now()) {
  return (Array.isArray(libraries) ? libraries : [])
    .map((row) => ({
      library: row.library?.name ?? '',
      site: row.site?.name ?? '',
      storage: kindOf(row.kind).label,
      place: row.via ? `${row.via}: ${row.place}` : String(row.place ?? ''),
      mode: row.mode === 'read_write' ? 'Read and write' : 'Read-only',
      health: sourceHealth(row, now).label,
    }))
    .sort((a, b) => a.site.localeCompare(b.site) || a.library.localeCompare(b.library));
}