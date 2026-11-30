import test from 'node:test';
import assert from 'node:assert/strict';
import { historyRows, openTarget, restoresHere, versionBar, versionId } from './history.js';

const UTC = { language: 'en-GB', timeZone: 'UTC' };
const NOW = Date.parse('2026-11-30T15:00:00Z');
const DOC = '0b9e2c1a-1111-4a4a-8888-123456789abc';
const rev = (n) => String(n).repeat(40).slice(0, 40);

// The design's mock-up, as `GET /api/docs/{id}/history` answers it.
const answer = {
  online: true,
  kept: true,
  versions: [
    { revision: rev(1), kind: 'waiting', label: null, at: '2026-11-30T14:02:00Z', by: 'Alex', where: 'sharecraft', size: 10, held: true, covered: false, current: true, can_restore: false },
    { revision: rev(2), kind: 'sharepoint', label: '4.0', at: '2026-11-30T09:15:00Z', by: 'Sam', where: 'sharepoint', size: 9, held: true, covered: true, current: false, can_restore: true },
    { revision: rev(3), kind: 'sharepoint', label: '3.0', at: '2026-11-28T16:40:00Z', by: 'Alex', where: 'sharecraft', size: 8, held: true, covered: false, current: false, can_restore: true },
    { revision: rev(4), kind: 'sharepoint', label: '2.0', at: '2026-11-12T10:03:00Z', by: 'Sam', where: 'sharepoint', size: 7, held: false, covered: false, current: false, can_restore: false },
  ],
};

test('historyRows: the mock-up, newest first, in plain words', () => {
  const away = { ...answer, online: false };
  const rows = historyRows(away, { now: NOW, regional: UTC });
  assert.deepEqual(
    rows.map((row) => [row.when, row.who, row.label, row.note, row.canOpen, row.canRestore]),
    [
      ['Today 14:02', 'Alex (ShareCraft)', '', 'Waiting to go to SharePoint', true, false],
      ['Today 09:15', 'Sam (SharePoint)', '4.0', 'Covered by a ShareCraft change', true, true],
      ['28 Nov 16:40', 'Alex (ShareCraft)', '3.0', '', true, true],
      ['12 Nov 10:03', 'Sam (SharePoint)', '2.0', 'Not held here (opens when SharePoint is back)', false, false],
    ],
  );
  assert.equal(rows[0].revision, rev(1));
});

test('historyRows: online, a version not held opens (it is fetched)', () => {
  const rows = historyRows(answer, { now: NOW, regional: UTC });
  assert.equal(rows[3].note, '');
  assert.equal(rows[3].canOpen, true);
});

test('historyRows: odd answers never throw and name nobody wrongly', () => {
  assert.deepEqual(historyRows(null), []);
  assert.deepEqual(historyRows({ versions: 'no' }), []);
  const [row] = historyRows({ online: true, versions: [{ revision: null, kind: 'sharepoint', at: 'never', by: '' }] }, { now: NOW, regional: UTC });
  assert.equal(row.who, 'Someone (SharePoint)');
  assert.equal(row.canOpen, false);
  assert.equal(row.canRestore, false);
  assert.equal(row.when, '');
  // Another year says its year.
  const [old] = historyRows({ online: true, versions: [{ revision: rev(5), at: '2025-03-04T08:00:00Z', by: 'Ann', where: 'sharepoint', held: true }] }, { now: NOW, regional: UTC });
  assert.equal(old.when, '4 Mar 2025 08:00');
});

test('versionBar: which version, when, and that it is read-only', () => {
  const [, covered, sent] = answer.versions;
  assert.equal(versionBar(sent, { now: NOW, regional: UTC }), 'Version 3.0, 28 Nov 16:40. Read-only.');
  assert.equal(versionBar(covered, { now: NOW, regional: UTC }), 'Version 4.0, today 09:15. Read-only.');
  assert.equal(
    versionBar(answer.versions[0], { now: NOW, regional: UTC }),
    'The change waiting to go to SharePoint, today 14:02. Read-only.',
  );
  assert.equal(versionBar({ at: '2026-11-28T16:40:00Z' }, { now: NOW, regional: UTC }), 'Version from 28 Nov 16:40. Read-only.');
  assert.equal(versionBar(null), 'An earlier version. Read-only.');
});

test('openTarget: editors and previews open on the page, the rest downloads', () => {
  assert.deepEqual(openTarget({ id: DOC, name: 'Budget.xlsx', editor: 'gridcraft' }, rev(3)), {
    href: `/file.html?doc=${DOC}&version=${rev(3)}`,
    download: false,
  });
  assert.equal(openTarget({ id: DOC, name: 'Letter.docx', editor: 'wordcraft' }, rev(3)).download, false);
  assert.equal(openTarget({ id: DOC, name: 'photo.png', editor: 'other' }, rev(3)).download, false);
  assert.deepEqual(openTarget({ id: DOC, name: 'archive.zip', editor: 'other' }, rev(3)), {
    href: `/api/docs/${DOC}/content?revision=${rev(3)}`,
    download: true,
  });
});

test('versionId: only 40 hexadecimal digits name a version', () => {
  assert.equal(versionId(`?doc=${DOC}&version=${rev('a')}`), rev('a'));
  assert.equal(versionId(`?doc=${DOC}&version=${rev('A')}`), rev('a'));
  assert.equal(versionId(`?doc=${DOC}`), '');
  assert.equal(versionId(`?doc=${DOC}&version=../x`), '');
  assert.equal(versionId(`?doc=${DOC}&version=${'a'.repeat(41)}`), '');
});

test('restoresHere: a page in the file room restores from the version page', () => {
  // A preview page holds no room: Restore is in the panel.
  assert.equal(restoresHere({}), true);
  assert.equal(restoresHere(), true);
  // An editor page holds the file's room, a file session or a live room: the panel sends people
  // to the version's own page, as a restore waits for the room to close.
  assert.equal(restoresHere({ session: true }), false);
  assert.equal(restoresHere({ live: true }), false);
  assert.equal(restoresHere({ live: true, session: true }), false);
});