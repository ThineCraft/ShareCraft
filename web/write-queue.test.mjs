import test from 'node:test';
import assert from 'node:assert/strict';
import { awayText, fileWaitingText, queuedKind, queuedWritable, queueTexts } from './write-queue.js';

test('awayText names the store and the count', () => {
  const source = {
    mode: 'read_write',
    write_state: 'away',
    away_reason: 'unreachable',
    away_since: '2026-12-01T10:00:00Z',
    writes: { saving: 37 },
  };
  const text = awayText(source, { unreachable: "The file share can't be reached" }, 'the file share', Date.parse('2026-12-02T10:00:00Z'));
  assert.ok(text.startsWith("The file share can't be reached since "), text);
  assert.ok(text.includes('37 changes waiting. Editing carries on.'), text);
  // A reason the words do not know falls back to the store's own name.
  const unknown = awayText({ ...source, away_reason: 'full' }, {}, 'the file share');
  assert.ok(unknown.startsWith("The file share can't be reached"), unknown);
  assert.equal(awayText({ ...source, write_state: 'ok' }, {}, 'GitHub'), '');
});

test('fileWaitingText names the store', () => {
  assert.equal(fileWaitingText({ waiting: true }, 'GitHub'), 'Waiting to go to GitHub');
  assert.equal(fileWaitingText({ waiting: true, waiting_reason: 'Locked.' }, 'the file share'), 'Waiting to go to the file share. Locked.');
  assert.equal(fileWaitingText({ waiting: true, failed: 'No.' }, 'GitHub'), '');
  assert.equal(fileWaitingText(null, 'GitHub'), '');
});

test('queuedKind of each answer', () => {
  assert.equal(queuedKind({ kind: 'sharepoint' }), 'sharepoint');
  assert.equal(queuedKind({ kind: 'share' }), 'share');
  assert.equal(queuedKind({ repository: 'o/r', branch: 'main' }), 'github');
  assert.equal(queuedKind({ kind: 's3' }), null);
  assert.equal(queuedKind(null), null);
  assert.equal(queuedWritable({ kind: 'share', mode: 'read_write' }), true);
  assert.equal(queuedWritable({ repository: 'o/r' }), false);
  assert.equal(queuedWritable({ kind: 's3', mode: 'read_write' }), false);
});

test('queueTexts of each kind', () => {
  assert.equal(queueTexts('sharepoint').storeName, 'SharePoint');
  assert.equal(queueTexts('share').storeName, 'the file share');
  assert.equal(queueTexts('github').storeName, 'GitHub');
  assert.equal(queueTexts('share').copyOut, false);
  assert.equal(queueTexts('github').copyOut, true);
  assert.equal(queueTexts('s3'), null);
});