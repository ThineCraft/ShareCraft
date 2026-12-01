// A connected library's sheet on Connected libraries: opened from its name, it slides in from
// the side with everything known about the connection, what can be done (Sync now, open the
// library) and its recent history from the event log. One sheet, refilled for each library.

import { api, h, messageFor, pageFor } from './common.js';
import { eventSentence, eventTone } from './activity-log-text.js';
import { agoText } from './people-view.js';
import { connectionFacts, kindOf, sourceHealth } from './storage-view.js';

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
  return `${timeFormat.format(at)} (${agoText(iso)})`;
}

/** Opens the sheet for `row` (a row of GET /api/admin/sources); `sync()` runs Sync now. */
export async function openStorageSheet(row, { sync }) {
  const dialog = ensureSheet();
  const health = sourceHealth(row);
  const close = h('button', { type: 'button', class: 'plain sheet-close', 'aria-label': 'Close' }, '✕');
  close.addEventListener('click', () => dialog.close());
  const syncButton = h('button', { type: 'button' }, 'Sync now');
  syncButton.addEventListener('click', () => {
    dialog.close();
    sync();
  });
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
    h('div', { class: 'row sheet-actions' }, syncButton, h('a', { class: 'button plain', href: pageFor('library', row.library.id) }, 'Open the library')),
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
