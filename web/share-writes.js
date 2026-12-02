// The words of a read-and-write file-share library (D166): its away reasons, its summary, the
// read-and-write panel of its settings and the bin's note on a held copy. write-queue.js hands
// them to the pages.

import { api, formatSize, h, messageFor, queryId, seg } from './common.js';
import { awayText } from './write-queue.js';

/** How the pages name the store. */
export const STORE_NAME = 'the file share';

/** The first sentence of an away library, by away reason. */
export const AWAY_WORDS = {
  unreachable: "The file share can't be reached",
  forbidden: "The server's account may no longer change this folder",
  sign_in: 'The stored login for this file server was refused',
  full: 'The file share is full',
  gone: 'The connected folder is gone from the file share',
};

/** What a read-and-write library says when nothing waits. */
export const STORED_TEXT = 'Stored on a file share. Changes you make here are saved to the share.';

/** What the holder says when the server's disk has no room for the next file. */
export const OUT_OF_ROOM_TEXT = 'This server has run out of room to hold this library';

/** The panel's line while the first listing after the switch settles the mode. */
export const CHECKING_TEXT = 'Checking whether ShareCraft can write here…';

/** What the bin says of an item deleted from a read-and-write share library. */
export const HOLDING_FOLDER_TEXT = 'In the holding folder on the share';

const LAST_UPDATE = 'Files shown are from the last update.';

const count = (n) => Number(n).toLocaleString('en-GB');

/** "3 changes waiting to go to the share"; empty when nothing waits. */
export function waitingText(writes) {
  const saving = Number(writes?.saving);
  if (!Number.isFinite(saving) || saving <= 0) return '';
  return `${count(saving)} ${saving === 1 ? 'change' : 'changes'} waiting to go to the share`;
}

/** "Holding files on this server: 1,204 of 3,310" while the holder fills; empty once ready. */
export function holdingText(holding) {
  if (holding === null || typeof holding !== 'object') return '';
  const files = Number(holding.files);
  const held = Number(holding.files_held);
  if (!Number.isFinite(files) || !Number.isFinite(held) || holding.ready === true || held >= files) return '';
  return `Holding files on this server: ${count(held)} of ${count(files)}`;
}

/**
 * The headline, supporting sentence and tone of a read-and-write file-share library; null for a
 * read-only one (source-panel's share summary says that). While the share does not take its
 * changes it leads with why; otherwise it says what waits, or where changes go. The holding line
 * shows while the holder fills, and the out-of-room line when it stopped for want of disk.
 */
export function summary(source, age = '', now = Date.now()) {
  if (source?.mode !== 'read_write' || source.state === 'not_connected') return null;
  const holding = holdingText(source.holding);
  const short = source.holding?.out_of_room === true;
  const extra = [short ? `${OUT_OF_ROOM_TEXT}.` : '', holding ? `${holding}.` : ''].filter(Boolean).join(' ');
  const away = awayText(source, AWAY_WORDS, STORE_NAME, now);
  if (away !== '') return { headline: away, detail: extra || LAST_UPDATE, tone: 'attention' };
  if (source.state === 'connecting') {
    return { headline: 'Connecting…', detail: 'Files will appear after the first listing.', tone: 'working' };
  }
  const waiting = waitingText(source.writes);
  const checked = age ? `Checked ${age}.` : '';
  return {
    headline: waiting || STORED_TEXT,
    detail: [checked, extra].filter(Boolean).join(' ') || (waiting ? STORED_TEXT : ''),
    tone: short ? 'attention' : source.state === 'syncing' ? 'working' : 'ok',
  };
}

/**
 * The sentence of a refused switch to read and write: the write check's own sentence (it names
 * the server's account to administrators), the disk check's sizes, or the general sentence.
 */
export function switchErrorText(error, data) {
  if (error === 'share_not_writable' && typeof data?.message === 'string' && data.message.trim() !== '') {
    return data.message.trim();
  }
  if (error === 'not_enough_disk' && Number.isFinite(Number(data?.needed)) && Number.isFinite(Number(data?.free))) {
    return `This server needs ${formatSize(Number(data.needed))} of free disk to hold this library and has ${formatSize(Number(data.free))}. Free some room, then try again.`;
  }
  if (error === 'share_unreachable') return "The file share can't be reached. Try again when it is back.";
  if (error === 'source_writes_pending') {
    return 'Some changes are still waiting to go to the share. Wait until they are saved there, or retry or discard them, then try again.';
  }
  return messageFor(error);
}

/**
 * The lines the panel shows, without a document: the mode in words, why a read-only library is
 * read-only, the checking line while it settles, the disk held, and the one switch this person may
 * use (`{ label, to }` or null). Administrators may allow changes; owners may make it read-only.
 */
export function modeLines(source, isAdmin) {
  if (source?.kind !== 'share') return null;
  const writable = source.mode === 'read_write';
  const lines = [];
  if (source.mode_settling === true) lines.push(CHECKING_TEXT);
  else if (writable) lines.push('Read and write. What people change here is saved to the share.');
  else lines.push('Read only. Files open from the share but cannot be changed in ShareCraft.');
  const reason = typeof source.mode_reason === 'string' ? source.mode_reason.trim() : '';
  if (!writable && reason !== '') lines.push(reason);
  if (writable && source.holding && typeof source.holding === 'object') {
    const bytes = Number(source.holding.bytes);
    const held = Number(source.holding.bytes_held);
    if (Number.isFinite(bytes) && Number.isFinite(held)) {
      lines.push(`Disk held on this server: ${formatSize(held)} of ${formatSize(bytes)}.`);
    }
    if (source.holding.out_of_room === true) lines.push(`${OUT_OF_ROOM_TEXT}.`);
  }
  const choice = writable
    ? { label: 'Make read-only', to: 'read_only' }
    : isAdmin
      ? { label: 'Allow changes', to: 'read_write' }
      : null;
  return { lines, choice };
}

/**
 * The read-and-write panel of the library's settings: modeLines drawn, with its switch. A refusal
 * says why next to the button (the checks' answers); a switch that is made draws the panel again
 * from the server's answer, and hands that answer to `onChanged` so the page shows the new mode
 * everywhere else too.
 */
export function modePanel(source, isAdmin, onChanged = null) {
  const shown = modeLines(source, isAdmin);
  if (shown === null) return null;
  const status = h('p', { class: 'muted', role: 'status' });
  const problem = h('p', { class: 'error', role: 'alert' });
  const panel = h(
    'div',
    { class: 'queue-mode' },
    ...shown.lines.map((line) => h('p', {}, line)),
  );
  if (shown.choice !== null) {
    const button = h('button', { type: 'button' }, shown.choice.label);
    button.addEventListener('click', async () => {
      const library = queryId(globalThis.location?.search ?? '');
      if (!library) return;
      problem.textContent = '';
      status.textContent = '';
      button.disabled = true;
      button.setAttribute('aria-busy', 'true');
      const result = await api('PATCH', `/libraries/${seg(library)}/source`, { mode: shown.choice.to });
      button.disabled = false;
      button.removeAttribute('aria-busy');
      if (!result.ok) {
        problem.textContent = switchErrorText(result.error, result.data);
        button.focus();
        return;
      }
      const again = modePanel(result.data, isAdmin, onChanged);
      if (again) {
        panel.replaceWith(again);
        again.querySelector?.('[role="status"]')?.append(
          shown.choice.to === 'read_write' ? 'This library is now read and write.' : 'This library is now read only.',
        );
      }
      if (typeof onChanged === 'function') onChanged(result.data);
    });
    panel.append(button);
  }
  panel.append(status, problem);
  return panel;
}

/**
 * The body that connects a file-share folder (D154). Read and write is the default: no mode is
 * sent, and the server makes the library read and write once its write and disk checks pass.
 * Only administrators are offered the choice; anyone else connects read-only, as the server
 * also decides.
 */
export function shareConnectBody({ name, path, kind, mode, isAdmin }) {
  const body = { name, path, kind };
  if (isAdmin !== true || mode === 'read_only') body.mode = 'read_only';
  return body;
}

/** What the connect form says of the chosen mode. */
export function shareModeNote(mode, isAdmin) {
  return isAdmin === true && mode !== 'read_only'
    ? 'ShareCraft checks that it may change the folder, then saves what people change here to the share. Until the checks pass, the library is read-only.'
    : 'ShareCraft only reads from the folder: files open from the share and cannot be changed here.';
}

/** The first sentence of a file-share library's Source section, by its mode. */
export function shareIntro(source) {
  return source?.mode === 'read_write'
    ? 'This library shows the files in a file share. Files stay on the share and open from it when someone asks for them; what people change here is saved to the share.'
    : 'This library shows the files in a file share. Files stay on the share and open from it when someone asks for them. They cannot be changed in ShareCraft.';
}

/** What the bin says of an item from a read-and-write share library; empty for any other. */
export function binHoldingText(source) {
  return source?.kind === 'share' && source.mode === 'read_write' ? HOLDING_FOLDER_TEXT : '';
}

/** Whether items may be copied out of a file-share library: they may, read-only or not. */
export const COPY_OUT = true;
