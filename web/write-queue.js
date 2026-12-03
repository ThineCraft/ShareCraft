// What the pages share for every library whose changes wait in a queue before they reach the
// store: SharePoint, a file share and GitHub (plans/2026-12-02-writeback-shared.html). Each
// store's own words live in its module: sharepoint.js, share-writes.js, github-writes.js.

import * as share from './share-writes.js';
import * as github from './github-writes.js';
import { awayWhen, sharePointFileNote, sharePointSummary } from './sharepoint.js';

/**
 * The queue kind of a source answer: 'sharepoint', 'share' or 'github' (a GitHub answer carries a
 * repository and no kind); null for S3, no source, or an answer that is not one.
 */
export function queuedKind(source) {
  if (source === null || typeof source !== 'object') return null;
  if (source.kind === 'sharepoint' || source.kind === 'share') return source.kind;
  if (source.kind === undefined && typeof source.repository === 'string') return 'github';
  return null;
}

/** Whether a queued library takes changes from this page: read and write (away included). */
export function queuedWritable(source) {
  return queuedKind(source) !== null && source.mode === 'read_write';
}

/**
 * What a read-and-write library says while its store does not take its changes: why (`words`, by
 * away reason; `storeName`'s "can't be reached" when the reason has none) and since when, how many
 * changes wait, and that editing carries on. A reason the words do not know with the server's own
 * sentence (`write_error`) says that sentence. Empty when the library is not away.
 */
export function awayText(source, words, storeName, now = Date.now()) {
  if (source?.mode !== 'read_write' || source.write_state !== 'away') return '';
  const count = Number(source.writes?.saving);
  const waiting = Number.isFinite(count) && count > 0 ? `${count.toLocaleString('en-GB')} ${count === 1 ? 'change' : 'changes'} waiting.` : '';
  const strict = typeof source.write_error === 'string' ? source.write_error.trim() : '';
  const known = words !== null && typeof words === 'object' && Object.hasOwn(words, source.away_reason);
  if (!known && strict !== '') return [strict, waiting].filter(Boolean).join(' ');
  const fallback = words?.unreachable ?? `${capitalised(storeName)} can't be reached`;
  const why = known ? words[source.away_reason] : fallback;
  const when = awayWhen(source.away_since, now);
  return [`${why}${when ? ` since ${when}` : ''}.`, waiting, 'Editing carries on.'].filter(Boolean).join(' ');
}

function capitalised(text) {
  const s = String(text ?? '');
  return s.charAt(0).toUpperCase() + s.slice(1);
}

/**
 * What a file with a change queued for its store says: "Waiting to go to {storeName}", with the
 * store's reason when it gave one. Empty when nothing waits, or when the change failed (the failed
 * banner says that).
 */
export function fileWaitingText(external, storeName) {
  if (external?.waiting !== true) return '';
  if (typeof external.failed === 'string' && external.failed.trim() !== '') return '';
  const why = typeof external.waiting_reason === 'string' ? external.waiting_reason.trim() : '';
  return why ? `Waiting to go to ${storeName}. ${why}` : `Waiting to go to ${storeName}`;
}

const SHAREPOINT_AWAY_WORDS = {
  unreachable: "SharePoint can't be reached",
  throttled: 'SharePoint asked ShareCraft to slow down',
  sign_in: "Microsoft 365 stopped accepting ShareCraft's sign-in",
  forbidden: "ShareCraft's app lost its write access to this site",
};

/** SharePoint's away words (sharepoint.js's awayText uses them). */
export function sharePointAwayWords() {
  return SHAREPOINT_AWAY_WORDS;
}

/**
 * The texts of a queue kind: `{ storeName, awayWords, summary(source, age, now), fileNote(external),
 * modePanel(source, isAdmin, extra), modeDone(to, data), copyOut }`. `modePanel`'s `extra` is the
 * kind's own: a file share takes `onChanged(answer)`, GitHub `{ act, ask, note }`. `summary` and
 * `modePanel` answer null where the page keeps
 * what it shows today. Null for a kind that does not queue.
 */
export function queueTexts(kind) {
  if (kind === 'sharepoint') {
    return {
      storeName: 'SharePoint',
      awayWords: SHAREPOINT_AWAY_WORDS,
      summary: (source, age, now) => sharePointSummary(source, age, now),
      fileNote: (external) => sharePointFileNote(external),
      modePanel: () => null,
      copyOut: true,
    };
  }
  const module = kind === 'share' ? share : kind === 'github' ? github : null;
  if (module === null) return null;
  return {
    storeName: module.STORE_NAME,
    awayWords: module.AWAY_WORDS,
    summary: (source, age, now) => module.summary(source, age, now),
    fileNote: (external) => (typeof module.fileNote === 'function' ? module.fileNote(external) : null),
    modePanel: (source, isAdmin, extra) => module.modePanel(source, isAdmin, extra),
    modeDone: (to, data) => (typeof module.doneText === 'function' ? module.doneText(to, data) : null),
    disconnectRefusal: (error, data) =>
      typeof module.disconnectRefusal === 'function' ? module.disconnectRefusal(error, data) : null,
    copyOut: module.COPY_OUT,
  };
}
