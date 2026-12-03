// The words of a read-and-write GitHub library (D187). Owned by the GitHub track.

import { awayWhen } from './sharepoint.js';

/** How the pages name the store. */
export const STORE_NAME = 'GitHub';

/**
 * The first sentence of an away library, by away reason. A library away as protected says the
 * server's own sentence naming the rule (see `summary`).
 */
export const AWAY_WORDS = {
  unreachable: "GitHub can't be reached",
  throttled: 'GitHub asked ShareCraft to slow down',
  sign_in: 'GitHub refused the token',
  forbidden: 'The token may no longer write to this repository',
  gone: 'The repository or branch is gone from GitHub',
};

/** The sentence a file stored with Git LFS shows; the server refuses changes to it. */
export const LFS_NOTE = 'This file is stored with Git LFS, so ShareCraft can only read it.';

/** What a new folder says until a file is in it (Git keeps no empty folders). */
export const EMPTY_FOLDER_NOTE = 'Not in GitHub until it holds a file';

/** The checks made before the switch to read and write (D171), in order. */
export const CHECKS = [
  'A token is stored for this library',
  'The repository is not archived and the branch exists',
  'The token may write to the repository',
  'The branch takes commits made directly on it',
  'Files stored with Git LFS are counted; they stay read-only',
];

/** The note shown for a classic token, which may write to every repository its owner can. */
export const CLASSIC_NOTE =
  'This is a classic token: it may write to every repository its owner can. A fine-grained token limited to this repository is safer.';

const WRITE_CHECK = {
  token: 0,
  repository: 1,
  branch: 1,
  write: 2,
  rules: 3,
};

function count(n, one, many) {
  return `${n.toLocaleString('en-GB')} ${n === 1 ? one : many}`;
}

/** An https address on github.com, else null: a link is never built from anything else. */
export function commitLink(url) {
  if (typeof url !== 'string') return null;
  try {
    const parsed = new URL(url);
    return parsed.protocol === 'https:' ? parsed.href : null;
  } catch {
    return null;
  }
}

/** The address of a file's history on GitHub, or null for a library on another API address. */
export function fileHistoryLink(source, path) {
  if (commitLink(source?.last_sent?.url) === null) return null;
  if (typeof source?.repository !== 'string' || typeof path !== 'string') return null;
  const folder = typeof source.folder === 'string' ? source.folder.replace(/^\/+|\/+$/g, '') : '';
  const full = [folder, path].filter(Boolean).join('/');
  const encoded = full.split('/').map(encodeURIComponent).join('/');
  return `https://github.com/${source.repository}/commits/${encodeURIComponent(source.branch ?? 'main')}/${encoded}`;
}

/**
 * The library's summary, `{ headline, detail, tone, link }`: away first (a protected library in
 * the server's words: "GitHub is not taking changes since Tue 14:02: the branch now requires pull
 * requests. 12 changes waiting. Editing carries on."); else the changes waiting; else the last
 * change sent, with its commit. Tone is said in words, never by colour alone. Null for a library
 * that is not read and write (the page keeps today's summary).
 */
export function summary(source, age, now) {
  if (source?.mode !== 'read_write') return null;
  const saving = Number(source.writes?.saving);
  const waiting = Number.isFinite(saving) && saving > 0 ? saving : 0;
  if (source.write_state === 'away') {
    const when = awayWhen(source.away_since, now);
    const waitingText = waiting > 0 ? ` ${count(waiting, 'change', 'changes')} waiting.` : '';
    let why;
    if (source.away_reason === 'protected') {
      const rule = typeof source.write_error === 'string' ? ruleOf(source.write_error) : '';
      why = `GitHub is not taking changes${when ? ` since ${when}` : ''}${rule ? `: ${rule}` : ''}.`;
    } else {
      const words = AWAY_WORDS[source.away_reason] ?? AWAY_WORDS.unreachable;
      why = `${words}${when ? ` since ${when}` : ''}.`;
    }
    return {
      headline: `${why}${waitingText} Editing carries on.`,
      detail: 'Files shown are as edited here; GitHub gets them when it takes changes again.',
      tone: 'attention',
      link: null,
    };
  }
  if (waiting > 0) {
    return {
      headline: `${count(waiting, 'change', 'changes')} waiting to go to GitHub`,
      detail: 'Changes go to GitHub as one commit per person after a short pause.',
      tone: 'busy',
      link: null,
    };
  }
  const last = source.last_sent;
  if (last && typeof last.commit === 'string') {
    return {
      headline: `Last change sent${age ? ` ${age}` : ''}, ${last.commit}`,
      detail: `Kept in step with github.com/${source.repository} (branch ${source.branch}).`,
      tone: 'ok',
      link: commitLink(last.url),
    };
  }
  // A library being read or in trouble keeps the page's own words for that.
  if (source.state !== undefined && source.state !== 'ok') return null;
  return {
    headline: 'Read and write. Nothing sent to GitHub yet',
    detail: `What people change here goes to github.com/${source.repository} (branch ${source.branch}) as one commit per person after a short pause.`,
    tone: 'ok',
    link: null,
  };
}

/** "The branch requires pull requests, so ShareCraft can only read it." → "the branch now requires pull requests". */
function ruleOf(sentence) {
  const match = /^The branch (.+?), so ShareCraft can only read it\.?$/.exec(sentence.trim());
  return match ? `the branch now ${match[1]}` : sentence.trim().replace(/\.$/, '');
}

/** The question asked before waiting changes are discarded by the switch back to read-only. */
export function discardQuestion(waiting) {
  return `${count(waiting, 'change is', 'changes are')} still waiting to go to GitHub. Make read-only anyway? They are kept in each file's History.`;
}

/**
 * The words of the read-and-write panel of the library's settings: `{ mode, detail, checks:
 * [{ text, failed }], failure, classicNote, action, to, discardQuestion }`. Only an administrator
 * may switch to read and write (`action` null for others while read-only); owners may make it
 * read-only, asked first whether to discard waiting changes. `source.check_failed` (the failed
 * check's name and sentence, from a refused switch) marks the checks. Null for an answer that is
 * not a GitHub library's.
 */
export function modeWords(source, isAdmin) {
  if (typeof source?.repository !== 'string') return null;
  const readWrite = source.mode === 'read_write';
  const failed = source.check_failed && typeof source.check_failed === 'object' ? source.check_failed : null;
  const failedAt = failed ? WRITE_CHECK[failed.check] ?? null : null;
  const checks = readWrite ? [] : CHECKS.map((text, i) => ({ text, failed: failedAt === i }));
  const saving = Number(source.writes?.saving);
  const waiting = Number.isFinite(saving) && saving > 0 ? saving : 0;
  const sent = source.last_sent && typeof source.last_sent.commit === 'string';
  return {
    mode: readWrite ? 'Read and write' : 'Read-only',
    detail: readWrite
      ? sent
        ? `What people change here goes to the ${source.branch} branch as one commit per person.`
        : `Nothing has been sent to GitHub yet. What people change here goes to the ${source.branch} branch as one commit per person after a short pause.`
      : 'Files show what the branch has and cannot be changed in ShareCraft. Before it becomes read and write, ShareCraft checks:',
    checks,
    failure: failed && typeof failed.message === 'string' ? failed.message : null,
    classicNote: source.token_kind === 'classic' ? CLASSIC_NOTE : null,
    action: readWrite ? 'Make read-only' : isAdmin ? 'Make read and write' : null,
    to: readWrite ? 'read_only' : 'read_write',
    discardQuestion: readWrite && waiting > 0 ? discardQuestion(waiting) : null,
  };
}

const REFUSALS = {
  read_write_admin_only: 'Only an administrator can make this library read and write.',
  sharepoint_room_open: 'Someone is editing a file of this library live. Try again when they have finished.',
  sharepoint_unsaved_edits: 'A file of this library has live edits not saved yet. Open it so they are saved, then try again.',
  busy: 'ShareCraft is sending changes to GitHub. Try again in a moment.',
};

/** The sentence a refused switch shows: the server's own where it gives one. */
export function refusalText(error, data) {
  if (typeof data?.message === 'string' && data.message.trim() !== '') return data.message;
  return REFUSALS[error] ?? 'The library could not be switched. Try again.';
}

/**
 * What a refused disconnect of a GitHub library shows: `{ text, discard }`. `text` is the
 * server's own sentence where it gives one (else GitHub's words for the code); `discard` is, when
 * changes still wait to go to GitHub, the question offering to discard them (made read-only
 * first, kept in each file's History) and disconnect, and null otherwise.
 */
export function disconnectRefusal(error, data) {
  const text = refusalText(error, data);
  if (error !== 'source_writes_pending') return { text, discard: null };
  const waiting = Number(data?.count);
  const n = Number.isFinite(waiting) && waiting > 0 ? waiting : 1;
  return {
    text,
    discard: `${count(n, 'change is', 'changes are')} still waiting to go to GitHub. Discard ${n === 1 ? 'it' : 'them'} and disconnect? ${n === 1 ? 'It is' : 'They are'} kept in each file's History.`,
  };
}

/** The sentence shown once a switch is done. */
export function doneText(to, data) {
  if (to === 'read_only') return 'This library is now read-only. Its files show what the branch has.';
  const lfs = Number(data?.write_check?.lfs_paths);
  const note = Number.isFinite(lfs) && lfs > 0 ? ` ${count(lfs, 'file is', 'files are')} stored with Git LFS and stay read-only.` : '';
  return `This library is now read and write.${note}`;
}

function element(tag, text, className) {
  const node = document.createElement(tag);
  if (text !== undefined && text !== null) node.textContent = text;
  if (className) node.className = className;
  return node;
}

/**
 * The read-and-write panel of the library's settings, as a node (see `modeWords`), or null for
 * an answer that is not a GitHub library's. `act(body)` PATCHes the library's source with
 * `body` and answers the api result (the page shows the new answer when it succeeds); `ask(text)`
 * answers whether the person goes ahead; `note` is a sentence to show at once (what the last
 * switch did). A refusal is shown in the panel, and the waiting changes are asked about again
 * when the server counts them.
 */
export function modePanel(source, isAdmin, { act, ask = (text) => globalThis.confirm(text), note = null } = {}) {
  const words = modeWords(source, isAdmin);
  if (words === null) return null;
  const panel = element('section', null, 'queue-mode');
  panel.setAttribute('aria-label', 'Read and write');
  const mode = element('p');
  mode.append(element('strong', words.mode), document.createTextNode(` — ${words.detail}`));
  panel.append(mode);
  if (words.checks.length > 0) {
    const list = element('ol', null, 'queue-mode-checks');
    for (const check of words.checks) {
      const item = element('li', check.failed ? `${check.text} — failed` : check.text);
      if (check.failed) item.className = 'failed';
      list.append(item);
    }
    panel.append(list);
  }
  if (words.failure) panel.append(element('p', words.failure, 'error'));
  if (words.classicNote) panel.append(element('p', words.classicNote, 'note'));
  const status = element('p', note, 'status');
  status.setAttribute('role', 'status');
  const error = element('p', null, 'error');
  error.setAttribute('role', 'alert');
  error.hidden = true;
  if (words.action && typeof act === 'function') {
    const button = element('button', words.action);
    button.type = 'button';
    button.addEventListener('click', async () => {
      error.hidden = true;
      error.textContent = '';
      let body = { mode: words.to };
      if (words.discardQuestion) {
        if (!ask(words.discardQuestion)) return;
        body = { mode: words.to, discard_waiting: true };
      }
      button.disabled = true;
      button.setAttribute('aria-busy', 'true');
      let result = await act(body);
      if (!result.ok && result.error === 'source_writes_pending' && !body.discard_waiting) {
        const waiting = Number(result.data?.count);
        if (ask(discardQuestion(Number.isFinite(waiting) && waiting > 0 ? waiting : 1))) {
          result = await act({ mode: words.to, discard_waiting: true });
        } else {
          result = { ok: true, cancelled: true };
        }
      }
      button.disabled = false;
      button.removeAttribute('aria-busy');
      if (!result.ok) {
        error.textContent = refusalText(result.error, result.data);
        error.hidden = false;
        button.focus?.();
      }
    });
    panel.append(button);
  }
  panel.append(status, error);
  return panel;
}

/** A file's note in a read-and-write library: LFS first, then an empty new folder's; else null. */
export function fileNote(item) {
  if (item?.lfs === true) return LFS_NOTE;
  if (item?.kind === 'folder' && item.on_branch === false) return EMPTY_FOLDER_NOTE;
  return null;
}

/** Whether items may be copied out of a GitHub library (always). */
export const COPY_OUT = true;
