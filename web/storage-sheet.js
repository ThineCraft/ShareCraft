// A connected library's sheet on Connected libraries: opened from its name, it slides in from
// the side with everything known about the connection, what can be done (Sync now, open the
// library) and its recent history from the event log. One sheet, refilled for each library.

import { api, confirmDialog, h, messageFor, pageFor, seg } from './common.js';
import { eventSentence, eventTone } from './activity-log-text.js';
import { agoText } from './people-view.js';
import { changeWords, connectionFacts, disconnectWords, leftOutLines, kindOf, pollChoices, sourceHealth } from './storage-view.js';
import { showToast } from './toast.js';

const timeFormat = new Intl.DateTimeFormat(undefined, { day: 'numeric', month: 'short', hour: 'numeric', minute: '2-digit' });

let sheet;

function ensureSheet() {
  if (sheet) return sheet;
  sheet = h('dialog', { class: 'side-sheet', id: 'storage-sheet', 'aria-labelledby': 'storage-sheet-name' });
  sheet.addEventListener('click', (event) => {
    if (event.target === sheet) sheet.close();
  });
  document.body.append(sheet);
  return sheet;
}

/** A time as "1 Dec, 14:05 (3 minutes ago)", or '' for none. */
function timeWords(iso) {
  const at = new Date(iso ?? '');
  if (!iso || Number.isNaN(at.getTime())) return '';
  // A time still to come has no "ago".
  return at.getTime() > Date.now() ? timeFormat.format(at) : `${timeFormat.format(at)} (${agoText(iso)})`;
}

/**
 * Opens the sheet for `row` (a row of GET /api/admin/sources); `sync()` runs Sync now and
 * `changed()` is called after the connection is changed or ended here.
 */
export async function openStorageSheet(row, { sync, changed = () => {} }) {
  const dialog = ensureSheet();
  const health = sourceHealth(row);
  const close = h('button', { type: 'button', class: 'plain sheet-close', 'aria-label': 'Close' }, '✕');
  close.addEventListener('click', () => dialog.close());
  const syncButton = h('button', { type: 'button' }, 'Sync now');
  syncButton.addEventListener('click', () => {
    dialog.close();
    sync();
  });
  const manage = manageSection(row, dialog, changed);
  const waiting = Number(row.writes_pending) > 0 ? changesSection(row, changed) : null;
  const history = h('ol', { class: 'sheet-activity', 'aria-busy': 'true' }, h('li', { class: 'meta' }, 'Loading…'));
  dialog.replaceChildren(
    h('header', { class: 'sheet-head' },
      h('span', { class: `storage-kind kind-${row.kind}`, 'aria-hidden': 'true' }, kindOf(row.kind).short),
      h('div', { class: 'sheet-title' },
        h('h2', { id: 'storage-sheet-name' }, row.library.name),
        h('p', { class: 'meta' }, 'In ', h('a', { href: pageFor('site', row.site.id) }, row.site.name))),
      close),
    h('p', { class: 'storage-sheet-health' }, h('span', { class: `storage-chip ${health.tone}` }, health.label), ' ', h('span', {}, health.detail)),
    h('dl', { class: 'facts' }, ...connectionFacts(row, timeWords).flatMap((fact) => [h('dt', {}, fact.label), h('dd', {}, fact.value)])),
    leftOut(row),
    h('div', { class: 'row sheet-actions' }, syncButton, h('a', { class: 'button plain', href: pageFor('library', row.library.id) }, 'Open the library')),
    waiting,
    manage,
    h('h3', {}, 'Recent history'),
    history,
    h('p', {}, h('a', { href: `/activity-log.html?filter=storage&days=` }, 'All connected-storage activity')));
  if (!dialog.open) dialog.showModal();
  close.focus();

  const result = await api('GET', `/admin/events?node=${encodeURIComponent(row.library.id)}&limit=8`);
  history.removeAttribute('aria-busy');
  if (!result.ok) {
    history.replaceChildren(h('li', { class: 'meta' }, messageFor(result.error)));
    return;
  }
  const events = result.data.events;
  history.replaceChildren(...(events.length
    ? events.map((event) => h('li', { class: eventTone(event.kind) || '' },
      h('span', {}, eventSentence(event)), h('time', { datetime: event.at, class: 'meta' }, agoText(event.at))))
    : [h('li', { class: 'meta' }, 'Nothing recorded yet.')]));
}

/** How often it looks for changes, and Disconnect: the two things changed from here. */
function manageSection(row, dialog, changed) {
  const message = h('p', { class: 'msg', role: 'alert' });
  const select = h('select', { id: 'storage-sheet-poll' }, ...pollChoices(row.poll_seconds).map((choice) => h('option', { value: String(choice.value) }, choice.label)));
  select.value = String(row.poll_seconds);
  const save = h('button', { type: 'button', class: 'ghost small' }, 'Save');
  save.disabled = true;
  select.addEventListener('change', () => {
    save.disabled = select.value === String(row.poll_seconds);
  });
  save.addEventListener('click', async () => {
    save.disabled = true;
    const result = await api('PATCH', `/libraries/${seg(row.library.id)}/source`, { poll_seconds: Number(select.value) });
    if (!result.ok) {
      message.textContent = messageFor(result.error);
      save.disabled = false;
      return;
    }
    row.poll_seconds = Number(select.value);
    message.textContent = '';
    showToast(`“${row.library.name}” now looks for changes ${select.selectedOptions[0].textContent.toLocaleLowerCase()}.`);
    changed();
  });
  const words = disconnectWords(row);
  const disconnect = h('button', { type: 'button', class: 'danger plain' }, 'Disconnect…');
  disconnect.addEventListener('click', async () => {
    message.textContent = '';
    if (!(await confirmDialog(words.question, words.button))) return;
    disconnect.disabled = true;
    const result = await api('DELETE', `/libraries/${seg(row.library.id)}/source`);
    disconnect.disabled = false;
    if (!result.ok) {
      message.textContent = result.error === 'source_writes_pending'
        ? 'Changes made in ShareCraft are still waiting to be written to the storage. Retry or discard them first.'
        : messageFor(result.error);
      return;
    }
    dialog.close();
    showToast(words.done);
    changed();
  });
  return h('section', { class: 'sheet-manage', 'aria-labelledby': 'storage-sheet-manage' },
    h('h3', { id: 'storage-sheet-manage' }, 'Manage'),
    h('div', { class: 'field' },
      h('label', { for: 'storage-sheet-poll' }, 'Look for changes'),
      h('div', { class: 'row' }, select, save)),
    h('div', { class: 'row' }, disconnect),
    message);
}

/** The changes waiting to be written to the storage, failed first, each with Retry. */
function changesSection(row, changed) {
  const list = h('ul', { class: 'sheet-changes', 'aria-busy': 'true' }, h('li', { class: 'meta' }, 'Loading…'));
  const fill = async () => {
    const result = await api('GET', `/admin/sources/${seg(row.library.id)}/changes`);
    list.removeAttribute('aria-busy');
    if (!result.ok) {
      list.replaceChildren(h('li', { class: 'meta' }, messageFor(result.error)));
      return;
    }
    const changes = result.data.changes;
    if (changes.length === 0) {
      list.replaceChildren(h('li', { class: 'meta' }, 'Nothing is waiting any more.'));
      return;
    }
    list.replaceChildren(...changes.map((change) => {
      const words = changeWords(change, (iso) => `at ${timeFormat.format(new Date(iso))}`);
      const retry = change.state === 'failed' ? h('button', { type: 'button', class: 'ghost small', 'aria-label': `Retry ${change.name}` }, 'Retry') : null;
      retry?.addEventListener('click', async () => {
        retry.disabled = true;
        const answer = await api('POST', `/libraries/${seg(row.library.id)}/source/writes/${seg(change.node)}/retry`);
        if (!answer.ok) {
          retry.disabled = false;
          showToast(messageFor(answer.error), { kind: 'error' });
          return;
        }
        showToast(`Trying “${change.name}” again now.`);
        await fill();
        changed();
      });
      return h('li', { class: words.tone },
        h('span', { class: 'change-main' },
          h('a', { href: pageFor(change.what === 'file' ? 'file' : 'library', change.what === 'file' ? change.node : row.library.id) }, change.name),
          h('span', { class: 'meta' }, ` ${words.what}${change.by ? `, by ${change.by}` : ''}`)),
        h('span', { class: 'meta change-status' }, words.status),
        retry);
    }));
  };
  fill();
  return h('section', { class: 'sheet-waiting', 'aria-labelledby': 'storage-sheet-waiting' },
    h('h3', { id: 'storage-sheet-waiting' }, 'Changes waiting'),
    h('p', { class: 'meta' }, 'Made in ShareCraft and not yet in the storage. To give one up, open it and choose Discard.'),
    list);
}

/** Why some files are not shown, when some are not; nothing otherwise. */
function leftOut(row) {
  const lines = leftOutLines(row);
  if (lines.length === 0) return null;
  return h('details', { class: 'sheet-left-out' },
    h('summary', {}, `Why ${Number(row.hidden) === 1 ? '1 file is' : `${row.hidden} files are`} not shown`),
    h('ul', {}, ...lines.map((line) => h('li', {}, line))),
    h('p', { class: 'meta' }, 'They stay in the storage as they are; ShareCraft only leaves them out of the library.'));
}