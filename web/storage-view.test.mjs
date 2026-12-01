import test from 'node:test';
import assert from 'node:assert/strict';
import { leftOutLines, overdueSince, changeWords, connectionFacts, disconnectWords, everyText, pollChoices, storageCsv, KINDS, libraryNames, rootUsers, kindOf, sourceHealth, STORAGE_VIEWS, storageIn, storageSortOf, storageSummary, storageViewCounts, storageViewOf, syncTargets } from './storage-view.js';

const NOW = Date.parse('2026-12-01T12:00:00Z');
const row = (patch = {}) => ({
  kind: 'share', state: 'ok', site: { archived: false }, write_state: 'ok', writes_pending: 0, writes_failed: 0,
  files: 10, bytes: 1000, last_synced_at: '2026-12-01T11:50:00Z', ...patch,
});

test('sourceHealth: the worst thing wins, in plain words', () => {
  assert.equal(sourceHealth(row()).tone, 'ok');
  assert.equal(sourceHealth(row()).label, 'In step');
  assert.equal(sourceHealth(row({ site: { archived: true }, state: 'failed' })).label, 'Paused');
  assert.deepEqual(sourceHealth(row({ state: 'not_connected', last_error: 'Bad token.' })), { tone: 'stop', label: 'Not connected', detail: 'Bad token.' });
  assert.equal(sourceHealth(row({ state: 'failed', writes_failed: 2 })).label, 'Sync failed');
  assert.equal(sourceHealth(row({ writes_failed: 2 })).detail, '2 changes could not be written to the storage.');
  assert.equal(sourceHealth(row({ state: 'rate_limited' })).tone, 'warn');
  assert.equal(sourceHealth(row({ write_state: 'away' })).label, 'Unreachable');
  assert.equal(sourceHealth(row({ write_state: 'blocked', write_error: 'Disk full.' })).detail, 'Disk full.');
  assert.equal(sourceHealth(row({ state: 'connecting' })).tone, 'info');
  assert.match(sourceHealth(row({ writes_pending: 3 }), NOW).detail, /3 changes are on the way\.$/);
});

test('storageSummary counts kinds, size, files, problems and waiting changes', () => {
  const summary = storageSummary([
    row(),
    row({ kind: 's3', state: 'failed', bytes: 500 }),
    row({ kind: 's3', write_state: 'away', writes_pending: 4 }),
    row({ kind: 'github', files: 1 }),
  ], NOW);
  assert.deepEqual(summary, { total: 4, bytes: 3500, files: 31, problems: 1, attention: 1, writes: 4, byKind: { share: 1, s3: 2, sharepoint: 0, github: 1 } });
  assert.equal(storageSummary(null).total, 0);
});

test('every kind has a label', () => {
  for (const kind of KINDS) assert.ok(kind.label && kind.short);
  assert.equal(kindOf('ftp').label, 'ftp');
});

test('storageIn: views keep the right rows; health order puts trouble first', () => {
  const rows = [
    row({ library: { name: 'B' }, site: { name: 'Eng', archived: false }, bytes: 5, last_checked_at: '2026-12-01T11:55:00Z' }),
    row({ library: { name: 'A' }, site: { name: 'Eng', archived: false }, kind: 's3', state: 'failed', bytes: 50, mode: 'read_write', last_checked_at: '2026-12-01T10:00:00Z' }),
    row({ library: { name: 'C' }, site: { name: 'Art', archived: false }, write_state: 'away', bytes: 20 }),
  ];
  const names = (list) => list.map((r) => r.library.name);
  assert.deepEqual(names(storageIn(rows, { now: NOW })), ['A', 'C', 'B']);
  assert.deepEqual(names(storageIn(rows, { sort: 'site', now: NOW })), ['C', 'A', 'B']);
  assert.deepEqual(names(storageIn(rows, { sort: 'size', now: NOW })), ['A', 'C', 'B']);
  assert.deepEqual(names(storageIn(rows, { sort: 'checked', now: NOW })), ['C', 'A', 'B'], 'never checked first');
  assert.deepEqual(names(storageIn(rows, { view: 'attention', now: NOW })), ['A', 'C']);
  assert.deepEqual(names(storageIn(rows, { view: 's3', now: NOW })), ['A']);
  assert.deepEqual(names(storageIn(rows, { view: 'writable', now: NOW })), ['A']);
  assert.deepEqual(storageViewCounts(rows, NOW), { all: 3, attention: 2, share: 2, s3: 1, sharepoint: 0, github: 0, writable: 1 });
  assert.equal(storageViewOf('nope').key, 'all');
  assert.equal(storageSortOf('nope').key, 'health');
  assert.equal(new Set(STORAGE_VIEWS.map((v) => v.key)).size, STORAGE_VIEWS.length);
});

test('syncTargets leaves out archived, syncing and rate-limited libraries, saying why', () => {
  const { sync, skip } = syncTargets([
    row({ library: { name: 'A' } }),
    row({ library: { name: 'B' }, site: { archived: true } }),
    row({ library: { name: 'C' }, state: 'syncing' }),
    row({ library: { name: 'D' }, state: 'rate_limited' }),
    row({ library: { name: 'E' }, state: 'failed' }),
  ]);
  assert.deepEqual(sync.map((r) => r.library.name), ['A', 'E']);
  assert.deepEqual(skip.map((s) => [s.row.library.name, s.why]), [['B', 'its site is archived'], ['C', 'already syncing'], ['D', 'waiting out a rate limit']]);
});

test('connectionFacts lists only what is known, in words', () => {
  const facts = connectionFacts(row({ kind: 's3', via: 'Wasabi', place: 'photos/2026', mode: 'read_write', poll_seconds: 300, state: 'failed', retry_at: 'R', last_error: 'Timed out.', last_checked_at: 'C', hidden: 2, writes_pending: 3, writes_failed: 1, connected_by: 'Ann' }), (iso) => (iso ? `at ${iso}` : ''));
  const map = Object.fromEntries(facts.map((f) => [f.label, f.value]));
  assert.equal(map.Storage, 'S3 storage');
  assert.equal(map['Approved storage'], 'Wasabi');
  assert.equal(map['Reads from'], 'photos/2026');
  assert.equal(map['Looks for changes'], 'every 5 minutes');
  assert.equal(map['Tries again'], 'at R');
  assert.equal(map.Files, '10 (2 left out)');
  assert.equal(map['Changes on the way'], '3, 1 failed');
  assert.equal(map['Next check'], undefined, 'unknown facts are left out');
  assert.equal(connectionFacts(row({ kind: 'sharepoint', via: 'Contoso' }))[1].label, 'Connection');
});

test('everyText says how often', () => {
  assert.equal(everyText(60), 'every minute');
  assert.equal(everyText(3600), 'every hour');
  assert.equal(everyText(7200), 'every 2 hours');
  assert.equal(everyText(90), 'every 90 seconds');
  assert.equal(everyText(0), '');
});

test('rootUsers finds the share libraries in a folder, ignoring case and slashes, not look-alikes', () => {
  const lib = (name, place, kind = 'share') => row({ kind, place, library: { name }, site: { name: 'Eng', archived: false } });
  const rows = [lib('A', 'J:\\Share\\Handbook'), lib('B', 'j:/share'), lib('C', 'J:\\Shared\\X'), lib('D', 'J:\\Share\\Y', 's3')];
  assert.deepEqual(rootUsers('J:\\Share\\', rows).map((r) => r.library.name), ['A', 'B']);
  assert.deepEqual(rootUsers('', rows), []);
  assert.equal(libraryNames(rootUsers('J:\\Share', rows)), 'A (Eng) and B (Eng)');
  assert.equal(libraryNames([...rows, ...rows].slice(0, 5), 3), 'A (Eng), B (Eng), C (Eng) and 2 more');
  assert.equal(libraryNames([rows[0]]), 'A (Eng)');
});

test('storageCsv: a header, one line per library, health in words, formulas quoted out', () => {
  const text = storageCsv([row({ library: { name: '=Sum' }, site: { name: 'Eng "A"' }, place: 'J:\\Share', poll_seconds: 300, state: 'failed', last_error: 'Gone.' })], NOW);
  const lines = text.split('\r\n');
  assert.equal(lines.length, 3, 'header, one row, final newline');
  assert.match(lines[0], /^"Library","Site","Storage"/);
  assert.match(lines[1], /^"'=Sum","Eng ""A""","File share","","J:\\Share","read-only","Sync failed","Gone\.","10","1000"/);
  assert.match(lines[1], /"every 5 minutes",""$/);
  assert.equal(storageCsv([]).split('\r\n').length, 2);
});

test('pollChoices offers the usual intervals and keeps an unusual current one', () => {
  assert.deepEqual(pollChoices(300).map((c) => c.value), [60, 300, 900, 1800, 3600, 21600, 86400]);
  assert.equal(pollChoices(300)[1].label, 'Every 5 minutes');
  assert.deepEqual(pollChoices(120).map((c) => c.value).slice(0, 3), [60, 120, 300]);
});

test('disconnectWords: share and SharePoint files go to the bin; S3 and GitHub keep them', () => {
  assert.match(disconnectWords(row({ library: { name: 'H' } })).question, /^Disconnect “H” from the file share\? .*recycle bin/);
  assert.match(disconnectWords(row({ kind: 'sharepoint' })).done, /Nothing in SharePoint/);
  assert.match(disconnectWords(row({ kind: 's3' })).question, /files stay in the library/);
  assert.equal(disconnectWords(row({ kind: 'github' })).button, 'Disconnect repository');
});

test('changeWords: failed changes say why and how often; waiting ones when next', () => {
  assert.deepEqual(changeWords({ what: 'rename', state: 'failed', error: 'Refused.', attempts: 3 }), { what: 'Renamed or moved', tone: 'stop', status: 'Refused. Tried 3 times.' });
  assert.equal(changeWords({ what: 'file', state: 'failed', attempts: 1 }).status, 'It could not be written. Tried 1 time.');
  assert.equal(changeWords({ what: 'delete', state: 'saving', next_try_at: 'T' }, (t) => `at ${t}`).status, 'Waiting to be written. Next try at T.');
  assert.equal(changeWords({ what: 'folder', state: 'saving' }).what, 'New folder');
});

test('overdueSince: a quiet connection is overdue after three intervals, never under 15 minutes', () => {
  const at = (minutes) => new Date(NOW - minutes * 60000).toISOString();
  assert.equal(overdueSince(row({ poll_seconds: 300, last_checked_at: at(14) }), NOW), null, 'the 15-minute floor');
  assert.equal(overdueSince(row({ poll_seconds: 300, last_checked_at: at(16) }), NOW), at(16));
  assert.equal(overdueSince(row({ poll_seconds: 3600, last_checked_at: at(120) }), NOW), null);
  assert.equal(overdueSince(row({ poll_seconds: 300, state: 'failed', last_checked_at: at(600) }), NOW), null);
  assert.equal(overdueSince(row({ poll_seconds: 300, site: { archived: true }, last_checked_at: at(600) }), NOW), null);
  const health = sourceHealth(row({ poll_seconds: 300, last_checked_at: at(60) }), NOW);
  assert.equal(health.label, 'Overdue');
  assert.equal(health.tone, 'warn');
  assert.match(health.detail, /should look every 5 minutes/);
});

test('leftOutLines says why files are left out, by kind', () => {
  assert.deepEqual(leftOutLines(row({ hidden: 0 })), []);
  assert.deepEqual(leftOutLines(row({ hidden: 3, hidden_by: { system: 3 } })), ['3 hidden or system files']);
  assert.deepEqual(leftOutLines(row({ kind: 'sharepoint', hidden: 2, hidden_by: { restricted: 2 } })), ['2 files in folders with their own SharePoint permissions']);
  assert.deepEqual(leftOutLines(row({ kind: 's3', hidden: 1, hidden_by: {} })), ['1 file is left out by the library’s file rules.']);
});