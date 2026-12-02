import test from 'node:test';
import assert from 'node:assert/strict';
import {
  AWAY_WORDS,
  CLASSIC_NOTE,
  COPY_OUT,
  EMPTY_FOLDER_NOTE,
  LFS_NOTE,
  STORE_NAME,
  commitLink,
  fileHistoryLink,
  fileNote,
  modePanel,
  summary,
} from './github-writes.js';

const base = { repository: 'octo-org/docs', branch: 'main', mode: 'read_write', write_state: 'ok', writes: { saving: 0, failed: 0 } };

test('names and away words', () => {
  assert.equal(STORE_NAME, 'GitHub');
  assert.equal(AWAY_WORDS.unreachable, "GitHub can't be reached");
  assert.equal(AWAY_WORDS.throttled, 'GitHub asked ShareCraft to slow down');
  assert.equal(AWAY_WORDS.sign_in, 'GitHub refused the token');
  assert.equal(AWAY_WORDS.forbidden, 'The token may no longer write to this repository');
  assert.equal(AWAY_WORDS.gone, 'The repository or branch is gone from GitHub');
  assert.equal(COPY_OUT, true);
});

test('a read-only library keeps the page summary', () => {
  assert.equal(summary({ ...base, mode: 'read_only' }, '', Date.now()), null);
});

test('an away library says why, how many wait, and that editing carries on', () => {
  const s = summary({ ...base, write_state: 'away', away_reason: 'unreachable', writes: { saving: 2 } }, '', Date.now());
  assert.match(s.headline, /^GitHub can't be reached.* 2 changes waiting\. Editing carries on\.$/);
  assert.equal(s.tone, 'attention');
});

test("a protected library uses the server's sentence", () => {
  const s = summary(
    {
      ...base,
      write_state: 'away',
      away_reason: 'protected',
      away_since: null,
      write_error: 'The branch requires pull requests, so ShareCraft can only read it.',
      writes: { saving: 12 },
    },
    '',
    Date.now(),
  );
  assert.equal(s.headline, 'GitHub is not taking changes: the branch now requires pull requests. 12 changes waiting. Editing carries on.');
});

test('changes waiting', () => {
  const s = summary({ ...base, writes: { saving: 3 } }, '', Date.now());
  assert.equal(s.headline, '3 changes waiting to go to GitHub');
  assert.equal(s.tone, 'busy');
});

test('the last change sent links to its commit, https only', () => {
  const s = summary({ ...base, last_sent: { commit: 'a1b2c3d', url: 'https://github.com/octo-org/docs/commit/a1b2c3d' } }, '2 minutes ago', Date.now());
  assert.equal(s.headline, 'Last change sent 2 minutes ago, a1b2c3d');
  assert.equal(s.link, 'https://github.com/octo-org/docs/commit/a1b2c3d');
  assert.equal(commitLink('http://github.com/x'), null);
  assert.equal(commitLink('javascript:alert(1)'), null);
  assert.equal(summary({ ...base, last_sent: { commit: 'a1b2c3d', url: null } }, '', Date.now()).link, null);
});

test('the classic token note shows only for classic', () => {
  assert.equal(modePanel({ ...base, token_kind: 'classic' }, true).classicNote, CLASSIC_NOTE);
  assert.equal(modePanel({ ...base, token_kind: 'fine_grained' }, true).classicNote, null);
});

test('the switch lists the five checks and what failed', () => {
  const panel = modePanel(
    { ...base, mode: 'read_only', check_failed: { check: 'write', message: 'The token may read this repository but not write to it. Give it Contents: read and write.' } },
    true,
  );
  assert.equal(panel.checks.length, 5);
  assert.deepEqual(panel.checks.map((c) => c.failed), [false, false, true, false, false]);
  assert.match(panel.failure, /Contents: read and write/);
  assert.equal(panel.action, 'Make read and write');
  assert.equal(modePanel({ ...base, mode: 'read_only' }, false).action, null);
});

test('owners are asked before waiting changes are discarded', () => {
  const panel = modePanel({ ...base, writes: { saving: 3 } }, false);
  assert.equal(panel.action, 'Make read-only');
  assert.match(panel.discardQuestion, /^3 changes are still waiting to go to GitHub/);
});

test('file marks', () => {
  assert.equal(fileNote({ kind: 'file', lfs: true }), LFS_NOTE);
  assert.equal(fileNote({ kind: 'folder', on_branch: false }), EMPTY_FOLDER_NOTE);
  assert.equal(fileNote({ kind: 'file' }), null);
  assert.equal(EMPTY_FOLDER_NOTE, 'Not in GitHub until it holds a file');
});

test('the history link is https on github.com, and only then', () => {
  const s = { ...base, folder: 'docs', last_sent: { commit: 'a', url: 'https://github.com/x' } };
  assert.equal(fileHistoryLink(s, 'a b.md'), 'https://github.com/octo-org/docs/commits/main/docs/a%20b.md');
  assert.equal(fileHistoryLink({ ...s, last_sent: { commit: 'a', url: null } }, 'a.md'), null);
});

test('nothing is told by colour alone: every summary has words and a tone name', () => {
  for (const source of [
    { ...base, write_state: 'away', away_reason: 'gone' },
    { ...base, writes: { saving: 1 } },
    { ...base, last_sent: { commit: 'a1b2c3d', url: null } },
  ]) {
    const s = summary(source, '', Date.now());
    assert.ok(s.headline.length > 0 && typeof s.tone === 'string');
  }
});
