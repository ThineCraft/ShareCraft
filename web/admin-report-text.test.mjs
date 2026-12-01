import test from 'node:test';
import assert from 'node:assert/strict';
import { reportAdmins, reportFacts, reportGroups, reportSites } from './admin-report-text.js';

const users = [
  { name: 'Zoe', email: 'z@x.test', is_admin: true, disabled: true, last_sign_in: null },
  { name: 'Ann', email: 'a@x.test', is_admin: true, disabled: false, last_sign_in: '2026-11-30T10:00:00Z' },
  { name: 'Bob', email: 'b@x.test', is_admin: false, disabled: false },
];

test('reportFacts: summary, sharing and file safety, and the checklist', () => {
  const facts = reportFacts({
    overview: { scanner: false, sharing: { anyone_links: false, anyone_link_max_days: 30 }, people: { admins: 1, stale_admins: 0 }, blocked_types: 2, quarantine: 0, sign_ins: [] },
    sharing: { anyone_links: false, anyone_link_max_days: 30 },
    regional: { default_language: 'en', default_time_zone: 'Europe/London' },
    files: { blocked_file_types: ['.exe', '.bat'] },
    users,
    generated: '1 December 2026',
  });
  assert.deepEqual(facts.map((section) => section.title), ['Summary', 'Sharing and file safety', 'Security checklist']);
  assert.deepEqual(facts[0].rows[1], { label: 'People', value: '3 people, 1 administrator, 1 disabled' });
  const sharing = Object.fromEntries(facts[1].rows.map((row) => [row.label, row.value]));
  assert.equal(sharing['Links for anyone allowed'], 'No');
  assert.equal(sharing['Longest link for anyone'], '30 days');
  assert.equal(sharing['Blocked file types'], '.exe, .bat');
  assert.equal(sharing['Malware scanner'], 'Not set up');
  assert.equal(sharing['Default time zone'], 'Europe/London');
  assert.match(facts[2].rows[0].value, /^Fails: No scanner/);
  assert.match(facts[0].rows[2].value, /^\d of 7 checks pass$/);
});

test('reportAdmins: enabled first, then by name, with the day of the last sign-in', () => {
  assert.deepEqual(reportAdmins(users), [
    { name: 'Ann', email: 'a@x.test', state: 'Enabled', lastSignIn: '2026-11-30' },
    { name: 'Zoe', email: 'z@x.test', state: 'Disabled', lastSignIn: 'Never' },
  ]);
});

test('reportSites leaves out deleted sites and puts the largest first', () => {
  const sites = reportSites([
    { name: 'Small', kind: 'team', state: 'active', used: 10, quota: null, owners: 1 },
    { name: 'Gone', kind: 'team', state: 'deleted', used: 999 },
    { name: 'Hub', kind: 'communication', is_hub: true, state: 'archived', used: 50, quota: 100, owners: 2 },
  ]);
  assert.deepEqual(sites.map((site) => [site.name, site.kind, site.state]), [['Hub', 'Hub', 'Archived'], ['Small', 'Team', 'Active']]);
});

test('reportGroups: organisation groups first, then by site and name', () => {
  const groups = reportGroups([
    { name: 'Sales Owners', site: { name: 'Sales' }, member_count: 1 },
    { name: 'Everyone', site: null, member_count: 9 },
    { name: 'Eng Members', site: { name: 'Eng' }, member_count: 0 },
  ]);
  assert.deepEqual(groups, [
    { name: 'Everyone', place: 'Organisation', members: 9 },
    { name: 'Eng Members', place: 'Eng', members: 0 },
    { name: 'Sales Owners', place: 'Sales', members: 1 },
  ]);
});
