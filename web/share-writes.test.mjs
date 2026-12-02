import test from 'node:test';
import assert from 'node:assert/strict';
import {
  AWAY_WORDS,
  CHECKING_TEXT,
  COPY_OUT,
  HOLDING_FOLDER_TEXT,
  OUT_OF_ROOM_TEXT,
  STORE_NAME,
  STORED_TEXT,
  binHoldingText,
  holdingText,
  modeLines,
  modePanel,
  shareConnectBody,
  shareIntro,
  shareModeNote,
  summary,
  switchErrorText,
  waitingText,
} from './share-writes.js';
import { awayText, fileWaitingText, queueTexts } from './write-queue.js';
import { restoreVerdict, sourceCopyable } from './source-panel.js';

const NOW = new Date(2026, 11, 2, 15, 0).getTime();
// A Tuesday afternoon, an hour before NOW.
const TUESDAY = new Date(2026, 11, 1, 14, 2).toISOString();

const share = (more = {}) => ({
  kind: 'share',
  mode: 'read_write',
  state: 'ok',
  write_state: 'ok',
  away_reason: null,
  away_since: null,
  writes: { saving: 0, failed: 0 },
  holding: { files: 10, files_held: 10, bytes: 2048, bytes_held: 2048, version_bytes: 0, ready: true, out_of_room: false },
  mode_settling: false,
  mode_reason: null,
  ...more,
});

// ---- the sentences of the plan's global constraints, verbatim ----

test('the away sentence: "The file share can\'t be reached since Tue 14:02. 37 changes waiting. Editing carries on."', () => {
  const source = share({ write_state: 'away', away_reason: 'unreachable', away_since: TUESDAY, writes: { saving: 37, failed: 0 } });
  assert.equal(awayText(source, AWAY_WORDS, STORE_NAME, NOW), "The file share can't be reached since Tue 14:02. 37 changes waiting. Editing carries on.");
});

test('the waiting sentence: "3 changes waiting to go to the share"', () => {
  assert.equal(waitingText({ saving: 3 }), '3 changes waiting to go to the share');
  assert.equal(waitingText({ saving: 1 }), '1 change waiting to go to the share');
  assert.equal(waitingText({ saving: 0 }), '');
});

test('the stored sentence: "Stored on a file share. Changes you make here are saved to the share."', () => {
  assert.equal(STORED_TEXT, 'Stored on a file share. Changes you make here are saved to the share.');
  assert.equal(summary(share(), '', NOW).headline, STORED_TEXT);
});

// The plan's "Waiting to go to the share" meets its STORE_NAME 'the file share' in the shared
// helper, which puts the store's name after "go to" (ruling: the store's name wins).
test('the file\'s waiting sentence: "Waiting to go to the file share"', () => {
  assert.equal(fileWaitingText({ waiting: true }, STORE_NAME), 'Waiting to go to the file share');
});

test('the holding sentence: "Holding files on this server: 1,204 of 3,310"', () => {
  assert.equal(holdingText({ files: 3310, files_held: 1204, ready: false }), 'Holding files on this server: 1,204 of 3,310');
  assert.equal(holdingText({ files: 3310, files_held: 3310, ready: true }), '');
});

test('the out-of-room sentence: "This server has run out of room to hold this library"', () => {
  assert.equal(OUT_OF_ROOM_TEXT, 'This server has run out of room to hold this library');
  const told = summary(share({ holding: { files: 3, files_held: 1, bytes: 9, bytes_held: 3, ready: false, out_of_room: true } }), '', NOW);
  assert.ok(told.detail.includes(OUT_OF_ROOM_TEXT));
  assert.ok(told.detail.includes('Holding files on this server: 1 of 3'));
});

test('the checking sentence: "Checking whether ShareCraft can write here…"', () => {
  assert.equal(CHECKING_TEXT, 'Checking whether ShareCraft can write here…');
  assert.deepEqual(modeLines(share({ mode: 'read_only', mode_settling: true }), true).lines.slice(0, 1), [CHECKING_TEXT]);
});

test('the bin\'s sentence: "In the holding folder on the share"', () => {
  assert.equal(HOLDING_FOLDER_TEXT, 'In the holding folder on the share');
  assert.equal(binHoldingText(share()), HOLDING_FOLDER_TEXT);
  assert.equal(binHoldingText(share({ mode: 'read_only' })), '');
  assert.equal(binHoldingText({ kind: 'sharepoint', mode: 'read_write' }), '');
  assert.equal(binHoldingText(null), '');
});

test('the full sentence: "The file share is full."', () => {
  const source = share({ write_state: 'away', away_reason: 'full', away_since: TUESDAY });
  assert.ok(awayText(source, AWAY_WORDS, STORE_NAME, NOW).startsWith('The file share is full since Tue 14:02.'));
});

test('the read-only reasons: the write check\'s and the disk check\'s sentences', () => {
  const account = "The server's account (SHARE\\svc) may read this folder but not change it. Give that account permission to modify the folder, or keep the library read-only.";
  assert.equal(switchErrorText('share_not_writable', { error: 'share_not_writable', message: account }), account);
  assert.equal(
    switchErrorText('not_enough_disk', { error: 'not_enough_disk', needed: 2048, free: 1024 }),
    'This server needs 2.0 KB of free disk to hold this library and has 1.0 KB. Free some room, then try again.',
  );
  const kept = 'Connected read-only: the server\'s account may read this folder but not change it.';
  assert.ok(modeLines(share({ mode: 'read_only', mode_reason: kept }), false).lines.includes(kept));
});

// ---- the module's behaviour ----

test('every away reason has its words', () => {
  assert.deepEqual(Object.keys(AWAY_WORDS).sort(), ['forbidden', 'full', 'gone', 'sign_in', 'unreachable']);
  assert.equal(STORE_NAME, 'the file share');
  assert.equal(queueTexts('share').storeName, 'the file share');
});

test('the summary leads with away', () => {
  const source = share({ write_state: 'away', away_reason: 'forbidden', away_since: TUESDAY, writes: { saving: 3, failed: 0 } });
  const told = summary(source, '2 minutes ago', NOW);
  assert.equal(told.tone, 'attention');
  assert.ok(told.headline.startsWith("The server's account may no longer change this folder since Tue 14:02."));
  assert.ok(told.headline.includes('3 changes waiting.'));
});

test('the summary says what waits, else where changes go', () => {
  assert.equal(summary(share({ writes: { saving: 3, failed: 0 } }), '', NOW).headline, '3 changes waiting to go to the share');
  const plain = summary(share(), '2 minutes ago', NOW);
  assert.equal(plain.headline, STORED_TEXT);
  assert.equal(plain.detail, 'Checked 2 minutes ago.');
  assert.equal(plain.tone, 'ok');
});

test('a read-only library keeps source-panel\'s summary', () => {
  assert.equal(summary(share({ mode: 'read_only' }), '', NOW), null);
  assert.equal(summary(null, '', NOW), null);
});

test('a read-only library shows why', () => {
  const reason = 'This server needs 2.0 GB of free disk to hold this library and has 1.0 GB. Free some room, then try again.';
  const shown = modeLines(share({ mode: 'read_only', mode_reason: reason }), true);
  assert.equal(shown.lines[0], 'Read only. Files open from the share but cannot be changed in ShareCraft.');
  assert.equal(shown.lines[1], reason);
});

test('owners see Make read-only, administrators Allow changes', () => {
  assert.deepEqual(modeLines(share(), false).choice, { label: 'Make read-only', to: 'read_only' });
  assert.deepEqual(modeLines(share(), true).choice, { label: 'Make read-only', to: 'read_only' });
  assert.deepEqual(modeLines(share({ mode: 'read_only' }), true).choice, { label: 'Allow changes', to: 'read_write' });
  assert.equal(modeLines(share({ mode: 'read_only' }), false).choice, null);
  assert.equal(modeLines({ kind: 'sharepoint', mode: 'read_only' }, true), null);
});

test('a read-and-write library shows the disk held', () => {
  const lines = modeLines(share(), false).lines;
  assert.equal(lines[0], 'Read and write. What people change here is saved to the share.');
  assert.ok(lines.includes('Disk held on this server: 2.0 KB of 2.0 KB.'));
});

test('nothing is told by colour alone: every attention tone has a headline', () => {
  const sources = [
    ...Object.keys(AWAY_WORDS).map((reason) => share({ write_state: 'away', away_reason: reason, away_since: TUESDAY })),
    share({ write_state: 'away', away_reason: 'something_new', away_since: TUESDAY }),
    share({ holding: { files: 3, files_held: 1, bytes: 9, bytes_held: 3, ready: false, out_of_room: true } }),
  ];
  for (const source of sources) {
    const told = summary(source, '', NOW);
    assert.equal(told.tone, 'attention', source.away_reason);
    assert.ok(typeof told.headline === 'string' && told.headline.trim() !== '', source.away_reason);
  }
});

test('items may be copied out of a file-share library, read-only or not', () => {
  assert.equal(COPY_OUT, true);
  assert.equal(sourceCopyable('connected', share({ mode: 'read_only' })), true);
  assert.equal(restoreVerdict('connected', share()).ok, true);
});

test('the panel draws its lines and the switch as text', () => {
  const made = [];
  globalThis.document = {
    createElement(tag) {
      const element = {
        tag,
        attributes: {},
        children: [],
        listeners: {},
        setAttribute(name, value) {
          this.attributes[name] = value;
        },
        append(...nodes) {
          this.children.push(...nodes);
        },
        addEventListener(type, listener) {
          this.listeners[type] = listener;
        },
      };
      made.push(element);
      return element;
    },
  };
  try {
    const panel = modePanel(share({ mode: 'read_only', mode_reason: 'Why.' }), true);
    const texts = panel.children.filter((child) => child.tag === 'p').flatMap((p) => p.children);
    assert.ok(texts.includes('Why.'));
    const button = made.find((element) => element.tag === 'button');
    assert.deepEqual(button.children, ['Allow changes']);
    assert.equal(typeof button.listeners.click, 'function');
    assert.equal(modePanel({ kind: 'sharepoint' }, true), null);
  } finally {
    delete globalThis.document;
  }
});

test('a new share library is read and write unless Read only is chosen (O1)', () => {
  const asked = { name: 'Shared', path: '\\\\server\\share', kind: 'document' };
  assert.deepEqual(shareConnectBody({ ...asked, mode: 'read_write', isAdmin: true }), asked);
  assert.equal('mode' in shareConnectBody({ ...asked, mode: undefined, isAdmin: true }), false);
  assert.equal(shareConnectBody({ ...asked, mode: 'read_only', isAdmin: true }).mode, 'read_only');
  // Anyone else connects read-only, as the server decides.
  assert.equal(shareConnectBody({ ...asked, mode: 'read_write', isAdmin: false }).mode, 'read_only');
  assert.match(shareModeNote('read_write', true), /saves what people change here to the share/);
  assert.match(shareModeNote('read_only', true), /only reads/);
  assert.match(shareModeNote('read_write', false), /only reads/);
});

test('a refused switch says why in words (O4)', () => {
  for (const code of ['source_writes_pending', 'sharepoint_room_open', 'sharepoint_unsaved_edits', 'read_write_admin_only']) {
    const text = switchErrorText(code, {});
    assert.notEqual(text, 'Something went wrong. Try again.', code);
    assert.ok(text.trim().length > 20, code);
  }
  assert.match(switchErrorText('source_writes_pending', {}), /share/);
  assert.match(switchErrorText('read_write_admin_only', {}), /administrator/);
});

test('the settings intro follows the mode', () => {
  assert.match(shareIntro(share()), /saved to the share/);
  assert.match(shareIntro(share({ mode: 'read_only' })), /cannot be changed/);
  assert.doesNotMatch(shareIntro(share()), /In this release/);
});

test('a switch made in the panel is handed to the page', async () => {
  const element = (tag) => ({
    tag,
    attributes: {},
    children: [],
    listeners: {},
    setAttribute(name, value) {
      this.attributes[name] = value;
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
    replaceWith() {},
    querySelector() {
      return null;
    },
    focus() {},
  });
  const made = [];
  globalThis.document = {
    createElement(tag) {
      const e = element(tag);
      made.push(e);
      return e;
    },
  };
  const answer = share({ mode: 'read_only' });
  const savedFetch = globalThis.fetch;
  const savedLocation = globalThis.location;
  globalThis.fetch = async () =>
    new Response(JSON.stringify(answer), { status: 200, headers: { 'content-type': 'application/json' } });
  globalThis.location = { search: '?id=0b5e3c1e-8a7d-4e2b-9f3a-1c2d3e4f5a6b' };
  try {
    const told = [];
    modePanel(share(), false, (changed) => told.push(changed));
    const button = made.find((e) => e.tag === 'button');
    await button.listeners.click();
    assert.deepEqual(told, [answer]);
  } finally {
    delete globalThis.document;
    globalThis.fetch = savedFetch;
    if (savedLocation === undefined) delete globalThis.location;
    else globalThis.location = savedLocation;
  }
});