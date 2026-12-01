// Connected libraries, for administrators: every library kept in step with outside storage,
// across all sites (GET /api/admin/sources), with its health in plain words.

import { api, formatSize, h, messageFor, organisationChrome, pageFor, requireMe, setupTopbar, showMessage } from './common.js';
import { countText, mountAdminShell } from './admin-shell.js';
import { agoText } from './people-view.js';
import { kindOf, sourceHealth, storageSummary } from './storage-view.js';

const $ = (id) => document.getElementById(id);
const state = { rows: [] };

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
  $('storage-list').replaceChildren(...state.rows.map((row) => item(row, now, language)));
  $('storage-list').hidden = state.rows.length === 0;
  $('storage-empty').hidden = state.rows.length > 0;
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
