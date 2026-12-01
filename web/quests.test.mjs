import test from 'node:test';
import assert from 'node:assert/strict';
import { celebrationText, learned, progress, SKILLS, skillForPage } from './quests.js';

test('there are eight skills, each with a title and a hint', () => {
  assert.equal(SKILLS.length, 8);
  assert.equal(new Set(SKILLS.map((s) => s.key)).size, 8);
  for (const skill of SKILLS) assert.ok(skill.title && skill.hint);
});

test('opening some pages teaches a skill', () => {
  assert.equal(skillForPage('/library.html'), 'library');
  assert.equal(skillForPage('/file.html'), 'file');
  assert.equal(skillForPage('/doc.html'), 'file');
  assert.equal(skillForPage('/bin.html'), 'bin');
  assert.equal(skillForPage('/'), null);
});

test('only known skills with a time count', () => {
  assert.deepEqual(learned({ library: 5, nonsense: 3, file: 'soon' }), { library: 5 });
  assert.deepEqual(learned(null), {});
});

test('progress counts what is learned', () => {
  assert.deepEqual(progress({}), { done: 0, total: 8, percent: 0, all: false });
  assert.deepEqual(progress({ library: 1, file: 2 }), { done: 2, total: 8, percent: 25, all: false });
  const everything = Object.fromEntries(SKILLS.map((s) => [s.key, 1]));
  assert.equal(progress(everything).all, true);
});

test('the celebration says what was learned and how far along', () => {
  assert.equal(celebrationText('upload', { upload: 1, file: 1 }), 'Skill learned: Upload a file. 2 of 8.');
  const everything = Object.fromEntries(SKILLS.map((s) => [s.key, 1]));
  assert.match(celebrationText('bin', everything), /That is all 8/);
});
