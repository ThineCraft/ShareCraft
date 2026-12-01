import test from 'node:test';
import assert from 'node:assert/strict';
import { credentialsCsv, IMPORT_MAX, importPlan, parseCsv } from './people-import.js';

test('parseCsv reads quotes, separators, line ends and a byte order mark', () => {
  assert.deepEqual(parseCsv('﻿Name,Email\r\n"Lee, Ann",ann@x.test\n\n"Say ""hi""";b@x.test\r\n'), [
    ['Name', 'Email'],
    ['Lee, Ann', 'ann@x.test'],
    ['Say "hi"', 'b@x.test'],
  ]);
  assert.deepEqual(parseCsv(''), []);
  assert.deepEqual(parseCsv('a\tb'), [['a', 'b']]);
});

test('importPlan finds the columns by header and says why a row is left out', () => {
  const plan = importPlan(parseCsv('Email,Full name\nnew@x.test,New Person\nANN@x.test,Ann\nnew@x.test,Again\nbad,Bad\n,Nobody'), ['ann@x.test']);
  assert.equal(plan.adding, 1);
  assert.deepEqual(plan.rows.map((row) => [row.line, row.name, row.email, row.status, row.why]), [
    [2, 'New Person', 'new@x.test', 'add', ''],
    [3, 'Ann', 'ANN@x.test', 'skip', 'already a person here'],
    [4, 'Again', 'new@x.test', 'skip', 'twice in the file'],
    [5, 'Bad', 'bad', 'skip', 'not an email address'],
    [6, 'Nobody', '', 'skip', 'no email address'],
  ]);
});

test('importPlan without a header takes name then email, or a single column of addresses', () => {
  assert.deepEqual(importPlan(parseCsv('Cy,cy@x.test')).rows[0], { line: 1, name: 'Cy', email: 'cy@x.test', status: 'add', why: '' });
  assert.deepEqual(importPlan(parseCsv('dee@x.test\neve@x.test')).rows.map((row) => [row.name, row.email, row.status]), [['dee', 'dee@x.test', 'add'], ['eve', 'eve@x.test', 'add']]);
});

test('importPlan stops at IMPORT_MAX', () => {
  const rows = Array.from({ length: IMPORT_MAX + 2 }, (_, i) => [`P${i}`, `p${i}@x.test`]);
  const plan = importPlan(rows);
  assert.equal(plan.adding, IMPORT_MAX);
  assert.equal(plan.rows.at(-1).why, `more than ${IMPORT_MAX} in one import`);
});

test('credentialsCsv quotes every cell and never starts a formula', () => {
  assert.equal(credentialsCsv([{ name: '=cmd', email: 'a@x.test', password: 'abc-def' }]), '"Name","Email","Password"\r\n"\'=cmd","a@x.test","abc-def"\r\n');
});
