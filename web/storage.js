// Connected libraries, for administrators: every library kept in step with outside storage,
// across all sites (GET /api/admin/sources), with its health in plain words.

import { api, formatSize, h, messageFor, organisationChrome, pageFor, requireMe, setupTopbar, showMessage } from './common.js';
import { countText, listFilter, mountAdminShell } from './admin-shell.js';
import { agoText } from './people-view.js';
import { kindOf, sourceHealth, STORAGE_SORTS, STORAGE_VIEWS, storageIn, storageSortOf, storageSummary, storageViewCounts, storageViewOf } from './storage-view.js';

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
const toolbar = h('div', { class: 'storage-toolbar' }, chips, h('div', { class: 'field people-sort' }, h('label', { for: 'storage-sort' }, 'Sort by'), sortSelect));
document.getElementById('storage-list').before(filter.element, toolbar);
sortSelect.addEventListener('change', () => setView({ sort: sortSelect.value }));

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
  return h('li', { class: `storage-row ${health.tone}`, 'data-kind': row.kind },
    h('span', { class: `storage-kind kind-${row.kind}`, title: kind.label }, kind.short),
    h('span', { class: 'storage-main' },
      h('a', { href: pageFor('library', row.library.id), class: 'storage-name' }, row.library.name),
      h('span', { class: 'meta' }, ' in ', h('a', { href: pageFor('site', row.site.id) }, row.site.name)),
      h('code', { class: 'storage-place', title: row.via ? `${row.via}: ${row.place}` : row.place }, row.via ? `${row.via}: ${row.place}` : row.place)),
    h('span', { class: 'storage-health' },
      h('span', { class: `storage-chip ${health.tone}` }, health.label),
      h('span', { class: 'meta' }, health.detail)),
    h('span', { class: 'storage-figures meta' },
      h('span', {}, countText(Number(row.files) || 0, ['file', 'files'])),
      h('span', {}, formatSize(Number(row.bytes) || 0, language)),
      h('span', {}, row.mode === 'read_write' ? 'Read and write' : 'Read-only'),
      row.last_checked_at ? h('span', { title: row.last_checked_at }, `Checked ${agoText(row.last_checked_at, now)}`) : null));
}
