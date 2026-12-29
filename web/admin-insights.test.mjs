import test from 'node:test';
import assert from 'node:assert/strict';
import { httpsLine, storageTile, attentionItems, barGeometry, dayLabel, greeting, securityChecks, securityScore, setupSteps, weekCompare } from './admin-insights.js';

const calm = {
  people: { total: 4, admins: 2, disabled: 0, never_signed_in: 0 },
  requests_open: 0,
  sites: { active: 2, archived: 0, deleted: 0, hubs: 0, used: 10, top: [] },
  quarantine: 0,
  sharing: { anyone_links: false, anyone_link_max_days: 30 },
  scanner: true,
  sign_ins: [],
};

test('attentionItems: nothing to say when all is well', () => {
  assert.deepEqual(attentionItems(calm), []);
  assert.deepEqual(attentionItems(null).map((i) => i.key), []);
});

test('attentionItems: urgent first, then checks, then notes, each with a way to act', () => {
  const items = attentionItems({
    ...calm,
    people: { total: 3, admins: 1, disabled: 0, never_signed_in: 2 },
    requests_open: 1,
    quarantine: 3,
    scanner: false,
    sharing: { anyone_links: true, anyone_link_max_days: 7 },
    sites: { ...calm.sites, deleted: 1, top: [{ id: 's', name: 'Sales', used: 95, quota: 100 }] },
    sign_ins: [{ day: '2026-12-01', sign_ins: 1, failed: 2, locked: 1 }],
  });
  assert.deepEqual(items.map((i) => i.key), ['quarantine', 'locked', 'requests', 'scanner', 'anyone', 'admins', 'quota-s', 'never', 'deleted']);
  assert.equal(items[0].title, '3 files are held in quarantine');
  assert.equal(items.find((i) => i.key === 'requests').title, '1 request for access is waiting');
  assert.equal(items.find((i) => i.key === 'quota-s').title, 'Sales is 95% full');
  assert.match(items.find((i) => i.key === 'anyone').text, /7 days/);
  for (const item of items) {
    assert.ok(item.href.startsWith('/'), item.key);
    assert.ok(item.action.length > 0, item.key);
  }
});

test('attentionItems: many refusals without a lock-out are a note; a full site is urgent', () => {
  const days = Array.from({ length: 7 }, (_, i) => ({ day: `2026-11-2${i}`, sign_ins: 0, failed: 2, locked: 0 }));
  const items = attentionItems({ ...calm, sign_ins: days, sites: { ...calm.sites, top: [{ id: 'f', name: 'Full', used: 120, quota: 100 }] } });
  assert.deepEqual(items.map((i) => [i.key, i.tone]), [['quota-f', 'stop'], ['failed', 'info']]);
  // only the last seven days count
  const old = [{ day: 'x', sign_ins: 0, failed: 50, locked: 3 }, ...days.map((d) => ({ ...d, failed: 0 }))];
  assert.deepEqual(attentionItems({ ...calm, sign_ins: old }), []);
});

test('greeting follows the hour', () => {
  assert.equal(greeting(3), 'Good evening');
  assert.equal(greeting(9), 'Good morning');
  assert.equal(greeting(12), 'Good afternoon');
  assert.equal(greeting(20), 'Good evening');
});

test('barGeometry: bars share the width, the tallest fills the height', () => {
  const bars = barGeometry([0, 5, 10], { width: 34, height: 100, gap: 2 });
  assert.equal(bars.length, 3);
  assert.deepEqual(bars.map((b) => b.w), [10, 10, 10]);
  assert.deepEqual(bars.map((b) => b.x), [0, 12, 24]);
  assert.deepEqual(bars.map((b) => b.h), [0, 50, 100]);
  assert.deepEqual(bars.map((b) => b.y), [100, 50, 0]);
  assert.deepEqual(barGeometry([0, 0], { width: 10, height: 10 }).map((b) => b.h), [0, 0]);
  assert.deepEqual(barGeometry([], { width: 10, height: 10 }), []);
});

test('dayLabel is short', () => {
  assert.equal(dayLabel('2026-12-01', 'en-GB'), '1 Dec');
  assert.equal(dayLabel('nonsense'), 'nonsense');
});

test('securityChecks and securityScore', () => {
  const good = { scanner: true, sharing: { anyone_links: true, anyone_link_max_days: 14 }, people: { admins: 2, stale_admins: 0 }, blocked_types: 3, quarantine: 0, sign_ins: [] };
  const checks = securityChecks(good);
  assert.deepEqual(checks.map((c) => c.ok), [true, true, true, true, true, true, true]);
  assert.deepEqual(securityScore(checks), { passed: 7, total: 7, tone: 'ok' });
  const bad = securityChecks({ scanner: false, sharing: { anyone_links: true, anyone_link_max_days: 90 }, people: { admins: 1, stale_admins: 1 }, blocked_types: 0, quarantine: 2, sign_ins: [{ locked: 1 }] });
  assert.equal(bad.filter((c) => c.ok).length, 0);
  assert.equal(securityScore(bad).tone, 'stop');
  assert.equal(bad.find((c) => c.key === 'anyone').detail, 'They are on, for up to 90 days.');
  assert.equal(securityScore(securityChecks({ ...good, scanner: false })).tone, 'warn');
  for (const check of checks) assert.ok(check.href.startsWith('/'));
});

test('weekCompare: the last seven days against the seven before', () => {
  const day = (sign_ins, failed = 0, locked = 0) => ({ day: '2026-12-01', sign_ins, failed, locked });
  const days = [...Array.from({ length: 7 }, () => day(2, 0, 1)), ...Array.from({ length: 7 }, () => day(3, 1, 1))];
  const [signIns, refused, locked] = weekCompare(days);
  assert.deepEqual(signIns, { key: 'sign_ins', label: 'Sign-ins', now: 21, before: 14, trend: 'up', words: 'up 50% on last week', tone: '' });
  assert.equal(refused.words, 'new this week');
  assert.equal(refused.tone, 'warn');
  assert.equal(locked.words, 'same as last week');
  assert.equal(locked.tone, '');
  const quieter = weekCompare([...Array.from({ length: 7 }, () => day(4)), ...Array.from({ length: 7 }, () => day(1))]);
  assert.equal(quieter[0].words, 'down 75% on last week');
  assert.equal(weekCompare([])[0].now, 0);
});

test('setupSteps: a new organisation has everything to do; a set-up one nothing', () => {
  const fresh = setupSteps({ sites: { active: 0, archived: 0 }, people: { total: 1, admins: 1 } });
  assert.deepEqual(fresh.map((step) => step.done), [false, false, false, false, false]);
  assert.equal(new Set(fresh.map((step) => step.key)).size, fresh.length);
  const ready = setupSteps({ sites: { active: 0, archived: 1 }, people: { total: 5, admins: 2 } }, { regionalChanged: true, branded: true });
  assert.ok(ready.every((step) => step.done));
  assert.ok(setupSteps(null).every((step) => step.href.startsWith('/')));
});

test('attentionItems: connected libraries out of step are urgent; waiting ones a check', () => {
  const items = attentionItems({ scanner: true, sources: { total: 5, failing: 1, waiting: 2 } });
  const failing = items.find((item) => item.key === 'sources-failing');
  assert.equal(failing.tone, 'stop');
  assert.equal(failing.title, '1 connected library is not in step');
  assert.equal(failing.href, '/storage.html?show=attention');
  assert.equal(items.find((item) => item.key === 'sources-waiting').title, '2 connected libraries wait on their storage');
  assert.equal(attentionItems({ scanner: true, sources: { total: 3, failing: 0, waiting: 0 } }).some((item) => item.key.startsWith('sources')), false);
});

test('attentionItems: Microsoft 365 secrets that ran out are urgent; ones running out a check', () => {
  const items = attentionItems({ scanner: true, secrets: [
    { name: 'Contoso', expires: '2026-11-30', status: 'expired' },
    { name: 'Fabrikam', expires: '2026-12-20', status: 'expires_soon' },
    { name: 'Tailspin', expires: '2026-12-10', status: 'expires_soon' },
  ] });
  const expired = items.find((item) => item.key === 'secret-expired');
  assert.equal(expired.tone, 'stop');
  assert.equal(expired.title, 'The Microsoft 365 secret for Contoso has run out');
  assert.equal(expired.href, '/sharing.html#m365');
  const soon = items.find((item) => item.key === 'secret-soon');
  assert.equal(soon.title, '2 Microsoft 365 secrets run out soon');
  assert.match(soon.text, /^The first stops working on 2026-12-10\./);
  assert.equal(attentionItems({ scanner: true, secrets: [] }).some((item) => item.key.startsWith('secret')), false);
});

test('securityChecks: storage and Microsoft 365 checks appear only where they are used', () => {
  const keys = (o) => securityChecks(o).map((check) => check.key);
  assert.equal(keys({}).includes('storage'), false);
  assert.equal(keys({}).includes('secrets'), false);
  const checks = securityChecks({ sources: { total: 3, failing: 1 }, microsoft365_connections: 1, secrets: [{ name: 'C', status: 'expired' }] });
  const storage = checks.find((c) => c.key === 'storage');
  assert.equal(storage.ok, false);
  assert.equal(storage.detail, '1 is failing or refused by the storage.');
  const secrets = checks.find((c) => c.key === 'secrets');
  assert.equal(secrets.ok, false);
  assert.equal(secrets.detail, '1 has run out.');
  assert.equal(securityChecks({ microsoft365_connections: 2, secrets: [] }).find((c) => c.key === 'secrets').ok, true);
});

test('storageTile sums connected libraries for the Overview, or is left out', () => {
  assert.equal(storageTile({}), null);
  assert.deepEqual(storageTile({ sources: { total: 3, failing: 0, waiting: 0 } }), { href: '/storage.html', value: '3', detail: 'All in step' });
  assert.deepEqual(storageTile({ sources: { total: 3, failing: 1, waiting: 2 } }), { href: '/storage.html?show=attention', value: '3', detail: '1 not in step · 2 waiting' });
});
test('attentionItems: the Microsoft sign-in secret running out is named with its date', () => {
  const items = attentionItems({ scanner: true, microsoft_signin_secret: { expires: '2027-01-31' } });
  const item = items.find((entry) => entry.key === 'microsoft-signin-secret');
  assert.equal(`${item.title} ${item.text}`, 'The Microsoft sign-in secret runs out on 2027-01-31. Make a new one in Entra and enter it on the Microsoft sign-in settings.');
  assert.equal(item.href, '/sharing.html#microsoft-signin');
  assert.equal(attentionItems({ scanner: true, microsoft_signin_secret: null }).some((entry) => entry.key === 'microsoft-signin-secret'), false);
});

const today = new Date('2026-12-28T12:00:00Z');
const httpsKeys = (https) => attentionItems({ scanner: true, https }, today).map((item) => item.key).filter((key) => key.startsWith('https'));

test('attentionItems: an HTTPS certificate with under 14 days left is named with its date', () => {
  const [item] = attentionItems({ scanner: true, https: { mode: 'acme', expires: '2027-01-05', last_error: null } }, today);
  assert.equal(item.key, 'https-expiry');
  assert.equal(item.title, 'The HTTPS certificate runs out on 2027-01-05.');
  assert.deepEqual(httpsKeys({ mode: 'files', expires: '2027-01-10', last_error: null }), ['https-expiry']);
  assert.deepEqual(httpsKeys({ mode: 'acme', expires: '2027-01-11', last_error: null }), []);
  assert.deepEqual(httpsKeys({ mode: 'acme', expires: '2026-12-01', last_error: null }), ['https-expiry']);
});

test('attentionItems: a failed HTTPS renewal gives its reason and when it was tried', () => {
  const items = attentionItems({ scanner: true, https: { mode: 'acme', expires: '2027-03-01', last_error: 'timeout', last_attempt: '2026-12-27' } }, today);
  assert.deepEqual(items.map((item) => item.key), ['https-renewal']);
  assert.equal(items[0].title, 'ShareCraft could not renew its HTTPS certificate: timeout.');
  assert.match(items[0].text, /2026-12-27/);
  const [stopped] = attentionItems({ scanner: true, https: { mode: 'acme', expires: null, last_error: 'refused.' } }, today);
  assert.equal(stopped.title, 'ShareCraft could not get its HTTPS certificate: refused.');
});

test('attentionItems: a certificate that has run out is urgent', () => {
  const [item] = attentionItems({ scanner: true, https: { mode: 'acme', expires: '2026-12-27', last_error: null } }, today);
  assert.equal(item.title, 'The HTTPS certificate ran out on 2026-12-27.');
  assert.equal(item.tone, 'stop');
  const [lastDay] = attentionItems({ scanner: true, https: { mode: 'acme', expires: '2026-12-28', last_error: null } }, today);
  assert.equal(lastDay.title, 'The HTTPS certificate runs out on 2026-12-28.');
  assert.equal(lastDay.tone, 'warn');
});

test('httpsLine: says how HTTPS is served and until when; nothing when off', () => {
  const line = (https) => httpsLine({ https }, today);
  assert.equal(line({ mode: 'acme', expires: '2027-03-01' }), 'HTTPS: Let’s Encrypt, certificate valid until 2027-03-01.');
  assert.equal(line({ mode: 'files', expires: '2027-03-01' }), 'HTTPS: your own certificate files, valid until 2027-03-01.');
  assert.equal(line({ mode: 'acme', expires: null }), 'HTTPS: Let’s Encrypt, the certificate has not been issued yet.');
  assert.equal(line({ mode: 'files', expires: null }), 'HTTPS: your own certificate files, expiry date unknown.');
  assert.equal(line({ mode: 'acme', expires: '2026-12-01' }), 'HTTPS: Let’s Encrypt, certificate ran out on 2026-12-01.');
  assert.equal(line({ mode: 'off', expires: null }), null);
  assert.equal(line(undefined), null);
});

test('attentionItems: nothing about HTTPS when it is off', () => {
  assert.deepEqual(httpsKeys({ mode: 'off', expires: null, last_error: null }), []);
  assert.deepEqual(httpsKeys(undefined), []);
});
