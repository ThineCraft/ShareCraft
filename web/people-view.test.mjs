import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { agoText, bulkTargets, presenceText, generatePassword, peopleCsv, lastSeenText, microsoftActions, microsoftMark, ownLinkRefusal, removeMicrosoftText, PASSWORD_ALPHABET, peopleIn, PEOPLE_VIEWS, sortOf, viewCounts, viewOf } from './people-view.js';

const NOW = Date.parse('2026-12-01T12:00:00Z');
const daysAgo = (n) => new Date(NOW - n * 86400000).toISOString();
const people = [
  { id: '1', name: 'Zoë', email: 'z@x', is_admin: true, disabled: false, created_at: daysAgo(400), last_sign_in: daysAgo(0.01), sessions: 2 },
  { id: '2', name: 'Bob', email: 'b@x', is_admin: false, disabled: true, created_at: daysAgo(30), last_sign_in: daysAgo(10), sessions: 1 },
  { id: '3', name: 'ann', email: 'a@x', is_admin: false, disabled: false, created_at: daysAgo(1), last_sign_in: null },
  { id: '4', name: 'Cy', email: 'c@x', is_admin: false, disabled: false, created_at: daysAgo(200), last_sign_in: daysAgo(120) },
];
const ids = (list) => list.map((p) => p.id);

test('views pick the right people', () => {
  assert.deepEqual(ids(peopleIn(people, { view: 'all', now: NOW })), ['3', '2', '4', '1']);
  assert.deepEqual(ids(peopleIn(people, { view: 'admins', now: NOW })), ['1']);
  assert.deepEqual(ids(peopleIn(people, { view: 'disabled', now: NOW })), ['2']);
  assert.deepEqual(ids(peopleIn(people, { view: 'never', now: NOW })), ['3']);
  assert.deepEqual(ids(peopleIn(people, { view: 'inactive', now: NOW })), ['4']);
  assert.deepEqual(ids(peopleIn(people, { view: 'online', now: NOW })), ['1'], 'a disabled account is not counted as signed in');
  assert.deepEqual(viewCounts(people, NOW), { all: 4, admins: 1, online: 1, disabled: 1, never: 1, inactive: 1 });
  assert.equal(viewOf('nope').key, 'all');
  assert.equal(new Set(PEOPLE_VIEWS.map((v) => v.key)).size, PEOPLE_VIEWS.length);
});

test('sorts: by name, by last sign-in (never last), newest first', () => {
  assert.deepEqual(ids(peopleIn(people, { sort: 'recent', now: NOW })), ['1', '2', '4', '3']);
  assert.deepEqual(ids(peopleIn(people, { sort: 'newest', now: NOW })), ['3', '2', '4', '1']);
  assert.equal(sortOf('x').key, 'name');
});

test('agoText and lastSeenText speak plainly', () => {
  const at = (seconds) => new Date(NOW - seconds * 1000).toISOString();
  assert.equal(agoText(at(5), NOW), 'just now');
  assert.equal(agoText(at(60), NOW), '1 minute ago');
  assert.equal(agoText(at(7200), NOW), '2 hours ago');
  assert.equal(agoText(at(86400 * 1.5), NOW), 'yesterday');
  assert.equal(agoText(at(86400 * 4), NOW), '4 days ago');
  assert.equal(agoText(at(86400 * 21), NOW), '3 weeks ago');
  assert.equal(agoText(at(86400 * 150), NOW), '5 months ago');
  assert.equal(agoText(at(86400 * 800), NOW), '2 years ago');
  assert.equal(agoText(null, NOW), '');
  assert.equal(lastSeenText(people[2], NOW), 'Never signed in');
  assert.equal(lastSeenText(people[1], NOW), 'Last signed in 10 days ago');
});

test('generatePassword: four groups of five unambiguous characters, unbiased', () => {
  const password = generatePassword();
  assert.match(password, /^[a-km-np-zA-HJ-NP-Z2-9]{5}(-[a-km-np-zA-HJ-NP-Z2-9]{5}){3}$/);
  assert.notEqual(generatePassword(), password);
  // Bytes at or over the cut-off are skipped, not folded onto the first characters.
  let calls = 0;
  const fixed = (n) => {
    calls += 1;
    return Uint8Array.from({ length: n }, (_, i) => (calls === 1 && i % 2 === 0 ? 255 : i % PASSWORD_ALPHABET.length));
  };
  const made = generatePassword(fixed);
  assert.equal(made.length, 23);
  assert.ok(!made.includes('undefined'));
});
test('peopleCsv quotes cells and never starts one with a formula', () => {
  const csv = peopleCsv([{ name: '=HYPERLINK("x")', email: 'a@x', is_admin: true, disabled: false, created_at: '2026-01-01T00:00:00Z', last_sign_in: null }]);
  assert.equal(csv, '"Name","Email","Administrator","Disabled","Joined","Last signed in"\r\n"\'=HYPERLINK(""x"")","a@x","yes","no","2026-01-01T00:00:00Z",""\r\n');
});

test('bulkTargets leaves out yourself and those already as asked', () => {
  const list = [{ id: 'me', disabled: false }, { id: 'a', disabled: false }, { id: 'b', disabled: true }];
  const off = bulkTargets('disable', list, 'me');
  assert.deepEqual(off.act.map((p) => p.id), ['a']);
  assert.deepEqual(off.skip.map((s) => [s.person.id, s.why]), [['me', 'that is you'], ['b', 'already disabled']]);
  assert.deepEqual(bulkTargets('enable', list, 'me').act.map((p) => p.id), ['b']);
  assert.deepEqual(bulkTargets('sign-out', list, 'me').act.map((p) => p.id), ['a', 'b']);
});

test('presenceText says where someone is signed in, and nothing for none or the disabled', () => {
  assert.equal(presenceText({ sessions: 1 }), 'Signed in on 1 device or browser');
  assert.equal(presenceText({ sessions: 3 }), 'Signed in on 3 devices or browsers');
  assert.equal(presenceText({ sessions: 0 }), '');
  assert.equal(presenceText({ sessions: 2, disabled: true }), '');
});
test('a person is marked by how they stand with Microsoft sign-in', () => {
  assert.equal(microsoftMark({ microsoft: 'linked' }), 'Microsoft');
  assert.equal(microsoftMark({ microsoft: 'connect_next' }), 'Connects at next Microsoft sign-in');
  assert.equal(microsoftMark({ microsoft: null }), '');
  assert.equal(microsoftMark({}), '');
});

test('the Microsoft actions of a person follow that state', () => {
  assert.deepEqual(microsoftActions({ microsoft: null }), [{ key: 'connect', label: 'Connect at next Microsoft sign-in' }]);
  assert.deepEqual(microsoftActions({ microsoft: 'connect_next' }), [{ key: 'dont-connect', label: 'Don’t connect' }]);
  assert.deepEqual(microsoftActions({ microsoft: 'linked' }), [{ key: 'unlink', label: 'Remove Microsoft link' }]);
});

test('removing your own Microsoft link says it signs you out', () => {
  assert.equal(removeMicrosoftText({ name: 'Ann', email: 'a@x', has_password: true }, true), 'Remove your own Microsoft link? If you are signed in with Microsoft you will be signed out at once.');
});

test('removing your own link without a password is refused before anything is asked', () => {
  const sentence = 'You have no password, so removing your own Microsoft link would lock you out. Give your account a password first.';
  assert.equal(ownLinkRefusal({ has_password: false }, true), sentence);
  assert.equal(ownLinkRefusal({ has_password: true }, true), '');
  assert.equal(ownLinkRefusal({ has_password: false }, false), '');
  const page = readFileSync(new URL('./people.js', import.meta.url), 'utf8');
  const run = page.slice(page.indexOf('async function runMicrosoft'));
  const refused = run.indexOf('ownLinkRefusal(');
  assert.ok(refused > 0 && refused < run.indexOf('confirmDialog(') && refused < run.indexOf('await api('));
});

test('removing a Microsoft link warns those without a password', () => {
  const first = 'Ann will be signed out of sessions started with Microsoft.';
  assert.equal(removeMicrosoftText({ name: 'Ann', email: 'a@x', has_password: true }), first);
  assert.equal(removeMicrosoftText({ name: 'Ann', email: 'a@x', has_password: false }), `${first} Without a password they can’t sign in until they have one.`);
  assert.equal(removeMicrosoftText({ name: '', email: 'a@x', has_password: true }), 'a@x will be signed out of sessions started with Microsoft.');
});
