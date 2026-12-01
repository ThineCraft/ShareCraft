// The Activity log, for administrators: the event log as plain sentences, grouped by day, with
// filters for what happened (chips), who it involved and when. The filters live in the address,
// so a filtered view can be bookmarked or linked to (the Overview links to ?filter=sign_in).
// Older events load a page at a time; what is loaded can be downloaded as CSV. Live mode asks for
// newer events every few seconds while the tab is visible and slides them in at the top.

import { api, h, messageFor, organisationChrome, requireMe, setupTopbar, showMessage } from './common.js';
import { countText, mountAdminShell } from './admin-shell.js';
import { storageLink, ACTIVITY_FILTERS, eventFacts, eventSentence, eventsCsv, eventTone, eventsQuery, filterOf, groupByDay } from './activity-log-text.js';
import { drawHeatmap } from './sign-in-heatmap.js';

const $ = (id) => document.getElementById(id);
const state = { filter: 'all', person: '', days: '30', next: null, events: [], fresh: new Set() };
/** Live mode: how often it asks, and its timer while on. */
const LIVE_SECONDS = 8;
const live = { on: false, timer: null };
const timeFormat = new Intl.DateTimeFormat(undefined, { hour: 'numeric', minute: '2-digit' });
const fullFormat = new Intl.DateTimeFormat(undefined, { dateStyle: 'full', timeStyle: 'medium' });
/** Weekday names in the reader's language, Monday first (2024-01-01 was a Monday). */
const weekdayNames = (style) => Array.from({ length: 7 }, (_, i) => new Intl.DateTimeFormat(undefined, { weekday: style, timeZone: 'UTC' }).format(Date.UTC(2024, 0, 1 + i)));
/** The heatmap is fetched once, the first time the Sign-ins view is shown. */
const heatmap = { drawn: false };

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
  $('live').hidden = false;
  $('live').addEventListener('click', () => setLive(!live.on));
  document.addEventListener('visibilitychange', () => {
    if (live.on && !document.hidden) poll();
  });
  addEventListener('popstate', () => {
    readAddress();
    drawChips();
    $('person').value = state.person;
    $('days').value = state.days;
    load();
  });
  await load();
  // The command palette's "Watch activity live" comes here with ?live=1.
  if (new URLSearchParams(location.search).get('live') === '1') setLive(true);
  if (location.hash === '#heatmap') $('heatmap').scrollIntoView();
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
  showHeatmap();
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
  if (!append) state.fresh = new Set();
  state.next = result.data.next;
  draw();
}

/** Shows the week-by-hour heatmap above the Sign-ins view, and hides it for the others. */
async function showHeatmap() {
  const wanted = state.filter === 'sign_in';
  $('heatmap').hidden = !wanted;
  if (!wanted || heatmap.drawn) return;
  heatmap.drawn = true;
  const result = await api('GET', '/admin/sign-in-hours');
  if (!result.ok) {
    heatmap.drawn = false;
    $('heatmap-body').replaceChildren(h('p', { class: 'meta' }, messageFor(result.error)));
    return;
  }
  drawHeatmap($('heatmap-body'), result.data, { dayNames: weekdayNames('long'), shortNames: weekdayNames('short'), h });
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

/** Turns live mode on or off. */
function setLive(on) {
  live.on = on;
  $('live').setAttribute('aria-pressed', String(on));
  clearInterval(live.timer);
  live.timer = on ? setInterval(poll, LIVE_SECONDS * 1000) : null;
  $('live-status').textContent = on ? `Live: new events appear here as they happen.` : '';
  if (on) poll();
}

/** Asks for events newer than the newest shown (hidden tabs wait), and slides them in. */
async function poll() {
  if (!live.on || document.hidden) return;
  const newest = state.events[0]?.id ?? 0;
  const result = await api('GET', `/admin/events?${eventsQuery({ filter: state.filter, person: state.person, days: state.days, after: newest || null })}`);
  if (!live.on || !result.ok) return;
  const known = new Set(state.events.map((event) => event.id));
  const added = result.data.events.filter((event) => !known.has(event.id));
  const time = new Intl.DateTimeFormat(undefined, { hour: 'numeric', minute: '2-digit', second: '2-digit' }).format(new Date());
  $('live-status').textContent = added.length === 0
    ? `Live: checked at ${time}.`
    : `Live: ${countText(added.length, ['new event', 'new events'])} at ${time}.`;
  if (added.length === 0) return;
  state.fresh = new Set(added.map((event) => event.id));
  state.events = [...added, ...state.events];
  draw();
}

function row(event) {
  const tone = eventTone(event.kind);
  const at = new Date(event.at);
  return h(
    'li',
    { class: `activity-row${tone ? ` ${tone}` : ''}${state.fresh.has(event.id) ? ' fresh' : ''}` },
    h('time', { datetime: event.at, class: 'activity-time' }, Number.isNaN(at.getTime()) ? '' : timeFormat.format(at)),
    h('span', { class: 'activity-dot', 'aria-hidden': 'true' }),
    eventDetails(event, at),
    h('code', { class: 'activity-kind' }, event.kind),
  );
}

/**
 * The sentence, which opens to everything the event recorded: the exact time, each detail field,
 * the item, and buttons to see only what involved the people in it, or to copy it as JSON.
 */
function eventDetails(event, at) {
  const facts = eventFacts(event, Number.isNaN(at.getTime()) ? '' : fullFormat.format(at));
  const people = [event.actor, event.subject].filter((party, index, all) => party?.id && all.findIndex((p) => p?.id === party.id) === index);
  const actions = h('div', { class: 'activity-actions' }, ...people.map((party) => {
    const button = h('button', { type: 'button', class: 'plain small' }, `Only ${party.name || party.email || 'this person'}`);
    button.disabled = state.person === party.id;
    button.addEventListener('click', () => {
      $('person').value = party.id;
      change({ person: party.id });
    });
    return button;
  }));
  const copy = h('button', { type: 'button', class: 'ghost small' }, 'Copy as JSON');
  copy.addEventListener('click', async () => {
    try {
      await navigator.clipboard.writeText(JSON.stringify(event, null, 2));
      copy.textContent = 'Copied';
    } catch {
      copy.textContent = 'Could not copy';
    }
    setTimeout(() => { copy.textContent = 'Copy as JSON'; }, 1600);
  });
  actions.append(copy);
  const storage = storageLink(event);
  if (storage) actions.prepend(h('a', { class: 'button plain small', href: storage }, 'See the connection'));
  return h('details', { class: 'activity-text activity-more' },
    h('summary', {}, eventSentence(event)),
    h('dl', { class: 'activity-facts' }, ...facts.flatMap((fact) => [h('dt', {}, fact.label), h('dd', {}, fact.value)])),
    actions);
}

function download() {
  const blob = new Blob([eventsCsv(state.events)], { type: 'text/csv;charset=utf-8' });
  const link = h('a', { href: URL.createObjectURL(blob), download: `sharecraft-activity-${new Date().toISOString().slice(0, 10)}.csv` });
  document.body.append(link);
  link.click();
  link.remove();
  setTimeout(() => URL.revokeObjectURL(link.href), 1000);
}
