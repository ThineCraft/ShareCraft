// The Activity log, for administrators: the event log as plain sentences, grouped by day, with
// filters for what happened (chips), who it involved and when. The filters live in the address,
// so a filtered view can be bookmarked or linked to (the Overview links to ?filter=sign_in).
// Older events load a page at a time; what is loaded can be downloaded as CSV.

import { api, h, messageFor, organisationChrome, requireMe, setupTopbar, showMessage } from './common.js';
import { countText, mountAdminShell } from './admin-shell.js';
import { ACTIVITY_FILTERS, eventSentence, eventsCsv, eventTone, eventsQuery, filterOf, groupByDay } from './activity-log-text.js';

const $ = (id) => document.getElementById(id);
const state = { filter: 'all', person: '', days: '30', next: null, events: [] };
const timeFormat = new Intl.DateTimeFormat(undefined, { hour: 'numeric', minute: '2-digit' });

const me = await requireMe();
setupTopbar(me, $('error'));
mountAdminShell({ me, current: 'activity' });
await organisationChrome();

if (!me.is_admin) {
  $('status').textContent = 'Only administrators can see the activity log.';
} else {
  readAddress();
  drawChips();
  $('days').value = state.days;
  $('content').hidden = false;
  await fillPeople();
  $('person').value = state.person;
  $('person').addEventListener('change', () => change({ person: $('person').value }));
  $('days').addEventListener('change', () => change({ days: $('days').value }));
  $('more').addEventListener('click', () => load({ append: true }));
  $('download').addEventListener('click', download);
  addEventListener('popstate', () => {
    readAddress();
    drawChips();
    $('person').value = state.person;
    $('days').value = state.days;
    load();
  });
  await load();
}

function readAddress() {
  const params = new URLSearchParams(location.search);
  state.filter = filterOf(params.get('filter')).key;
  state.person = params.get('person') ?? '';
  state.days = params.has('days') ? params.get('days') : '30';
}

function writeAddress() {
  const params = new URLSearchParams();
  if (state.filter !== 'all') params.set('filter', state.filter);
  if (state.person) params.set('person', state.person);
  if (state.days !== '30') params.set('days', state.days);
  const search = params.toString();
  history.pushState(null, '', search ? `?${search}` : location.pathname);
}

function change(patch) {
  Object.assign(state, patch);
  writeAddress();
  drawChips();
  load();
}

function drawChips() {
  $('filter-chips').replaceChildren(...ACTIVITY_FILTERS.map((filter) => {
    const input = h('input', { type: 'radio', name: 'filter', value: filter.key, id: `filter-${filter.key}`, checked: filter.key === state.filter });
    input.addEventListener('change', () => change({ filter: filter.key }));
    return h('label', { class: 'chip', for: `filter-${filter.key}` }, input, h('span', {}, filter.label));
  }));
}

async function fillPeople() {
  const result = await api('GET', '/admin/users');
  if (!result.ok) return;
  const people = [...result.data].sort((a, b) => String(a.name || a.email).localeCompare(String(b.name || b.email)));
  $('person').append(...people.map((person) => h('option', { value: person.id }, `${person.name || person.email} (${person.email})`)));
}

async function load({ append = false } = {}) {
  showMessage($('error'), '');
  const query = eventsQuery({ filter: state.filter, person: state.person, days: state.days, before: append ? state.next : null });
  $('more').disabled = true;
  $('log').setAttribute('aria-busy', 'true');
  const result = await api('GET', `/admin/events?${query}`);
  $('log').removeAttribute('aria-busy');
  $('more').disabled = false;
  if (!result.ok) {
    showMessage($('error'), messageFor(result.error));
    return;
  }
  state.events = append ? [...state.events, ...result.data.events] : result.data.events;
  state.next = result.data.next;
  draw();
}

function draw() {
  const groups = groupByDay(state.events);
  $('log').replaceChildren(...groups.map((group) => h(
    'section',
    { class: 'activity-day', 'aria-label': group.heading },
    h('h2', { class: 'activity-day-heading' }, group.heading),
    h('ol', { class: 'activity-list' }, ...group.events.map(row)),
  )));
  const shown = state.events.length;
  $('count').textContent = shown === 0 ? '' : `${countText(shown, ['event', 'events'])} shown${state.next ? ', older ones follow' : ''}.`;
  $('empty').hidden = shown > 0;
  $('more').hidden = !state.next;
  $('download').hidden = shown === 0;
}

function row(event) {
  const tone = eventTone(event.kind);
  const at = new Date(event.at);
  return h(
    'li',
    { class: `activity-row${tone ? ` ${tone}` : ''}` },
    h('time', { datetime: event.at, class: 'activity-time' }, Number.isNaN(at.getTime()) ? '' : timeFormat.format(at)),
    h('span', { class: 'activity-dot', 'aria-hidden': 'true' }),
    h('span', { class: 'activity-text' }, eventSentence(event)),
    h('code', { class: 'activity-kind' }, event.kind),
  );
}

function download() {
  const blob = new Blob([eventsCsv(state.events)], { type: 'text/csv;charset=utf-8' });
  const link = h('a', { href: URL.createObjectURL(blob), download: `sharecraft-activity-${new Date().toISOString().slice(0, 10)}.csv` });
  document.body.append(link);
  link.click();
  link.remove();
  setTimeout(() => URL.revokeObjectURL(link.href), 1000);
}
