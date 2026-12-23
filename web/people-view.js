// The People page's views: quick views (everyone, administrators, disabled, never signed in,
// inactive), the sort orders, and how long ago someone last signed in. Pure and tested.

import { messageFor } from './common.js';

/** Days without a sign-in after which an account counts as inactive. */
export const INACTIVE_DAYS = 90;

const DAY = 24 * 60 * 60 * 1000;

/** The quick views, in the order shown: `test(person, now)` keeps a person. */
export const PEOPLE_VIEWS = Object.freeze([
  { key: 'all', label: 'Everyone', test: () => true },
  { key: 'admins', label: 'Administrators', test: (p) => p.is_admin },
  { key: 'online', label: 'Signed in now', test: (p) => !p.disabled && Number(p.sessions) > 0 },
  { key: 'disabled', label: 'Disabled', test: (p) => p.disabled },
  { key: 'never', label: 'Never signed in', test: (p) => !p.disabled && !p.last_sign_in },
  {
    key: 'inactive',
    label: `Inactive ${INACTIVE_DAYS}+ days`,
    test: (p, now) => !p.disabled && Boolean(p.last_sign_in) && now - Date.parse(p.last_sign_in) >= INACTIVE_DAYS * DAY,
  },
]);

/** The sort orders: `compare(a, b)`. */
export const PEOPLE_SORTS = Object.freeze([
  { key: 'name', label: 'Name', compare: (a, b) => byName(a, b) },
  { key: 'recent', label: 'Last signed in', compare: (a, b) => (time(b.last_sign_in) - time(a.last_sign_in)) || byName(a, b) },
  { key: 'newest', label: 'Newest first', compare: (a, b) => (time(b.created_at) - time(a.created_at)) || byName(a, b) },
]);

function byName(a, b) {
  return String(a.name || a.email).localeCompare(String(b.name || b.email), undefined, { sensitivity: 'base' });
}

function time(iso) {
  const t = Date.parse(iso ?? '');
  return Number.isNaN(t) ? -Infinity : t;
}

/** The view and sort named, or the first of each. */
export function viewOf(key) {
  return PEOPLE_VIEWS.find((view) => view.key === key) ?? PEOPLE_VIEWS[0];
}
export function sortOf(key) {
  return PEOPLE_SORTS.find((sort) => sort.key === key) ?? PEOPLE_SORTS[0];
}

/** `people` in view `view`, sorted by `sort`, at time `now` (ms). A new array. */
export function peopleIn(people, { view, sort, now = Date.now() } = {}) {
  const keep = viewOf(view).test;
  return (Array.isArray(people) ? people : []).filter((person) => keep(person, now)).sort(sortOf(sort).compare);
}

/** How many people each view holds: `{ all: 4, admins: 1, … }`. */
export function viewCounts(people, now = Date.now()) {
  const counts = {};
  for (const view of PEOPLE_VIEWS) counts[view.key] = (people ?? []).filter((p) => view.test(p, now)).length;
  return counts;
}

/**
 * When `iso` was, in words, relative to `now` (ms): "just now", "5 minutes ago", "3 hours ago",
 * "yesterday", "4 days ago", "3 weeks ago", "5 months ago", "2 years ago". "" for none.
 */
export function agoText(iso, now = Date.now()) {
  const then = Date.parse(iso ?? '');
  if (Number.isNaN(then)) return '';
  const seconds = Math.max(0, (now - then) / 1000);
  const plural = (n, word) => `${n} ${word}${n === 1 ? '' : 's'} ago`;
  if (seconds < 60) return 'just now';
  if (seconds < 3600) return plural(Math.floor(seconds / 60), 'minute');
  if (seconds < 86400) return plural(Math.floor(seconds / 3600), 'hour');
  const days = Math.floor(seconds / 86400);
  if (days === 1) return 'yesterday';
  if (days < 14) return `${days} days ago`;
  if (days < 60) return plural(Math.floor(days / 7), 'week');
  if (days < 730) return plural(Math.floor(days / 30), 'month');
  return plural(Math.floor(days / 365), 'year');
}

/** The line under a person's email: "Last signed in 3 days ago", or "Never signed in". */
export function lastSeenText(person, now = Date.now()) {
  if (!person?.last_sign_in) return 'Never signed in';
  return `Last signed in ${agoText(person.last_sign_in, now)}`;
}

/** Letters and digits that cannot be mistaken for each other when read aloud or copied by hand. */
export const PASSWORD_ALPHABET = 'abcdefghjkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789';

/**
 * A new password of four groups of five characters from PASSWORD_ALPHABET joined by hyphens
 * ("Hk7pq-2mZtw-…", 23 characters, about 115 bits). `random(n)` gives `n` random bytes
 * (crypto.getRandomValues by default); bytes that would bias the choice are drawn again.
 */
export function generatePassword(random = (n) => crypto.getRandomValues(new Uint8Array(n))) {
  const size = PASSWORD_ALPHABET.length;
  const limit = 256 - (256 % size);
  const chars = [];
  while (chars.length < 20) {
    for (const byte of random(32)) {
      if (byte < limit && chars.length < 20) chars.push(PASSWORD_ALPHABET[byte % size]);
    }
  }
  return [0, 5, 10, 15].map((at) => chars.slice(at, at + 5).join('')).join('-');
}
/** The people as CSV (UTF-8, CRLF): name, email, administrator, disabled, joined, last sign-in. */
export function peopleCsv(people) {
  const cell = (value) => {
    let text = String(value ?? '');
    if (/^[=+\-@\t\r]/.test(text)) text = `'${text}`; // never a formula in a spreadsheet
    return `"${text.replace(/"/g, '""')}"`;
  };
  const rows = [['Name', 'Email', 'Administrator', 'Disabled', 'Joined', 'Last signed in']];
  for (const p of people ?? []) {
    rows.push([p.name, p.email, p.is_admin ? 'yes' : 'no', p.disabled ? 'yes' : 'no', p.created_at ?? '', p.last_sign_in ?? '']);
  }
  return rows.map((row) => row.map(cell).join(',')).join('\r\n') + '\r\n';
}

/**
 * What a bulk action does to the people chosen: `{ act, skip }`, the ones it applies to and
 * those it leaves out with why. Disabling never touches yourself (sign out with the account
 * menu instead) and skips the already disabled; enabling skips the enabled.
 */
export function bulkTargets(action, people, meId) {
  const act = [];
  const skip = [];
  for (const person of people ?? []) {
    if (action === 'disable' && person.id === meId) skip.push({ person, why: 'that is you' });
    else if (action === 'disable' && person.disabled) skip.push({ person, why: 'already disabled' });
    else if (action === 'enable' && !person.disabled) skip.push({ person, why: 'already enabled' });
    else if (action === 'sign-out' && person.id === meId) skip.push({ person, why: 'that is you' });
    else act.push(person);
  }
  return { act, skip };
}

/** Where a person is signed in, in words: "Signed in on 2 devices or browsers", or '' for none. */
export function presenceText(person) {
  const count = Number(person?.sessions) || 0;
  if (person?.disabled || count === 0) return '';
  return `Signed in on ${count} ${count === 1 ? 'device or browser' : 'devices or browsers'}`;
}

/** How `person` stands with Microsoft sign-in, as the list marks them; '' for not at all. */
export function microsoftMark(person) {
  if (person?.microsoft === 'linked') return 'Microsoft';
  return person?.microsoft === 'connect_next' ? 'Connects at next Microsoft sign-in' : '';
}

/** The Microsoft actions on `person`: `[{ key, label }]`, `key` naming what to do. */
export function microsoftActions(person) {
  if (person?.microsoft === 'linked') return [{ key: 'unlink', label: 'Remove Microsoft link' }];
  if (person?.microsoft === 'connect_next') return [{ key: 'dont-connect', label: 'Don’t connect' }];
  return [{ key: 'connect', label: 'Connect at next Microsoft sign-in' }];
}

/** Why `person`'s Microsoft link cannot be removed, known before asking: it is your own and you
 * have no password. '' when it can be. */
export function ownLinkRefusal(person, self) {
  return self && !person.has_password ? messageFor('microsoft_only_sign_in') : '';
}

/** What is asked before `person`'s Microsoft link is removed; `self` when it is your own. */
export function removeMicrosoftText(person, self = false) {
  if (self) return 'Remove your own Microsoft link? If you are signed in with Microsoft you will be signed out at once.';
  const text = `${person.name || person.email} will be signed out of sessions started with Microsoft.`;
  return person.has_password ? text : `${text} Without a password they can’t sign in until they have one.`;
}
