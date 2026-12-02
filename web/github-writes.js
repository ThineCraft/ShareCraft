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
  return null;
}

/** "The branch requires pull requests, so ShareCraft can only read it." → "the branch now requires pull requests". */
function ruleOf(sentence) {
  const match = /^The branch (.+?), so ShareCraft can only read it\.?$/.exec(sentence.trim());
  return match ? `the branch now ${match[1]}` : sentence.trim().replace(/\.$/, '');
}

/**
 * The read-and-write panel of the library's settings, as words for the page to lay out:
 * `{ mode, checks: [{ text, failed }], failure, classicNote, action, discardQuestion }`. Only an
 * administrator may switch to read and write (`action` null for others while read-only); owners
 * may make it read-only, asked first whether to discard waiting changes. `source.write_check` and
 * `source.check_failed` (the failed check's name and sentence, from a refused switch) fill the
 * checks. Null for an answer that is not a GitHub library's.
 */
export function modePanel(source, isAdmin) {
  if (typeof source?.repository !== 'string') return null;
  const readWrite = source.mode === 'read_write';
  const failed = source.check_failed && typeof source.check_failed === 'object' ? source.check_failed : null;
  const failedAt = failed ? WRITE_CHECK[failed.check] ?? null : null;
  const checks = CHECKS.map((text, i) => ({ text, failed: failedAt === i }));
  const saving = Number(source.writes?.saving);
  const waiting = Number.isFinite(saving) && saving > 0 ? saving : 0;
  return {
    mode: readWrite ? 'Read and write' : 'Read-only',
    checks,
    failure: failed && typeof failed.message === 'string' ? failed.message : null,
    classicNote: source.token_kind === 'classic' ? CLASSIC_NOTE : null,
    action: readWrite ? 'Make read-only' : isAdmin ? 'Make read and write' : null,
    discardQuestion:
      readWrite && waiting > 0
        ? `${count(waiting, 'change is', 'changes are')} still waiting to go to GitHub. Make read-only anyway? They are kept in each file's History.`
        : null,
  };
}

/** A file's note in a read-and-write library: LFS first, then an empty new folder's; else null. */
export function fileNote(item) {
  if (item?.lfs === true) return LFS_NOTE;
  if (item?.kind === 'folder' && item.on_branch === false) return EMPTY_FOLDER_NOTE;
  return null;
}

/** Whether items may be copied out of a GitHub library (always). */
export const COPY_OUT = true;
