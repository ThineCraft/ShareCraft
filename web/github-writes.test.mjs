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
  disconnectRefusal,
  fileHistoryLink,
  doneText,
  fileNote,
  modePanel,
  modeWords,
  refusalText,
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
  assert.equal(modeWords({ ...base, token_kind: 'classic' }, true).classicNote, CLASSIC_NOTE);
  assert.equal(modeWords({ ...base, token_kind: 'fine_grained' }, true).classicNote, null);
});

test('the switch lists the five checks and what failed', () => {
  const words = modeWords(
    { ...base, mode: 'read_only', check_failed: { check: 'write', message: 'The token may read this repository but not write to it. Give it Contents: read and write.' } },
    true,
  );
  assert.equal(words.checks.length, 5);
  assert.deepEqual(words.checks.map((c) => c.failed), [false, false, true, false, false]);
  assert.match(words.failure, /Contents: read and write/);
  assert.equal(words.action, 'Make read and write');
  assert.equal(words.to, 'read_write');
  assert.equal(modeWords({ ...base, mode: 'read_only' }, false).action, null);
});

test('owners are asked before waiting changes are discarded', () => {
  const words = modeWords({ ...base, writes: { saving: 3 } }, false);
  assert.equal(words.action, 'Make read-only');
  assert.equal(words.to, 'read_only');
  assert.match(words.discardQuestion, /^3 changes are still waiting to go to GitHub/);
});

test('a read-and-write library with nothing sent yet says so, not that it is read-only', () => {
  const s = summary({ ...base, state: 'ok' }, '', Date.now());
  assert.match(s.headline, /Nothing sent to GitHub yet/);
  assert.doesNotMatch(`${s.headline} ${s.detail}`, /read-only|read only/i);
  assert.equal(summary({ ...base, state: 'syncing' }, '', Date.now()), null, 'the page says it is updating');
  assert.match(modeWords(base, true).detail, /Nothing has been sent to GitHub yet/);
});

test('refusals use the server sentence, else their own', () => {
  assert.equal(refusalText('github_branch_protected', { message: 'The branch requires pull requests, so ShareCraft can only read it.' }), 'The branch requires pull requests, so ShareCraft can only read it.');
  assert.match(refusalText('sharepoint_unsaved_edits', {}), /live edits/);
  assert.match(refusalText('busy', null), /Try again/);
  assert.match(refusalText('something_new', null), /could not be switched/);
  assert.match(doneText('read_write', { write_check: { lfs_paths: 2 } }), /2 files are stored with Git LFS/);
  assert.match(doneText('read_only', {}), /now read-only/);
});

/** A small document for the panel: elements with children, text, attributes and click listeners. */
function fakeDocument() {
  const make = (tag) => ({
    tag,
    attributes: {},
    children: [],
    listeners: {},
    hidden: false,
    disabled: false,
    className: '',
    textContent: '',
    setAttribute(name, value) {
      this.attributes[name] = String(value);
    },
    removeAttribute(name) {
      delete this.attributes[name];
    },
    append(...nodes) {
      this.children.push(...nodes);
    },
    addEventListener(type, listener) {
      this.listeners[type] = listener;
    },
    focus() {},
  });
  globalThis.document = {
    createElement: make,
    createTextNode: (text) => ({ tag: '#text', textContent: text, children: [] }),
  };
}

function all(node, test) {
  const found = test(node) ? [node] : [];
  for (const child of node.children ?? []) found.push(...all(child, test));
  return found;
}

function text(node) {
  return node.children?.length ? node.children.map(text).join('') : node.textContent ?? '';
}

async function withDocument(run) {
  fakeDocument();
  try {
    await run();
  } finally {
    delete globalThis.document;
  }
}

test('the panel is a node, never [object Object]', () =>
  withDocument(() => {
    const panel = modePanel({ ...base, mode: 'read_only', token_kind: 'classic' }, true, { act: async () => ({ ok: true }) });
    assert.equal(panel.tag, 'section');
    assert.doesNotMatch(text(panel), /\[object Object\]/);
    assert.match(text(panel), /Read-only/);
    assert.equal(all(panel, (n) => n.tag === 'li').length, 5);
    assert.match(text(panel), /classic token/);
    const [button] = all(panel, (n) => n.tag === 'button');
    assert.equal(button.textContent, 'Make read and write');
    assert.equal(modePanel({ kind: 'share' }, true, {}), null);
  }));

test('the panel switches to read and write, and shows a refusal in its own words', () =>
  withDocument(async () => {
    const asked = [];
    const act = async (body) => {
      asked.push(body);
      return { ok: false, error: 'github_branch_protected', data: { message: 'The branch requires pull requests, so ShareCraft can only read it.' } };
    };
    const panel = modePanel({ ...base, mode: 'read_only' }, true, { act });
    const [button] = all(panel, (n) => n.tag === 'button');
    await button.listeners.click();
    assert.deepEqual(asked, [{ mode: 'read_write' }]);
    const [alert] = all(panel, (n) => n.attributes?.role === 'alert');
    assert.equal(alert.hidden, false);
    assert.equal(alert.textContent, 'The branch requires pull requests, so ShareCraft can only read it.');
    assert.equal(button.disabled, false);
  }));

test('the panel switches back to read-only, asking before waiting changes are discarded', () =>
  withDocument(async () => {
    const asked = [];
    const questions = [];
    const act = async (body) => {
      asked.push(body);
      return { ok: true, data: {} };
    };
    // Declined: nothing is sent.
    let panel = modePanel({ ...base, writes: { saving: 2 } }, false, { act, ask: (q) => (questions.push(q), false) });
    await all(panel, (n) => n.tag === 'button')[0].listeners.click();
    assert.deepEqual(asked, []);
    assert.match(questions[0], /^2 changes are still waiting/);
    // Accepted: sent with the discard.
    panel = modePanel({ ...base, writes: { saving: 2 } }, false, { act, ask: () => true });
    await all(panel, (n) => n.tag === 'button')[0].listeners.click();
    assert.deepEqual(asked, [{ mode: 'read_only', discard_waiting: true }]);
  }));

test('changes that arrived meanwhile are asked about again with their count', () =>
  withDocument(async () => {
    const asked = [];
    const questions = [];
    const act = async (body) => {
      asked.push(body);
      return body.discard_waiting ? { ok: true, data: {} } : { ok: false, error: 'source_writes_pending', data: { count: 4 } };
    };
    const panel = modePanel(base, false, { act, ask: (q) => (questions.push(q), true) });
    await all(panel, (n) => n.tag === 'button')[0].listeners.click();
    assert.deepEqual(asked, [{ mode: 'read_only' }, { mode: 'read_only', discard_waiting: true }]);
    assert.match(questions[0], /^4 changes are still waiting/);
  }));

test('a note of the last switch shows in the panel', () =>
  withDocument(() => {
    const panel = modePanel(base, true, { act: async () => ({ ok: true }), note: 'This library is now read and write.' });
    const [status] = all(panel, (n) => n.attributes?.role === 'status');
    assert.equal(status.textContent, 'This library is now read and write.');
  }));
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

test('a refused disconnect says it in GitHub words and offers to discard waiting changes', () => {
  const waiting = disconnectRefusal('source_writes_pending', { message: 'Changes are still waiting to go to GitHub.', count: 3 });
  assert.equal(waiting.text, 'Changes are still waiting to go to GitHub.');
  assert.match(waiting.discard, /^3 changes are still waiting to go to GitHub\. Discard them and disconnect\?/);
  assert.match(disconnectRefusal('source_writes_pending', {}).discard, /^1 change is .* Discard it and disconnect\? It is kept/);
  const open = disconnectRefusal('sharepoint_room_open', {});
  assert.match(open.text, /editing a file of this library live/);
  assert.equal(open.discard, null);
  assert.equal(disconnectRefusal('source_busy', { message: 'An update is running.' }).text, 'An update is running.');
});