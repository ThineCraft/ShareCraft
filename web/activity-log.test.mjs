import test from 'node:test';
import assert from 'node:assert/strict';
import { storageLink, ACTIVITY_FILTERS, eventFacts, eventSentence, eventsCsv, eventsQuery, eventTone, filterOf, fieldLabel, fieldValue, groupByDay, settingName, syncCounts } from './activity-log-text.js';

const ann = { id: 'a', name: 'Ann' };
const bob = { id: 'b', name: 'Bob' };

test('filters: unique keys, Everything first, prefixes end with a dot', () => {
  assert.equal(ACTIVITY_FILTERS[0].key, 'all');
  assert.equal(new Set(ACTIVITY_FILTERS.map((f) => f.key)).size, ACTIVITY_FILTERS.length);
  for (const filter of ACTIVITY_FILTERS) for (const kind of filter.kinds) assert.match(kind, /^[a-z_]+\.$/);
  assert.equal(filterOf('nonsense').key, 'all');
  assert.equal(filterOf('sign_in').label, 'Sign-ins');
});

test('Lists filter uses the list. prefix', () => {
  const lists = filterOf('lists');

  assert.equal(lists.label, 'Lists');
  assert.deepEqual(lists.kinds, ['list.']);
  assert.equal(
    eventSentence({
      kind: 'list.views.changed',
      actor: ann,
      node: { name: 'Purchase orders' },
      detail: { views: 2 },
    }),
    'Ann changed the shared views of “Purchase orders” (2 views)',
  );
});

test('eventSentence: list items in and out of the recycle bin', () => {
  const list = { name: 'Purchase orders' };
  assert.equal(eventSentence({ kind: 'list.item.deleted', actor: ann, node: list, detail: { title: 'PO-1042' } }), 'Ann put “PO-1042” of “Purchase orders” in the recycle bin');
  assert.equal(eventSentence({ kind: 'list.item.restored', actor: ann, node: list, detail: { title: 'PO-1042' } }), 'Ann restored “PO-1042” of “Purchase orders” from the recycle bin');
  assert.equal(eventSentence({ kind: 'list.item.purged', actor: null, node: list, detail: {} }), 'ShareCraft deleted an item of “Purchase orders” for good');
  assert.equal(eventSentence({ kind: 'list.item.purged', actor: null, node: list, detail: { title: 'Secret' } }), 'ShareCraft deleted an item of “Purchase orders” for good');
});

test('eventSentence: people, sign-ins, settings and a fallback', () => {
  assert.equal(eventSentence({ kind: 'session.started', subject: ann }), 'Ann signed in');
  assert.equal(eventSentence({ kind: 'sign_in.failed', subject: ann, detail: { reason: 'wrong_password' } }), 'A sign-in as Ann was refused: wrong password');
  assert.equal(eventSentence({ kind: 'sign_in.failed', subject: ann, detail: { reason: 'disabled' } }), 'Ann tried to sign in, but the account is disabled');
  assert.equal(eventSentence({ kind: 'sign_in.locked', detail: { by: 'address', address: '10.0.0.9' } }), 'Sign-ins from 10.0.0.9 were locked for a while after too many failures');
  assert.equal(eventSentence({ kind: 'user.created', actor: ann, subject: bob, detail: { is_admin: true } }), 'Ann added Bob as an administrator');
  assert.equal(eventSentence({ kind: 'user.created', actor: null, subject: bob, detail: {} }), 'ShareCraft added Bob');
  assert.equal(eventSentence({ kind: 'user.disabled', actor: ann, subject: bob }), 'Ann disabled Bob');
  assert.equal(eventSentence({ kind: 'setting.changed', actor: ann, detail: { key: 'anyone_links' } }), 'Ann changed whether links for anyone are allowed');
  assert.equal(eventSentence({ kind: 'node.binned', actor: ann, node: { name: 'Plan.docx' } }), 'Ann put “Plan.docx” in the recycle bin');
  assert.equal(eventSentence({ kind: 'live.session_started', actor: ann, node: { name: 'Book' } }), 'Ann: live session started (“Book”)');
  assert.equal(settingName('odd_key'), 'the setting “odd key”');
  assert.equal(settingName(undefined), 'a setting');
});

test('eventSentence: computers connected for sync and removed again', () => {
  const pc = { device: "Ann's laptop" };
  assert.equal(eventSentence({ kind: 'device.added', actor: ann, subject: ann, detail: pc }), 'Ann connected the computer “Ann\'s laptop”');
  assert.equal(eventSentence({ kind: 'device.added', actor: ann, subject: ann, detail: {} }), 'Ann connected a computer');
  // Their own computer, and an administrator removing someone else's.
  assert.equal(eventSentence({ kind: 'device.removed', actor: ann, subject: ann, detail: pc }), 'Ann removed their computer “Ann\'s laptop”');
  assert.equal(eventSentence({ kind: 'device.removed', actor: bob, subject: ann, detail: pc }), 'Bob removed Ann’s computer “Ann\'s laptop”');
  assert.equal(eventSentence({ kind: 'device.removed', actor: bob, subject: ann, detail: {} }), 'Bob removed Ann’s computer');
});

test('eventTone marks lock-outs and refusals', () => {
  assert.equal(eventTone('sign_in.locked'), 'stop');
  assert.equal(eventTone('sign_in.failed'), 'warn');
  assert.equal(eventTone('session.started'), '');
});

test('eventsCsv quotes every cell and never starts one with a formula', () => {
  const csv = eventsCsv([{ at: '2026-12-01T10:00:00Z', kind: 'node.created', actor: { name: '=cmd' }, node: { name: 'say "hi"' } }]);
  const lines = csv.split('\r\n');
  assert.equal(lines[0], '"Time","Kind","By","About","Item","What happened"');
  assert.equal(lines[1], `"2026-12-01T10:00:00Z","node.created","'=cmd","","say ""hi""","'=cmd created “say ""hi""”"`);
  assert.equal(lines[2], '');
});

test('groupByDay: today, yesterday, then dates, keeping the order', () => {
  const now = new Date(2026, 11, 1, 15, 0);
  const at = (d, h) => new Date(2026, 11, d, h).toISOString();
  const groups = groupByDay([{ at: at(1, 14) }, { at: at(1, 9) }, { at: at(30 - 30 + 0, 12) }, { at: at(-1, 8) }], now, 'en-GB');
  assert.deepEqual(groups.map((g) => [g.heading, g.events.length]).slice(0, 2), [['Today', 2], ['Yesterday', 1]]);
  assert.match(groups[2].heading, /29 November 2026/);
});

test('eventsQuery: kinds from the filter, only what is set', () => {
  assert.equal(eventsQuery({ filter: 'all' }), 'limit=50');
  assert.equal(eventsQuery({ filter: 'people', after: 7 }), 'kinds=user.%2Caccount.%2Cgroup.&after=7&limit=50');
  assert.equal(eventsQuery({ filter: 'sign_in', person: 'p', days: '7', before: 99 }), 'kinds=session.%2Csign_in.&person=p&days=7&before=99&limit=50');
});

test('eventFacts lists when, each detail field in words, the item and the event', () => {
  const event = { id: 42, kind: 'setting.changed', node: { id: 'n', name: 'Sales', kind: 'site' }, detail: { key: 'anyone_links', old_value: true, newValue: false, types: ['exe', 'js'], extra: { a: 1 }, gone: null } };
  assert.deepEqual(eventFacts(event, 'Tuesday 1 December 2026, 13:29:26'), [
    { label: 'When', value: 'Tuesday 1 December 2026, 13:29:26' },
    { label: 'Key', value: 'anyone_links' },
    { label: 'Old value', value: 'yes' },
    { label: 'New value', value: 'no' },
    { label: 'Types', value: 'exe, js' },
    { label: 'Extra', value: '{"a":1}' },
    { label: 'Gone', value: 'none' },
    { label: 'Site', value: 'Sales' },
    { label: 'Event', value: '#42 (setting.changed)' },
  ]);
  assert.deepEqual(eventFacts({ id: 1, kind: 'x', detail: null }), [{ label: 'Event', value: '#1 (x)' }]);
  assert.equal(fieldLabel('sign_in.locked'), 'Sign in locked');
  assert.equal(fieldValue([]), 'none');
  assert.equal(fieldValue(0), '0');
});

test('connected-storage events read as sentences, with tones for trouble', () => {
  const lib = { id: 'l', name: 'Handbook', kind: 'library' };
  const say = (kind, detail = {}, actor = ann) => eventSentence({ kind, actor, node: lib, detail });
  assert.equal(say('source.connected', { kind: 'share' }), 'Ann connected “Handbook” to a file share');
  assert.equal(say('source.connected', { repository: 'octo/docs' }), 'Ann connected “Handbook” to GitHub (octo/docs)');
  assert.equal(say('source.changed', { fields: ['poll_seconds'] }), 'Ann changed the connection of “Handbook” (poll seconds)');
  assert.equal(say('source.synced', { added: 2, changed: 1, removed: 0 }, null), '“Handbook” was brought in step with its storage: 2 added, 1 changed');
  assert.equal(say('source.failed', { reason: 'The share could not be reached, so nothing was changed.' }, null), 'A sync of “Handbook” failed: The share could not be reached, so nothing was changed');
  assert.equal(say('sharepoint.away', { reason: 'sign_in' }, null), 'ShareCraft could not write to SharePoint for “Handbook”: its sign-in to Microsoft 365 no longer works');
  assert.equal(say('source.write_discarded', { count: 3 }), 'Ann discarded 3 changes waiting to be written to “Handbook”');
  assert.equal(syncCounts({}), 'nothing changed');
  assert.equal(syncCounts({ hidden: 2, moved: 1 }), '1 moved, 2 left out');
  assert.equal(eventTone('source.failed'), 'stop');
  assert.equal(eventTone('sharepoint.away'), 'warn');
  assert.equal(eventTone('source.synced'), '');
});

test('storageLink opens a storage event’s library on Connected libraries', () => {
  assert.equal(storageLink({ kind: 'source.failed', node: { id: 'a b' } }), '/storage.html?library=a%20b');
  assert.equal(storageLink({ kind: 'sharepoint.away', node: { id: 'x' } }), '/storage.html?library=x');
  assert.equal(storageLink({ kind: 'site.created', node: { id: 'x' } }), null);
  assert.equal(storageLink({ kind: 'source.synced' }), null);
});

test('the Microsoft sign-in events are found by their filters', () => {
  const found = (key, kind) => filterOf(key).kinds.some((prefix) => kind.startsWith(prefix));
  assert.ok(found('settings', 'settings.microsoft_signin'));
  assert.ok(found('sign_in', 'sign_in.microsoft'));
  assert.ok(found('sign_in', 'sign_in.microsoft_refused'));
  for (const kind of ['account.microsoft_linked', 'account.microsoft_unlinked', 'account.microsoft_connect_next', 'account.microsoft_details_changed']) {
    assert.ok(found('people', kind), kind);
  }
});

test('eventSentence: Microsoft sign-ins and the accounts they touch', () => {
  const say = (kind, detail, extra = {}) => eventSentence({ kind, actor: ann, subject: bob, detail, ...extra });
  assert.equal(say('settings.microsoft_signin', { enabled: true }), 'Ann changed the Microsoft sign-in settings (sign-in on)');
  assert.equal(say('settings.microsoft_signin', { enabled: false }), 'Ann changed the Microsoft sign-in settings (sign-in off)');
  assert.equal(say('sign_in.microsoft', { account: 'existing' }), 'Bob signed in with Microsoft');
  assert.equal(say('sign_in.microsoft', { account: 'created' }), 'Bob signed in with Microsoft for the first time');
  assert.equal(say('sign_in.microsoft', { account: 'linked' }), 'Bob signed in with Microsoft, connecting their account');
  const refused = (reason) => say('sign_in.microsoft_refused', { reason, address: '10.0.0.9' }, { actor: null, subject: null });
  assert.equal(refused('not_allowed'), 'A Microsoft sign-in from 10.0.0.9 was refused: not allowed to use this ShareCraft');
  assert.equal(refused('expired'), 'A Microsoft sign-in from 10.0.0.9 was refused: it took too long');
  assert.equal(refused('account_exists'), 'A Microsoft sign-in from 10.0.0.9 was refused: an account with that email already exists');
  assert.equal(refused('disabled'), 'A Microsoft sign-in from 10.0.0.9 was refused: the account is disabled');
  assert.equal(refused('failed'), 'A Microsoft sign-in from 10.0.0.9 was refused: it did not work');
  assert.equal(say('account.microsoft_linked', { by: 'connect_next' }), 'Bob’s account was connected to Microsoft');
  assert.equal(say('account.microsoft_unlinked', { sessions_ended: 1 }), 'Ann removed the Microsoft link of Bob');
  assert.equal(say('account.microsoft_connect_next', { on: true }), 'Ann set Bob to connect at the next Microsoft sign-in');
  assert.equal(say('account.microsoft_connect_next', { on: false }), 'Ann stopped Bob connecting at the next Microsoft sign-in');
  assert.equal(say('account.microsoft_details_changed', { changed: ['name', 'email'] }), 'Microsoft changed the name and email of Bob');
  assert.equal(say('account.microsoft_details_changed', { email_kept: true }), 'Bob kept their email address, as another account has the one Microsoft gives');
  assert.equal(say('account.microsoft_details_changed', { changed: ['name'], email_kept: true }), 'Microsoft changed the name of Bob; their email address stayed, as another account has the new one');
  assert.equal(say('user.created', { is_admin: false, via: 'microsoft' }, { actor: null }), 'Bob was added by signing in with Microsoft');
  assert.equal(eventTone('sign_in.microsoft_refused'), 'warn');
});
