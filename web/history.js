// A SharePoint file's History (design section 9): SharePoint's versions, the versions ShareCraft
// holds and the change still waiting, newest first, as `GET /api/docs/{id}/history` answers them.
// Each version opens read-only (WordCraft and GridCraft on the file page, other types in their
// normal preview, the rest as a download) and, for people who may edit the file, can be restored:
// its bytes are queued as a new save. No comparison.
//
// `historyRows`, `versionBar`, `openTarget` and `versionId` are pure and tested
// (history.test.mjs); the panel needs a page.

import { api, h, messageFor, previewKindOf, regionalSettings, seg } from './common.js';
import { dragToClose, phoneShellNow } from './sheet.js';

/** The editors that open a version read-only on the file page. */
const VERSION_EDITORS = new Set(['wordcraft', 'gridcraft']);

const WAITING = 'Waiting to go to SharePoint';
const COVERED = 'Covered by a ShareCraft change';
const NOT_HELD = 'Not held here (opens when SharePoint is back)';

/** The calendar day of `ms` in `timeZone`, as a number to compare. */
function dayKey(ms, timeZone) {
  const options = { year: 'numeric', month: '2-digit', day: '2-digit' };
  try {
    return new Intl.DateTimeFormat('en-GB', { ...options, timeZone }).format(new Date(ms));
  } catch {
    return new Intl.DateTimeFormat('en-GB', options).format(new Date(ms));
  }
}

function formatted(ms, options, { language, timeZone } = {}) {
  try {
    return new Intl.DateTimeFormat(language ?? 'en-GB', { ...options, timeZone }).format(new Date(ms));
  } catch {
    return new Intl.DateTimeFormat('en-GB', options).format(new Date(ms));
  }
}

/**
 * When `at` was, short as the mock-up writes it: "Today 14:02", "28 Nov 16:40", with the year
 * when it is not this year's ("4 Mar 2025 08:00"). '' when there is no time.
 */
function whenText(at, now, regional) {
  const ms = at ? new Date(at).getTime() : Number.NaN;
  if (Number.isNaN(ms)) return '';
  const time = formatted(ms, { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' }, regional);
  if (dayKey(ms, regional.timeZone) === dayKey(now, regional.timeZone)) return `Today ${time}`;
  const sameYear = formatted(ms, { year: 'numeric' }, regional) === formatted(now, { year: 'numeric' }, regional);
  const date = formatted(ms, sameYear ? { day: 'numeric', month: 'short' } : { day: 'numeric', month: 'short', year: 'numeric' }, regional);
  return `${date} ${time}`;
}

const text = (value) => (typeof value === 'string' ? value.trim() : '');

/**
 * The versions of a History answer as the list shows them, newest first (the server's order):
 * `{ revision, label, when, who, note, held, current, canOpen, canRestore }`. `who` is the person
 * and where the change was made ("Alex (ShareCraft)", "Sam (SharePoint)"); `note` says what
 * matters about the version (waiting, not held while SharePoint is away, covered), '' otherwise.
 * A version not held opens only while SharePoint can be reached.
 */
export function historyRows(answer, { now = Date.now(), regional = regionalSettings() } = {}) {
  const versions = Array.isArray(answer?.versions) ? answer.versions : [];
  const online = answer?.online === true;
  return versions
    .filter((version) => version && typeof version === 'object')
    .map((version) => {
      const revision = typeof version.revision === 'string' && /^[0-9a-f]{40}$/.test(version.revision) ? version.revision : null;
      const held = version.held === true;
      const waiting = version.kind === 'waiting';
      const opens = revision !== null && (held || online);
      let note = '';
      if (waiting) note = WAITING;
      else if (!opens && revision !== null) note = NOT_HELD;
      else if (version.covered === true) note = COVERED;
      const where = version.where === 'sharecraft' ? 'ShareCraft' : 'SharePoint';
      return {
        revision,
        label: text(version.label),
        when: whenText(version.at, now, regional),
        who: `${text(version.by) || 'Someone'} (${where})`,
        note,
        held,
        current: version.current === true,
        canOpen: opens,
        canRestore: revision !== null && opens && version.can_restore === true,
      };
    });
}

/**
 * The bar over a version opened read-only: "Version 3.0, 28 Nov 16:40. Read-only." (a time of
 * today is "today 09:15"); the change still waiting says so.
 */
export function versionBar(version, { now = Date.now(), regional = regionalSettings() } = {}) {
  if (!version || typeof version !== 'object') return 'An earlier version. Read-only.';
  const when = whenText(version.at, now, regional).replace(/^Today /, 'today ');
  const label = text(version.label);
  let what;
  if (version.kind === 'waiting') what = 'The change waiting to go to SharePoint';
  else if (label) what = `Version ${label}`;
  else what = when ? 'Version from' : 'An earlier version';
  if (!when) return `${what}. Read-only.`;
  return `${what}${what === 'Version from' ? ' ' : ', '}${when}. Read-only.`;
}

/**
 * Where Open takes a version of `doc` (`{ id, name, editor }`): WordCraft and GridCraft files,
 * and files with a preview, open read-only on the file page; anything else downloads.
 */
export function openTarget(doc, revision) {
  const id = seg(doc?.id ?? '');
  const version = encodeURIComponent(revision);
  if (VERSION_EDITORS.has(doc?.editor) || (doc?.editor === 'other' && previewKindOf(doc?.name))) {
    return { href: `/file.html?doc=${id}&version=${version}`, download: false };
  }
  return { href: `/api/docs/${id}/content?revision=${version}`, download: true };
}

/** The version a file page's address names (`?version=`), or '' when it names none. */
export function versionId(search) {
  const value = (new URLSearchParams(search).get('version') ?? '').toLowerCase();
  return /^[0-9a-f]{40}$/.test(value) ? value : '';
}

/**
 * Whether the History panel offers Restore itself. A page in the file's room, a live room
 * (`live`) or a file session (`session`), never does: the server refuses a restore while the
 * room is open, so such a page sends people to the version's own page, and leaving it closes
 * the room.
 */
export function restoresHere({ live = false, session = false } = {}) {
  return live !== true && session !== true;
}

// ---- on the page ----

/** Asks the server to restore `revision` of `docId`: `{ ok, text }`. */
export async function restoreVersion(docId, revision) {
  const result = await api('POST', `/docs/${seg(docId)}/history/restore`, { revision });
  if (result.ok) return { ok: true, text: 'Restored. It goes to SharePoint as a new version.' };
  return { ok: false, text: result.data?.message || messageFor(result.error) };
}

/**
 * The History panel: one `<dialog>` for the page, a sheet at the right on wide screens and a
 * bottom sheet on phones. `open({ doc, opener, onRestored, restoreHere })` loads and shows the
 * History of `doc` (`{ id, name, editor }`); focus goes back to `opener` when it closes. With
 * `restoreHere` false (a page in the file's room; see `restoresHere`) versions are restored from their own page.
 */
export function createHistoryPanel() {
  const title = h('h2', { id: 'history-title' }, 'History');
  const subtitle = h('p', { class: 'meta activity-subtitle', id: 'history-subtitle' });
  const close = h('button', { type: 'button', class: 'ghost sheet-close' }, 'Close');
  const status = h('p', { class: 'meta activity-status', role: 'status', 'aria-live': 'polite' });
  const list = h('ul', { class: 'list history-list' });
  const dialog = h(
    'dialog',
    { class: 'activity-panel history-panel', 'aria-labelledby': 'history-title', 'aria-describedby': 'history-subtitle' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'activity-head' }, h('div', { class: 'activity-titles' }, title, subtitle), close),
    status,
    list,
  );
  document.body.append(dialog);

  let opener = null;
  let stopDrag = null;
  let request = 0;
  let shown = null; // { doc, onRestored }

  close.addEventListener('click', () => dialog.close());
  dialog.addEventListener('click', (event) => {
    if (event.target === dialog) dialog.close();
  });
  dialog.addEventListener('close', () => {
    request += 1;
    stopDrag?.();
    stopDrag = null;
    if (opener?.isConnected) opener.focus();
    opener = null;
  });

  function rowNode(row) {
    const facts = [row.when, row.who, row.label].filter(Boolean).join(' · ');
    const parts = [h('span', { class: 'grow' }, h('span', {}, facts), row.note ? h('small', { class: 'history-note' }, ` ${row.note}`) : null)];
    const actions = h('span', { class: 'actions' });
    if (row.canOpen) {
      const target = openTarget(shown.doc, row.revision);
      const label = row.label ? `Open version ${row.label}` : `Open the version of ${row.when}`;
      actions.append(
        h('a', { class: 'button plain', href: target.href, ...(target.download ? { download: '' } : {}), 'aria-label': label }, 'Open'),
      );
    }
    if (row.canRestore && shown.restoreHere) {
      const button = h('button', { type: 'button', class: 'plain', 'aria-label': row.label ? `Restore version ${row.label}` : `Restore the version of ${row.when}` }, 'Restore');
      button.addEventListener('click', () => restore(row, button));
      actions.append(button);
    }
    if (actions.childElementCount) parts.push(actions);
    return h('li', {}, ...parts);
  }

  async function restore(row, button) {
    if (!shown) return;
    button.disabled = true;
    const answer = await restoreVersion(shown.doc.id, row.revision);
    status.textContent = answer.text;
    if (!answer.ok) {
      button.disabled = false;
      button.focus();
      return;
    }
    shown.onRestored?.();
    await load();
  }

  async function load() {
    const asked = (request += 1);
    list.setAttribute('aria-busy', 'true');
    const result = await api('GET', `/docs/${seg(shown.doc.id)}/history`);
    if (asked !== request || !dialog.open) return;
    list.removeAttribute('aria-busy');
    if (!result.ok) {
      list.replaceChildren(h('li', { class: 'msg', role: 'alert' }, result.data?.message || messageFor(result.error)));
      return;
    }
    const rows = historyRows(result.data);
    list.replaceChildren(...rows.map(rowNode));
    if (!rows.length) list.replaceChildren(h('li', {}, 'No versions yet.'));
    const away = result.data?.online === false ? ' SharePoint cannot be reached now: this is the list as last seen.' : '';
    // A file open here in a live room is restored from the version's own page.
    const elsewhere = !shown.restoreHere && rows.some((row) => row.canRestore) ? ' To restore a version, open it.' : '';
    if (!status.textContent || status.textContent.startsWith('Loading')) {
      status.textContent = `${rows.length === 1 ? '1 version' : `${rows.length} versions`}, newest first.${away}${elsewhere}`;
    }
  }

  async function open({ doc, opener: from = null, onRestored = null, restoreHere = true } = {}) {
    if (!doc?.id) return;
    shown = { doc, onRestored, restoreHere };
    opener = from ?? (document.activeElement instanceof HTMLElement ? document.activeElement : null);
    const phone = phoneShellNow();
    dialog.classList.toggle('as-bottom', phone);
    dialog.classList.toggle('as-side', !phone);
    subtitle.textContent = doc.name ?? '';
    list.replaceChildren();
    status.textContent = 'Loading History…';
    if (!dialog.open) dialog.showModal();
    close.focus();
    stopDrag?.();
    stopDrag = phone ? dragToClose(dialog, () => dialog.close(), { handle: dialog.querySelector('.sheet-handle') }) : null;
    await load();
  }

  return { open, close: () => dialog.open && dialog.close(), element: dialog };
}

let panel = null;

/** The page's one History panel, made the first time it is needed. */
export function historyPanel() {
  panel ??= createHistoryPanel();
  return panel;
}
