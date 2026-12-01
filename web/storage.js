// Connected libraries, for administrators: every library kept in step with outside storage,
// across all sites (GET /api/admin/sources), with its health in plain words.

import { api, confirmDialog, formatSize, h, messageFor, seg, organisationChrome, pageFor, requireMe, setupTopbar, showMessage } from './common.js';
import { countText, listFilter, mountAdminShell } from './admin-shell.js';
import { agoText } from './people-view.js';
import { kindOf, sourceHealth, STORAGE_SORTS, STORAGE_VIEWS, storageIn, storageSortOf, storageSummary, storageViewCounts, storageViewOf, storageCsv, syncTargets } from './storage-view.js';
import { showToast } from './toast.js';
import { openStorageSheet } from './storage-sheet.js';

const $ = (id) => document.getElementById(id);
const params = new URLSearchParams(location.search);
const state = { rows: [], view: storageViewOf(params.get('show')).key, sort: storageSortOf(params.get('sort')).key };
const filter = listFilter({
  id: 'find-library',
  label: 'Find a library, site or place',
  nouns: ['library', 'libraries'],
  fields: [(row) => row.library.name, (row) => row.site.name, 'place', 'via', (row) => kindOf(row.kind).label, (row) => sourceHealth(row).label],
  list: document.getElementById('storage-list'),
  empty: 'No library in this view.',
});
const chips = h('div', { class: 'chips storage-views', role: 'group', 'aria-label': 'Show' });
const sortSelect = h('select', { id: 'storage-sort' }, ...STORAGE_SORTS.map((sort) => h('option', { value: sort.key }, sort.label)));
sortSelect.value = state.sort;
const syncAll = h('button', { type: 'button', class: 'plain' }, 'Sync all shown');
const exportCsv = h('button', { type: 'button', class: 'plain' }, 'Download CSV');
const toolbar = h('div', { class: 'storage-toolbar' }, chips, h('div', { class: 'storage-tools' }, syncAll, exportCsv, h('div', { class: 'field people-sort' }, h('label', { for: 'storage-sort' }, 'Sort by'), sortSelect)));
document.getElementById('storage-list').before(filter.element, toolbar);
if (params.get('q')) filter.input.value = params.get('q');
exportCsv.addEventListener('click', () => downloadCsv(shownRows()));
sortSelect.addEventListener('change', () => setView({ sort: sortSelect.value }));
syncAll.addEventListener('click', () => syncMany(shownRows()));

const me = await requireMe();
setupTopbar(me, $('error'));
mountAdminShell({ me, current: 'storage' });
await organisationChrome();

if (!me.is_admin) {
  $('status').textContent = 'Only administrators can see the connected libraries.';
} else {
  await load();
}

async function load() {
  const result = await api('GET', '/admin/sources');
  if (!result.ok) {
    showMessage($('error'), messageFor(result.error));
    return;
  }
  state.rows = result.data.libraries;
  draw();
  $('content').hidden = false;
  // ?library= opens that library's sheet once (a link from the Activity log or elsewhere).
  const wanted = params.get('library');
  if (wanted) {
    params.delete('library');
    const row = state.rows.find((r) => r.library.id === wanted);
    if (row) openStorageSheet(row, { sync: () => syncMany([row], { ask: false }), changed: load });
    else showToast('That library is no longer connected to outside storage.');
  }
}

function tile(label, value, detail, tone = '') {
  return h('li', {}, h('div', { class: `stat-tile still${tone ? ` ${tone}` : ''}` },
    h('span', { class: 'stat-label' }, label), h('span', { class: 'stat-value' }, value), h('span', { class: 'stat-detail' }, detail)));
}

function draw() {
  const now = Date.now();
  const summary = storageSummary(state.rows, now);
  const language = document.documentElement.lang || undefined;
  const kinds = Object.entries(summary.byKind).filter(([, n]) => n > 0).map(([key, n]) => `${kindOf(key).short} ${n}`).join(' · ');
  $('storage-tiles').replaceChildren(
    tile('Connected', String(summary.total), kinds || 'None yet'),
    tile('Held', formatSize(summary.bytes, language), countText(summary.files, ['file', 'files'])),
    tile('Need attention', String(summary.problems), summary.problems ? 'Failed or refused' : 'Nothing failing', summary.problems ? 'stop' : ''),
    tile('Changes on the way', String(summary.writes), summary.attention ? `${countText(summary.attention, ['library waits', 'libraries wait'])} on the storage` : 'Saved as they are made', summary.attention ? 'warn' : ''),
  );
  const counts = storageViewCounts(state.rows, now);
  chips.replaceChildren(...STORAGE_VIEWS.filter((view) => view.key === 'all' || view.key === state.view || counts[view.key] > 0).map((view) => {
    const chip = h('button', { type: 'button', class: 'chip chip-toggle', 'aria-pressed': String(view.key === state.view) }, view.label, ' ', h('span', { class: 'chip-count' }, String(counts[view.key])));
    chip.addEventListener('click', () => setView({ show: view.key }));
    return chip;
  }));
  filter.set(storageIn(state.rows, { view: state.view, sort: state.sort, now }).map((row) => ({ row, element: item(row, now, language) })));
  const none = state.rows.length === 0;
  toolbar.hidden = none;
  filter.element.hidden = none;
  $('storage-empty').hidden = !none;
  if (none) $('storage-list').hidden = true;
}

/** Changes the view or the order, and keeps them in the address. */
function setView({ show = state.view, sort = state.sort }) {
  state.view = storageViewOf(show).key;
  state.sort = storageSortOf(sort).key;
  const next = new URLSearchParams();
  if (state.view !== 'all') next.set('show', state.view);
  if (state.sort !== 'health') next.set('sort', state.sort);
  history.replaceState(null, '', next.size ? `?${next}` : location.pathname);
  draw();
}

function item(row, now, language) {
  const health = sourceHealth(row, now);
  const kind = kindOf(row.kind);
  const sync = h('button', { type: 'button', class: 'ghost small storage-sync', 'aria-label': `Sync ${row.library.name} now` }, 'Sync now');
  sync.disabled = syncTargets([row]).sync.length === 0;
  sync.addEventListener('click', () => syncMany([row], { ask: false }));
  return h('li', { class: `storage-row ${health.tone}`, 'data-kind': row.kind, 'data-library': row.library.id },
    h('span', { class: `storage-kind kind-${row.kind}`, title: kind.label }, kind.short),
    h('span', { class: 'storage-main' },
      opener(row),
      h('span', { class: 'meta' }, ' in ', h('a', { href: pageFor('site', row.site.id) }, row.site.name)),
      h('code', { class: 'storage-place', title: row.via ? `${row.via}: ${row.place}` : row.place }, row.via ? `${row.via}: ${row.place}` : row.place)),
    h('span', { class: 'storage-health' },
      h('span', { class: `storage-chip ${health.tone}` }, health.label),
      h('span', { class: 'meta' }, health.detail)),
    h('span', { class: 'storage-figures meta' },
      h('span', {}, countText(Number(row.files) || 0, ['file', 'files'])),
      h('span', {}, formatSize(Number(row.bytes) || 0, language)),
      h('span', {}, row.mode === 'read_write' ? 'Read and write' : 'Read-only'),
      row.last_checked_at ? h('span', { title: row.last_checked_at }, `Checked ${agoText(row.last_checked_at, now)}`) : null,
      sync));
}

/** Asks the storage of `rows` to be read again now, then shows how it went. */
async function syncMany(rows, { ask = true } = {}) {
  const { sync, skip } = syncTargets(rows);
  if (sync.length === 0) {
    showToast(skip.length ? `Nothing to sync: ${skip.map((s) => `${s.row.library.name}, ${s.why}`).join('; ')}.` : 'Nothing to sync.');
    return;
  }
  const left = skip.length ? ` (${countText(skip.length, ['is', 'are'])} left out: ${skip.map((s) => `${s.row.library.name}, ${s.why}`).join('; ')})` : '';
  if (ask && !(await confirmDialog(`Read ${countText(sync.length, ['library', 'libraries'])} from their storage again now?${left}`, `Sync ${countText(sync.length, ['library', 'libraries'])}`))) return;
  syncAll.disabled = true;
  const failed = [];
  for (const row of sync) {
    const result = await api('POST', `/libraries/${seg(row.library.id)}/source/sync`);
    if (!result.ok) failed.push(`${row.library.name}: ${messageFor(result.error)}`);
  }
  syncAll.disabled = false;
  showToast(failed.length ? `${sync.length - failed.length} started; ${failed.join('; ')}` : `Syncing ${countText(sync.length, ['library', 'libraries'])}. The list updates as they finish.`, failed.length ? { kind: 'error' } : {});
  // The syncs run in the background: look again shortly, and once more.
  setTimeout(load, 1500);
  setTimeout(load, 6000);
}

/** The library's name as a button that opens its sheet. */
function opener(row) {
  const button = h('button', { type: 'button', class: 'storage-name person-open', 'aria-haspopup': 'dialog' }, row.library.name);
  button.addEventListener('click', () => openStorageSheet(row, { sync: () => syncMany([row], { ask: false }), changed: load }));
  return button;
}

/** The rows the view, order and search show now. */
function shownRows() {
  return storageIn(state.rows, { view: state.view, sort: state.sort })
    .filter((row) => filter.input.value.trim() === '' || document.querySelector(`#storage-list [data-library="${row.library.id}"]`));
}

/** Saves the rows shown as a CSV file. */
function downloadCsv(rows) {
  const blob = new Blob([storageCsv(rows)], { type: 'text/csv;charset=utf-8' });
  const link = h('a', { href: URL.createObjectURL(blob), download: `sharecraft-connected-libraries-${new Date().toISOString().slice(0, 10)}.csv` });
  document.body.append(link);
  link.click();
  link.remove();
  setTimeout(() => URL.revokeObjectURL(link.href), 1000);
  showToast(`Saved ${countText(rows.length, ['library', 'libraries'])} as CSV.`);
}