// Connected libraries (storage.html): every library kept in step with outside storage, across
// all sites, read from GET /api/admin/sources. This module says how each one is doing in plain
// words and sums them up. Pure and tested: `KINDS`, `sourceHealth`, `storageSummary`.

import { hiddenLines } from './source-panel.js';
import { sharePointHiddenLines } from './sharepoint.js';

/** The kinds of outside storage, in the order shown. */
export const KINDS = Object.freeze([
  { key: 'share', label: 'File share', short: 'Share' },
  { key: 's3', label: 'S3 storage', short: 'S3' },
  { key: 'sharepoint', label: 'SharePoint', short: 'SharePoint' },
  { key: 'github', label: 'GitHub', short: 'GitHub' },
]);

/** The kind named `key`, or a plain stand-in. */
export function kindOf(key) {
  return KINDS.find((kind) => kind.key === key) ?? { key, label: String(key), short: String(key) };
}

const plural = (n, one, many) => `${n} ${n === 1 ? one : many}`;

/** A time as "14:05" on the same day, else a short date and time. */
function when(iso, now) {
  const at = new Date(iso);
  if (Number.isNaN(at.getTime())) return '';
  const same = new Date(now).toDateString() === at.toDateString();
  return same
    ? at.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' })
    : at.toLocaleString(undefined, { day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit' });
}

/**
 * How a connected library is doing: `{ tone, label, detail }`, `tone` one of 'stop' (it needs
 * someone), 'warn' (it will sort itself out, or works only partly), 'info' (in progress or
 * paused) and 'ok'. The worst thing wins: a refused connection, then a failed sync, then
 * changes that could not be written, then the rest.
 */
export function sourceHealth(row, now = Date.now()) {
  const r = row ?? {};
  if (r.site?.archived) return { tone: 'info', label: 'Paused', detail: 'Its site is archived, so it is not synced.' };
  if (r.state === 'not_connected') {
    return { tone: 'stop', label: 'Not connected', detail: r.last_error || 'The storage no longer accepts this connection. Change the connection to fix it.' };
  }
  if (r.state === 'failed') {
    const retry = r.retry_at ? ` Tries again at ${when(r.retry_at, now)}.` : '';
    return { tone: 'stop', label: 'Sync failed', detail: `${r.last_error || 'The last sync did not finish.'}${retry}` };
  }
  if (Number(r.writes_failed) > 0) {
    return { tone: 'stop', label: 'Changes not saved', detail: `${plural(Number(r.writes_failed), 'change', 'changes')} could not be written to the storage.` };
  }
  if (r.state === 'rate_limited') {
    return { tone: 'warn', label: 'Waiting', detail: `The storage asked ShareCraft to slow down.${r.retry_at ? ` Tries again at ${when(r.retry_at, now)}.` : ''}` };
  }
  if (r.write_state === 'away') return { tone: 'warn', label: 'Unreachable', detail: r.write_error || 'The storage cannot be reached; changes wait until it can.' };
  if (r.write_state === 'blocked') return { tone: 'warn', label: 'Read-only for now', detail: r.write_error || 'The storage does not accept changes at the moment.' };
  if (r.state === 'connecting') return { tone: 'info', label: 'Connecting', detail: 'Not read yet.' };
  const quiet = overdueSince(r, now);
  if (quiet) {
    return { tone: 'warn', label: 'Overdue', detail: `Not checked since ${when(r.last_checked_at, now)}, though it should look ${everyText(r.poll_seconds)}. The server may be too busy, or stopped syncing.` };
  }
  if (r.state === 'syncing') return { tone: 'info', label: 'Syncing', detail: 'Reading the storage now.' };
  const synced = r.last_synced_at ? `Last in step at ${when(r.last_synced_at, now)}.` : '';
  const waiting = Number(r.writes_pending) > 0 ? ` ${plural(Number(r.writes_pending), 'change is', 'changes are')} on the way.` : '';
  return { tone: 'ok', label: 'In step', detail: `${synced}${waiting}`.trim() };
}

/**
 * The figures above the list: `{ total, bytes, files, problems, attention, writes, byKind:
 * { share: n, … } }`; `problems` counts 'stop', `attention` counts 'warn'.
 */
export function storageSummary(rows, now = Date.now()) {
  const list = Array.isArray(rows) ? rows : [];
  const byKind = Object.fromEntries(KINDS.map((kind) => [kind.key, 0]));
  let bytes = 0;
  let files = 0;
  let problems = 0;
  let attention = 0;
  let writes = 0;
  for (const row of list) {
    byKind[row.kind] = (byKind[row.kind] ?? 0) + 1;
    bytes += Number(row.bytes) || 0;
    files += Number(row.files) || 0;
    writes += Number(row.writes_pending) || 0;
    const { tone } = sourceHealth(row, now);
    if (tone === 'stop') problems += 1;
    if (tone === 'warn') attention += 1;
  }
  return { total: list.length, bytes, files, problems, attention, writes, byKind };
}

const TONE_RANK = { stop: 0, warn: 1, info: 2, ok: 3 };

/** The quick views above the list. */
export const STORAGE_VIEWS = Object.freeze([
  { key: 'all', label: 'All', test: () => true },
  { key: 'attention', label: 'Needs attention', test: (row, now) => ['stop', 'warn'].includes(sourceHealth(row, now).tone) },
  ...KINDS.map((kind) => ({ key: kind.key, label: kind.label, test: (row) => row.kind === kind.key })),
  { key: 'writable', label: 'Read and write', test: (row) => row.mode === 'read_write' },
]);

/** The orders the list can take. */
export const STORAGE_SORTS = Object.freeze([
  { key: 'health', label: 'Needs attention first' },
  { key: 'site', label: 'Site and library' },
  { key: 'size', label: 'Largest first' },
  { key: 'checked', label: 'Longest since checked' },
]);

/** The view named `key`, or All. */
export function storageViewOf(key) {
  return STORAGE_VIEWS.find((view) => view.key === key) ?? STORAGE_VIEWS[0];
}

/** The sort named `key`, or the health order. */
export function storageSortOf(key) {
  return STORAGE_SORTS.find((sort) => sort.key === key) ?? STORAGE_SORTS[0];
}

/** How many each view would show: `{ all: n, attention: n, … }`. */
export function storageViewCounts(rows, now = Date.now()) {
  const list = Array.isArray(rows) ? rows : [];
  return Object.fromEntries(STORAGE_VIEWS.map((view) => [view.key, list.filter((row) => view.test(row, now)).length]));
}

/** The rows `view` keeps, in the order `sort` gives (ties by site then library name). */
export function storageIn(rows, { view = 'all', sort = 'health', now = Date.now() } = {}) {
  const chosen = storageViewOf(view);
  const name = (row) => `${row.site?.name ?? ''}\u0000${row.library?.name ?? ''}`.toLocaleLowerCase();
  const byName = (a, b) => name(a).localeCompare(name(b));
  const checked = (row) => (row.last_checked_at ? Date.parse(row.last_checked_at) : -Infinity);
  const order = {
    health: (a, b) => TONE_RANK[sourceHealth(a, now).tone] - TONE_RANK[sourceHealth(b, now).tone] || byName(a, b),
    site: byName,
    size: (a, b) => (Number(b.bytes) || 0) - (Number(a.bytes) || 0) || byName(a, b),
    checked: (a, b) => checked(a) - checked(b) || byName(a, b),
  }[storageSortOf(sort).key];
  return (Array.isArray(rows) ? rows : []).filter((row) => chosen.test(row, now)).sort(order);
}

/**
 * Which of `rows` "Sync now" can wake: `{ sync, skip: [{ row, why }] }`. A library in an
 * archived site is not synced, one already syncing needs nothing, and a rate limit is waited out.
 */
export function syncTargets(rows) {
  const sync = [];
  const skip = [];
  for (const row of Array.isArray(rows) ? rows : []) {
    if (row.site?.archived) skip.push({ row, why: 'its site is archived' });
    else if (row.state === 'syncing') skip.push({ row, why: 'already syncing' });
    else if (row.state === 'rate_limited') skip.push({ row, why: 'waiting out a rate limit' });
    else sync.push(row);
  }
  return { sync, skip };
}

/** "every 5 minutes", "every hour", "every 90 seconds". */
export function everyText(seconds) {
  const s = Number(seconds) || 0;
  if (s <= 0) return '';
  if (s % 3600 === 0) return s === 3600 ? 'every hour' : `every ${s / 3600} hours`;
  if (s % 60 === 0) return s === 60 ? 'every minute' : `every ${s / 60} minutes`;
  return `every ${s} seconds`;
}

/**
 * The facts a library's sheet lists, `[{ label, value }]`, with times put in words by `time`
 * (an ISO text to words; '' for none). Only what is known is listed.
 */
export function connectionFacts(row, time = (iso) => iso ?? '') {
  const r = row ?? {};
  const facts = [
    { label: 'Storage', value: kindOf(r.kind).label },
    { label: r.kind === 'sharepoint' ? 'Connection' : 'Approved storage', value: r.via ?? '' },
    { label: 'Reads from', value: r.place ?? '' },
    { label: 'Changes', value: r.mode === 'read_write' ? 'Made in ShareCraft are written back' : 'Read-only: changes are made in the storage itself' },
    { label: 'Looks for changes', value: everyText(r.poll_seconds) },
    { label: 'Last checked', value: time(r.last_checked_at) },
    { label: 'Last in step', value: time(r.last_synced_at) },
    { label: 'Next check', value: time(r.next_check_at) },
    { label: 'Tries again', value: r.state === 'failed' || r.state === 'rate_limited' ? time(r.retry_at) : '' },
    { label: 'Last problem', value: r.last_error ?? '' },
    { label: 'Writing', value: r.write_error ?? '' },
    { label: 'Files', value: `${Number(r.files) || 0}${Number(r.hidden) ? ` (${Number(r.hidden)} left out)` : ''}` },
    { label: 'Changes on the way', value: Number(r.writes_pending) ? `${r.writes_pending}${Number(r.writes_failed) ? `, ${r.writes_failed} failed` : ''}` : '' },
    { label: 'Connected by', value: r.connected_by ?? '' },
  ];
  return facts.filter((fact) => fact.value !== '' && fact.value !== null && fact.value !== undefined);
}

/** A path for comparing: forward slashes, no trailing slash, lower case (Windows paths ignore case). */
function pathKey(path) {
  return String(path ?? '').replace(/\\/g, '/').replace(/\/+$/, '').toLocaleLowerCase();
}

/** The file-share libraries of `rows` that read from `root` or a folder inside it. */
export function rootUsers(root, rows) {
  const base = pathKey(root);
  if (!base) return [];
  return (Array.isArray(rows) ? rows : []).filter((row) => {
    if (row.kind !== 'share') return false;
    const place = pathKey(row.place);
    return place === base || place.startsWith(`${base}/`);
  });
}

/** "Handbook (Engineering), Archive (Marketing hub) and 2 more", for up to `max` names. */
export function libraryNames(rows, max = 3) {
  const list = Array.isArray(rows) ? rows : [];
  const names = list.slice(0, max).map((row) => `${row.library.name} (${row.site.name})`);
  const more = list.length - names.length;
  if (more > 0) return `${names.join(', ')} and ${more} more`;
  if (names.length <= 1) return names.join('');
  return `${names.slice(0, -1).join(', ')} and ${names.at(-1)}`;
}

/**
 * The connected libraries as CSV (UTF-8, CRLF), one row each, with health in words. Never a
 * secret: places and connection names only. A cell that starts like a formula is quoted out.
 */
export function storageCsv(rows, now = Date.now()) {
  const cell = (value) => {
    let text = String(value ?? '');
    if (/^[=+\-@\t\r]/.test(text)) text = `'${text}`;
    return `"${text.replace(/"/g, '""')}"`;
  };
  const lines = [['Library', 'Site', 'Storage', 'Approved storage or connection', 'Reads from', 'Changes', 'Health', 'Detail', 'Files', 'Bytes', 'Left out', 'Changes on the way', 'Changes failed', 'Last checked', 'Last in step', 'Looks for changes', 'Connected by']];
  for (const r of Array.isArray(rows) ? rows : []) {
    const health = sourceHealth(r, now);
    lines.push([r.library?.name, r.site?.name, kindOf(r.kind).label, r.via ?? '', r.place ?? '', r.mode === 'read_write' ? 'read and write' : 'read-only',
      health.label, health.detail, Number(r.files) || 0, Number(r.bytes) || 0, Number(r.hidden) || 0, Number(r.writes_pending) || 0, Number(r.writes_failed) || 0,
      r.last_checked_at ?? '', r.last_synced_at ?? '', everyText(r.poll_seconds), r.connected_by ?? '']);
  }
  return lines.map((line) => line.map(cell).join(',')).join('\r\n') + '\r\n';
}

/** How often a library may look for changes, in seconds: the choices the sheet offers. */
export const POLL_CHOICES = Object.freeze([60, 300, 900, 1800, 3600, 21600, 86400]);

/** The choices for `current` as `[{ value, label }]`, keeping an unusual current value in order. */
export function pollChoices(current) {
  const values = new Set(POLL_CHOICES);
  const now = Number(current) || 0;
  if (now > 0) values.add(now);
  return [...values].sort((a, b) => a - b).map((value) => {
    const words = everyText(value);
    return { value, label: words.charAt(0).toUpperCase() + words.slice(1) };
  });
}

/**
 * What disconnecting `row` means, in the words the library's own settings use: `{ question,
 * button, done }`. A file share or SharePoint library loses its files to the recycle bin (without
 * content); S3 and GitHub libraries keep them. The storage itself is never changed.
 */
export function disconnectWords(row) {
  const r = row ?? {};
  const name = `“${r.library?.name ?? 'this library'}”`;
  switch (r.kind) {
    case 'share':
      return { question: `Disconnect ${name} from the file share? Its files leave the library and go to the recycle bin without their content. Nothing on the share is changed.`, button: 'Disconnect file share', done: `${name} is disconnected; its files went to the recycle bin. Nothing on the share was changed.` };
    case 'sharepoint':
      return { question: `Disconnect ${name} from SharePoint? Its files leave the library and go to the recycle bin without their content. Nothing in SharePoint is changed.`, button: 'Disconnect SharePoint library', done: `${name} is disconnected; its files went to the recycle bin. Nothing in SharePoint was changed.` };
    case 's3':
      return { question: `Disconnect ${name} from S3 storage? Updates stop, but the files stay in the library. Nothing in the bucket is changed.`, button: 'Disconnect storage', done: `${name} is disconnected. Its files stay in the library.` };
    default:
      return { question: `Disconnect ${name} from GitHub? Updates stop, but the files stay in the library.`, button: 'Disconnect repository', done: `${name} is disconnected. Its files stay in the library.` };
  }
}

const CHANGE_WORDS = { file: 'Content to save', folder: 'New folder', rename: 'Renamed or moved', delete: 'Deleted' };

/**
 * A waiting change (a row of GET /api/admin/sources/{id}/changes) in words: `{ what, tone,
 * status }`. A failed one says why and how often it was tried; a waiting one when it tries next.
 */
export function changeWords(change, time = (iso) => iso ?? '') {
  const c = change ?? {};
  const what = CHANGE_WORDS[c.what] ?? String(c.what ?? '');
  if (c.state === 'failed') {
    const tries = Number(c.attempts) > 0 ? ` Tried ${plural(Number(c.attempts), 'time', 'times')}.` : '';
    return { what, tone: 'stop', status: `${c.error || 'It could not be written.'}${tries}` };
  }
  const next = c.next_try_at ? ` Next try ${time(c.next_try_at)}.` : '';
  return { what, tone: 'info', status: `Waiting to be written.${next}`.trim() };
}

/** How many intervals may pass without a check before a connection counts as overdue. */
export const OVERDUE_INTERVALS = 3;

/**
 * When `row` was last checked if that is longer ago than three of its intervals (and at least
 * 15 minutes), else null. Only an `ok` or `syncing` connection can be overdue: the others wait on
 * purpose or have a problem of their own.
 */
export function overdueSince(row, now = Date.now()) {
  const r = row ?? {};
  if (r.site?.archived || !['ok', 'syncing'].includes(r.state) || !r.last_checked_at) return null;
  const checked = Date.parse(r.last_checked_at);
  if (Number.isNaN(checked)) return null;
  const allowed = Math.max(OVERDUE_INTERVALS * (Number(r.poll_seconds) || 300), 900) * 1000;
  return now - checked > allowed ? r.last_checked_at : null;
}

/**
 * Why files of `row` are left out, a line per reason, in the words the library itself uses: a
 * share's links and system files, SharePoint's own permissions, or (for S3 and GitHub, which
 * count no reasons) the library's file rules.
 */
export function leftOutLines(row) {
  const r = row ?? {};
  const count = Number(r.hidden) || 0;
  if (count === 0) return [];
  const lines = r.kind === 'sharepoint' ? sharePointHiddenLines(r.hidden_by) : r.kind === 'share' ? hiddenLines(r.hidden_by) : [];
  if (lines.length > 0) return lines;
  return [count === 1 ? '1 file is left out by the library’s file rules.' : `${count} files are left out by the library’s file rules.`];
}