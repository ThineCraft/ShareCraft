// The organisation's quarantine, for administrators: content the malware scanner found a threat
// in (or could not check), with its size and the path of each file holding it. Release asks for a
// reason; Delete asks first and removes every file holding the content, skipping the recycle
// bin. Names, paths and threat names are put in as text only.

import {
  QUARANTINE_DELETE_TEXT,
  api,
  brandPinsText,
  confirmDialog,
  formatSize,
  h,
  messageFor,
  organisationChrome,
  quarantineRow,
  requireMe,
  setupTopbar,
  seg,
  showMessage,
} from './common.js';
import { countText, listFilter, mountAdminShell } from './admin-shell.js';
import { agoText } from './people-view.js';
import { quarantineCounts, quarantineIn, quarantineSortOf, quarantineSummary, quarantineViewOf, QUARANTINE_SORTS, QUARANTINE_VIEWS } from './quarantine-view.js';
import { fillEmpty } from './calm-empty.js';

const $ = (id) => document.getElementById(id);
const error = $('error');
const status = $('status');
const dialog = $('release-dialog');
let releasing = null; // the entry the release dialog is for
const params = new URLSearchParams(location.search);
const state = { entries: [], view: quarantineViewOf(params.get('show')).key, sort: quarantineSortOf(params.get('sort')).key };
const tiles = h('ul', { class: 'stat-tiles', 'aria-label': 'At a glance', hidden: true });
const filter = listFilter({
  id: 'find-held',
  label: 'Find a threat or file',
  nouns: ['item', 'items'],
  fields: ['threat', (entry) => (entry.documents ?? []).map((doc) => doc.path).join(' ')],
  list: $('entries'),
  empty: 'Nothing in this view.',
});
const chips = h('div', { class: 'chips', role: 'group', 'aria-label': 'Show' });
const sortSelect = h('select', { id: 'held-sort' }, ...QUARANTINE_SORTS.map((sort) => h('option', { value: sort.key }, sort.label)));
sortSelect.value = state.sort;
const toolbar = h('div', { class: 'storage-toolbar', hidden: true }, chips, h('div', { class: 'field people-sort' }, h('label', { for: 'held-sort' }, 'Sort by'), sortSelect));
$('entries').before(tiles, filter.element, toolbar);
const me = await requireMe();
setupTopbar(me, error);
mountAdminShell({ me, current: 'quarantine' });
sortSelect.addEventListener('change', () => setView({ sort: sortSelect.value }));
await organisationChrome();

if (!me.is_admin) {
  status.textContent = 'Only administrators can see the quarantine.';
} else {
  await load();
}

async function load() {
  const result = await api('GET', '/admin/quarantine');
  if (!result.ok) return showMessage(error, messageFor(result.error));
  state.entries = result.data;
  draw();
  $('empty').hidden = result.data.length > 0;
  if (result.data.length === 0) fillEmpty($('empty'), 'quarantine', { isAdmin: me.is_admin });
}

function tile(label, value, detail, tone = '') {
  return h('li', {}, h('div', { class: `stat-tile still${tone ? ` ${tone}` : ''}` },
    h('span', { class: 'stat-label' }, label), h('span', { class: 'stat-value' }, value), h('span', { class: 'stat-detail' }, detail)));
}

function draw() {
  const summary = quarantineSummary(state.entries);
  const none = summary.held === 0;
  tiles.hidden = none;
  toolbar.hidden = none;
  tiles.replaceChildren(
    tile('Held', String(summary.held), summary.threats ? countText(summary.threats, ['has a threat', 'have a threat']) : 'None with a threat', summary.threats ? 'stop' : ''),
    tile('Size', formatSize(summary.bytes), 'Kept until released or deleted'),
    tile('Files holding it', String(summary.files), summary.files > summary.live ? `${summary.files - summary.live} in the recycle bin` : 'None in the recycle bin'),
    tile('Held longest', summary.oldest ? agoText(summary.oldest) : 'Not checked', 'Since it was checked'),
  );
  const counts = quarantineCounts(state.entries);
  chips.replaceChildren(...QUARANTINE_VIEWS.filter((view) => view.key === 'all' || view.key === state.view || counts[view.key] > 0).map((view) => {
    const chip = h('button', { type: 'button', class: 'chip chip-toggle', 'aria-pressed': String(view.key === state.view) }, view.label, ' ', h('span', { class: 'chip-count' }, String(counts[view.key])));
    chip.addEventListener('click', () => setView({ show: view.key }));
    return chip;
  }));
  filter.set(quarantineIn(state.entries, { view: state.view, sort: state.sort }).map((entry) => ({ row: entry, element: quarantineRow(entry, act) })));
  if (none) $('entries').hidden = true;
}

/** Changes the view or the order, and keeps them in the address. */
function setView({ show = state.view, sort = state.sort }) {
  state.view = quarantineViewOf(show).key;
  state.sort = quarantineSortOf(sort).key;
  const next = new URLSearchParams();
  if (state.view !== 'all') next.set('show', state.view);
  if (state.sort !== 'newest') next.set('sort', state.sort);
  history.replaceState(null, '', next.size ? `?${next}` : location.pathname);
  draw();
}

function act(action, entry) {
  if (action === 'release') askRelease(entry);
  else remove(entry);
}

async function remove(entry) {
  if (!(await confirmDialog(QUARANTINE_DELETE_TEXT, 'Delete'))) return;
  showMessage(error, '');
  const result = await api('POST', `/admin/quarantine/${seg(entry.sha256)}/delete`);
  if (!result.ok) return showMessage(error, messageFor(result.error));
  const count = result.data?.documents ?? 0;
  const deleted = `Deleted ${count} ${count === 1 ? 'file' : 'files'} holding that content.`;
  const pinned = brandPinsText(result.data?.pinned_by_brand);
  status.textContent = pinned ? `${deleted} ${pinned}` : deleted;
  await load();
}

function askRelease(entry) {
  releasing = entry;
  $('release-text').textContent = entry.threat
    ? `Release content the scanner found ${entry.threat} in? Everyone who can see its files can open them again.`
    : 'Release this content? Everyone who can see its files can open them again.';
  $('release-reason').value = '';
  showMessage($('release-error'), '');
  dialog.showModal();
  $('release-reason').focus();
}

// The buttons act on their own click: a dialog's close event may never come in a hidden tab.
$('release-cancel').addEventListener('click', () => {
  releasing = null;
  dialog.close();
});
$('release-form').addEventListener('submit', (event) => event.preventDefault());
$('release-confirm').addEventListener('click', async () => {
  const entry = releasing;
  if (!entry) return;
  const reason = $('release-reason').value.trim();
  if (reason.length < 3) return showMessage($('release-error'), 'Give a reason of at least 3 characters.');
  const result = await api('POST', `/admin/quarantine/${seg(entry.sha256)}/release`, { reason });
  if (!result.ok) return showMessage($('release-error'), messageFor(result.error));
  releasing = null;
  dialog.close();
  status.textContent = 'Released. Its files can be opened again.';
  await load();
});
