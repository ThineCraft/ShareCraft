// The Admin centre: one layout shared by the administration pages (Overview, People, Groups, Roles, Sites, Connected libraries,
// Templates, Sharing settings, Brand centre, Quarantine, Access requests). On wide screens a left
// column lists the sections with icons; below 800 pixels a "Section" menu (round 1's menu.js)
// takes its place. Each section is shown only to those who may use it; the current one carries
// aria-current="page" and a visible marker. Each page keeps its own address and logic.
//
// Also the search-as-you-type filter header and empty states the directory-like lists share.
//
// Pure and tested: `adminSections`, `filterRows`, `peopleSummary`, `filterStatus`, `passwordCheck`.
// `mountAdminShell` and `listFilter` need a page.

import { api, h } from './common.js';
import { setupMenu } from './menu.js';
import { addShortcut, openShortcutSheet } from './shortcuts.js';

/**
 * Every section, in the order shown. `who`: 'admin' (administrators only), 'brand'
 * (administrators and brand managers) or 'anyone' (every signed-in person: groups they can see,
 * requests for access on items they manage).
 */
export const ADMIN_SECTIONS = Object.freeze([
  { key: 'overview', shortcut: 'o', label: 'Overview', href: '/admin.html', who: 'admin' },
  { key: 'activity', shortcut: 'a', label: 'Activity log', href: '/activity-log.html', who: 'admin' },
  { key: 'people', shortcut: 'p', label: 'People', href: '/people.html', who: 'admin' },
  { key: 'groups', shortcut: 'g', label: 'Groups', href: '/groups.html', who: 'anyone' },
  { key: 'roles', shortcut: 'r', label: 'Roles', href: '/roles.html', who: 'admin' },
  { key: 'sites', shortcut: 's', label: 'Sites', href: '/admin-sites.html', who: 'admin' },
  { key: 'storage', shortcut: 'c', label: 'Connected libraries', href: '/storage.html', who: 'admin' },
  { key: 'templates', shortcut: 't', label: 'Templates', href: '/templates.html', who: 'admin' },
  { key: 'settings', shortcut: 'h', label: 'Sharing settings', href: '/sharing.html', who: 'admin' },
  { key: 'brand', shortcut: 'b', label: 'Brand centre', href: '/brand-centre.html', who: 'brand' },
  { key: 'quarantine', shortcut: 'q', label: 'Quarantine', href: '/quarantine.html', who: 'admin' },
  { key: 'requests', shortcut: 'i', label: 'Access requests', href: '/requests.html', who: 'anyone' },
]);

/**
 * The sections `viewer` ({ is_admin, brand_manager }) may use, in order: administrators see all,
 * brand managers also the Brand centre, everyone Groups and Access requests.
 */
export function adminSections(viewer) {
  const admin = Boolean(viewer?.is_admin);
  const brand = admin || Boolean(viewer?.brand_manager);
  return ADMIN_SECTIONS.filter((section) => section.who === 'anyone' || (section.who === 'brand' ? brand : admin));
}

/** Lower case without accents, so "Zoë" is found by "zoe". */
function fold(text) {
  return String(text ?? '')
    .normalize('NFD')
    .replace(/\p{M}/gu, '')
    .toLocaleLowerCase();
}

/** The value of `field` (a property name, a dotted path like "hub.name", or a function) on `row`. */
function valueOf(row, field) {
  if (typeof field === 'function') return field(row);
  let value = row;
  for (const part of String(field).split('.')) value = value?.[part];
  return value;
}

/**
 * The rows of `rows` that match `query`: every word of the query (ignoring case and accents) must
 * be found in at least one of `fields` (names, dotted paths or functions). An empty query keeps
 * every row. The order is kept; the rows themselves are returned, not copies.
 */
export function filterRows(query, rows, fields) {
  const words = fold(query).split(/\s+/).filter(Boolean);
  const list = Array.isArray(rows) ? rows : [];
  if (words.length === 0) return [...list];
  return list.filter((row) => {
    const texts = fields.map((field) => fold(valueOf(row, field)));
    return words.every((word) => texts.some((text) => text.includes(word)));
  });
}

/** "1 person", "2 groups": `count` with the right one of `[one, many]`. */
export function countText(count, [one, many]) {
  return `${count} ${count === 1 ? one : many}`;
}

/**
 * The line at the top of People: "2 people, 1 administrator", with ", 1 disabled" when some
 * accounts are disabled; "No people yet." for none.
 */
export function peopleSummary(people) {
  const list = Array.isArray(people) ? people : [];
  if (list.length === 0) return 'No people yet.';
  const admins = list.filter((person) => person.is_admin).length;
  const disabled = list.filter((person) => person.disabled).length;
  const parts = [
    countText(list.length, ['person', 'people']),
    admins === 0 ? 'no administrators' : countText(admins, ['administrator', 'administrators']),
  ];
  if (disabled > 0) parts.push(`${disabled} disabled`);
  return parts.join(', ');
}

/**
 * What the filter header says: "5 groups" with no query, "2 of 5 groups" while filtering, and
 * "No groups match “x”." when nothing does.
 */
export function filterStatus(query, shown, total, [one, many]) {
  const text = String(query ?? '').trim();
  if (text === '' || shown === total) return countText(total, [one, many]);
  if (shown === 0) return `No ${many} match “${text}”.`;
  return `${shown} of ${countText(total, [one, many])}`;
}

/** The server's password rule: 10 to 256 characters. */
export const PASSWORD_MIN = 10;
export const PASSWORD_MAX = 256;

/**
 * Whether `password` meets the rule, and a plain sentence for under the field: how many more
 * characters it needs, that it is too long, or that it is long enough.
 */
export function passwordCheck(password) {
  const length = [...String(password ?? '')].length;
  if (length === 0) return { ok: false, text: `At least ${PASSWORD_MIN} characters.` };
  if (length < PASSWORD_MIN) {
    const more = PASSWORD_MIN - length;
    return { ok: false, text: `At least ${PASSWORD_MIN} characters: ${more} more to go.` };
  }
  if (length > PASSWORD_MAX) return { ok: false, text: `At most ${PASSWORD_MAX} characters: ${length - PASSWORD_MAX} too many.` };
  return { ok: true, text: 'Long enough.' };
}

/**
 * Where the keyboard sequence `first` then `second` goes among `sections`: "g" then a section's
 * shortcut letter gives that section's address; anything else gives null.
 */
export function shortcutTarget(first, second, sections = ADMIN_SECTIONS) {
  if (String(first).toLowerCase() !== 'g') return null;
  const letter = String(second).toLowerCase();
  return sections.find((section) => section.shortcut === letter)?.href ?? null;
}

// ---- wiring (needs a page) ----

const SVG = 'http://www.w3.org/2000/svg';

/** Line icons (24 by 24, drawn with the text colour), one per section. */
const ICONS = {
  overview: ['M4 4h7v7H4z', 'M13 4h7v4h-7z', 'M13 10h7v10h-7z', 'M4 13h7v7H4z'],
  activity: ['M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18z', 'M12 7v5l3 2'],
  people: ['M9 11a3 3 0 1 0 0-6 3 3 0 0 0 0 6z', 'M3 20c0-3.3 2.7-6 6-6s6 2.7 6 6', 'M16 5.2a3 3 0 0 1 0 5.6', 'M18 14.3c1.8.8 3 2.7 3 5.7'],
  groups: ['M12 10a2.6 2.6 0 1 0 0-5.2 2.6 2.6 0 0 0 0 5.2z', 'M6 19.5a2.6 2.6 0 1 0 0-5.2 2.6 2.6 0 0 0 0 5.2z', 'M18 19.5a2.6 2.6 0 1 0 0-5.2 2.6 2.6 0 0 0 0 5.2z', 'M10.6 9.8 7.4 14.6M13.4 9.8l3.2 4.8M8.6 17h6.8'],
  roles: ['M12 3l7 3v5c0 4.6-3 8.2-7 10-4-1.8-7-5.4-7-10V6z', 'M9 12l2 2 4-4'],
  sites: ['M4 5h16v14H4z', 'M4 9h16', 'M8 13h4M8 16h7'],
  storage: ['M5 6c0-1.7 3.1-3 7-3s7 1.3 7 3-3.1 3-7 3-7-1.3-7-3z', 'M5 6v12c0 1.7 3.1 3 7 3s7-1.3 7-3V6', 'M5 12c0 1.7 3.1 3 7 3s7-1.3 7-3'],
  templates: ['M4 4h16v6H4z', 'M4 14h7v6H4z', 'M14 14h6v6h-6z'],
  settings: ['M4 7h9M17 7h3', 'M15 5v4', 'M4 17h3M11 17h9', 'M9 15v4'],
  brand: ['M12 3.5s6 6.4 6 10.7a6 6 0 0 1-12 0C6 9.9 12 3.5 12 3.5z', 'M9.5 15a2.5 2.5 0 0 0 2.5 2.5'],
  quarantine: ['M6 11h12v9H6z', 'M9 11V8a3 3 0 0 1 6 0v3', 'M12 14.5v2'],
  requests: ['M4 13l2.2-8h11.6l2.2 8v6H4z', 'M4 13h5l1 2h4l1-2h5'],
};

/** The icon of section `key` as inline SVG, hidden from screen readers. */
export function sectionIcon(key) {
  const icon = document.createElementNS(SVG, 'svg');
  for (const [name, value] of Object.entries({ class: 'admin-icon', viewBox: '0 0 24 24', width: 20, height: 20, 'aria-hidden': 'true', focusable: 'false' })) {
    icon.setAttribute(name, String(value));
  }
  for (const d of ICONS[key] ?? []) {
    const path = document.createElementNS(SVG, 'path');
    path.setAttribute('d', d);
    icon.append(path);
  }
  return icon;
}

/**
 * Fills the page's `#admin-nav` for `me` with the sections they may use, `current` (a key of
 * ADMIN_SECTIONS) marked. `brandManager` (a promise or a boolean) says whether a person who is not
 * an administrator manages the brand; without it, it is asked of the server. Returns a promise of
 * the sections shown.
 */
export async function mountAdminShell({ me, current, brandManager } = {}) {
  const nav = document.getElementById('admin-nav');
  if (!nav) return [];
  const draw = (viewer) => {
    const sections = adminSections(viewer);
    // A page the person cannot use still shows where they are, so they can find their way out.
    const here = ADMIN_SECTIONS.find((section) => section.key === current);
    const shown = here && !sections.includes(here) ? ADMIN_SECTIONS.filter((s) => s === here || sections.includes(s)) : sections;
    renderNav(nav, shown, current);
    setupShortcuts(shown);
    return shown;
  };
  if (me?.is_admin) {
    const shown = draw({ is_admin: true, brand_manager: true });
    // The Overview fetches the figures itself and hands them over (updateBadges).
    if (current !== 'overview') showBadges(nav);
    return shown;
  }
  let shown = draw({ is_admin: false, brand_manager: false });
  let manages = brandManager;
  if (manages === undefined) manages = api('GET', '/brand').then((result) => Boolean(result.ok && result.data?.can_manage));
  try {
    if (await manages) shown = draw({ is_admin: false, brand_manager: true });
  } catch {
    // without the answer the Brand centre link stays out; the page itself still works
  }
  return shown;
}

/**
 * The counts shown beside sections in the nav, from the overview's figures and its attention
 * items: { overview, quarantine, requests, storage }, each { count, tone, label } or absent for none.
 */
export function navBadges(overview, attention = []) {
  const badges = {};
  const urgent = attention.filter((item) => item.tone !== 'info');
  if (urgent.length > 0) {
    badges.overview = { count: urgent.length, tone: urgent.some((item) => item.tone === 'stop') ? 'stop' : 'warn', label: countText(urgent.length, ['thing needs', 'things need']) + ' attention' };
  }
  const held = Number(overview?.quarantine) || 0;
  if (held > 0) badges.quarantine = { count: held, tone: 'stop', label: countText(held, ['file', 'files']) + ' held' };
  const failing = Number(overview?.sources?.failing) || 0;
  const slowed = Number(overview?.sources?.waiting) || 0;
  if (failing > 0) badges.storage = { count: failing, tone: 'stop', label: countText(failing, ['library', 'libraries']) + ' not in step' };
  else if (slowed > 0) badges.storage = { count: slowed, tone: 'warn', label: countText(slowed, ['library waits', 'libraries wait']) + ' on storage' };
  const secrets = Array.isArray(overview?.secrets) ? overview.secrets : [];
  if (secrets.length > 0) {
    const expired = secrets.some((secret) => secret.status === 'expired');
    badges.settings = { count: secrets.length, tone: expired ? 'stop' : 'warn', label: countText(secrets.length, expired ? ['Microsoft 365 secret has run out', 'Microsoft 365 secrets have run out or soon will'] : ['Microsoft 365 secret runs out soon', 'Microsoft 365 secrets run out soon']) };
  }
  const waiting = Number(overview?.requests_open) || 0;
  if (waiting > 0) badges.requests = { count: waiting, tone: 'warn', label: countText(waiting, ['request', 'requests']) + ' waiting' };
  return badges;
}

/** How long the nav's counts are kept before they are asked for again. */
const BADGE_SECONDS = 60;
const BADGE_KEY = 'sharecraft.admin.overview';

/** Keeps the overview's figures for the nav's counts (the Overview page has just fetched them). */
export function rememberOverview(data) {
  try {
    sessionStorage.setItem(BADGE_KEY, JSON.stringify({ at: Date.now(), data }));
  } catch {
    // storage may be off; the nav then asks the server itself
  }
}

/** Shows the nav's counts from data, the overview's figures just fetched, and keeps them. */
export async function updateBadges(data) {
  rememberOverview(data);
  const nav = document.getElementById('admin-nav');
  if (nav) await showBadges(nav);
}

/** Asks the server for the nav's counts again, after a change that may alter them. */
export async function refreshBadges() {
  try {
    sessionStorage.removeItem(BADGE_KEY);
  } catch {
    // nothing kept
  }
  const nav = document.getElementById('admin-nav');
  if (nav) await showBadges(nav);
}

async function showBadges(nav) {
  let data = null;
  try {
    const kept = JSON.parse(sessionStorage.getItem(BADGE_KEY) ?? 'null');
    if (kept && Date.now() - kept.at < BADGE_SECONDS * 1000) data = kept.data;
  } catch {
    // ignore unreadable storage
  }
  if (!data) {
    const result = await api('GET', '/admin/overview');
    if (!result.ok) return;
    data = result.data;
    rememberOverview(data);
  }
  const { attentionItems } = await import('./admin-insights.js');
  const badges = navBadges(data, attentionItems(data));
  for (const link of nav.querySelectorAll('.admin-link[data-section]')) {
    link.querySelector('.admin-badge')?.remove();
    const badge = badges[link.dataset.section];
    if (!badge) continue;
    link.append(h('span', { class: `admin-badge ${badge.tone}`, title: badge.label },
      h('span', { 'aria-hidden': 'true' }, String(badge.count > 99 ? '99+' : badge.count)),
      h('span', { class: 'visually-hidden' }, `, ${badge.label}`)));
  }
}

function renderNav(nav, sections, current) {
  const title = h('p', { id: 'admin-title', class: 'admin-title' }, 'Admin centre');
  nav.setAttribute('aria-labelledby', 'admin-title');
  const link = (section, menu) => {
    const attributes = { href: section.href, class: 'admin-link', 'data-section': section.key };
    if (menu) attributes.role = 'menuitem';
    if (section.key === current) attributes['aria-current'] = 'page';
    if (!menu) attributes.title = `${section.label} (G then ${section.shortcut.toUpperCase()})`;
    return h('a', attributes, sectionIcon(section.key), h('span', { class: 'admin-label' }, section.label));
  };
  const list = h('ul', { class: 'admin-nav-list' }, ...sections.map((section) => h('li', {}, link(section, false))));
  // Wide screens: the column can fold down to its icons, and stays as left.
  const collapsed = readCollapsed();
  const fold = h('button', { type: 'button', class: 'ghost small admin-fold', 'aria-pressed': String(collapsed), 'aria-label': 'Show icons only' },
    h('span', { class: 'admin-fold-mark', 'aria-hidden': 'true' }, '«'), h('span', { class: 'admin-label' }, 'Icons only'));
  const keysButton = h('button', { type: 'button', class: 'ghost small admin-keys' },
    h('span', { class: 'admin-fold-mark', 'aria-hidden': 'true' }, '?'), h('span', { class: 'admin-label' }, 'Keyboard shortcuts'));
  keysButton.addEventListener('click', () => openShortcutSheet());
  const applyFold = (on) => {
    nav.closest('.admin-layout')?.classList.toggle('nav-folded', on);
    fold.setAttribute('aria-pressed', String(on));
  };
  applyFold(collapsed);
  fold.addEventListener('click', () => {
    const on = fold.getAttribute('aria-pressed') !== 'true';
    applyFold(on);
    try {
      localStorage.setItem(FOLD_KEY, on ? '1' : '');
    } catch {
      // not kept; it still folds for this page
    }
  });
  const tools = h('div', { class: 'admin-nav-tools' }, fold, keysButton);

  // Narrow screens: one button naming the current section, opening the same links as a menu.
  const here = sections.find((section) => section.key === current);
  const button = h(
    'button',
    { type: 'button', id: 'admin-section-button', class: 'plain admin-section-button' },
    h('span', { class: 'admin-section-label' }, 'Section:'),
    ' ',
    h('span', { class: 'admin-section-name' }, here?.label ?? 'Choose'),
    h('span', { class: 'admin-caret', 'aria-hidden': 'true' }, '▾'),
  );
  const menu = h(
    'ul',
    { id: 'admin-section-menu', class: 'menu end admin-section-menu', 'aria-label': 'Admin centre sections' },
    ...sections.map((section) => h('li', { role: 'none' }, link(section, true))),
  );
  const wrap = h('div', { class: 'menu-wrap admin-section-wrap' }, button, menu);
  nav.replaceChildren(title, list, tools, wrap);
  setupMenu(button, menu);
}

const FOLD_KEY = 'sharecraft.admin.folded';

function readCollapsed() {
  try {
    return localStorage.getItem(FOLD_KEY) === '1';
  } catch {
    return false;
  }
}

/** Keyboard: "g" then a section's letter goes there (listed on the "?" sheet). Set up once a page. */
let shortcutsSections = null;
function setupShortcuts(sections) {
  const first = shortcutsSections === null;
  shortcutsSections = sections;
  if (!first || typeof document === 'undefined') return;
  // The key pressed before this one, and when: "g" opens a 1.5-second window for the letter.
  const last = { key: '', at: 0, previous: '', previousAt: 0 };
  document.addEventListener('keydown', (event) => {
    Object.assign(last, { previous: last.key, previousAt: last.at, key: String(event.key).toLowerCase(), at: Date.now() });
  }, true);
  for (const section of ADMIN_SECTIONS) {
    addShortcut({
      keys: [section.shortcut],
      display: [`G ${section.shortcut.toUpperCase()}`],
      label: `Go to ${section.label}`,
      scope: 'admin',
      shown: () => shortcutsSections.includes(section),
      when: () => shortcutsSections.includes(section) && shortcutTarget(last.previous, section.shortcut, shortcutsSections) !== null && last.at - last.previousAt < 1500,
      run: () => {
        location.assign(section.href);
      },
    });
  }
}
/**
 * A search-as-you-type header for a list: a labelled search field and a count ("2 of 5 groups"),
 * and an empty state after `list` (`empty` when there are none at all; "No groups match …" with
 * Clear the search when the search hides them all). `set(entries)` gives the entries as
 * `{ row, element }`; matching elements are put back in `list` in order, so alternating shading
 * stays right. `fields` are as for filterRows, applied to each entry's row. Escape in the field
 * clears it. Returns `{ element, input, set, refresh, clear }`; put `element` before `list`.
 */
export function listFilter({ id, label, nouns, fields, list, empty }) {
  const input = h('input', { type: 'search', id, autocomplete: 'off', spellcheck: 'false', enterkeyhint: 'search' });
  const count = h('p', { class: 'filter-count', role: 'status' });
  const element = h(
    'div',
    { class: 'list-filter', role: 'search' },
    h('div', { class: 'field' }, h('label', { for: id }, label), input),
    count,
  );
  const emptyText = h('p', {});
  const clearButton = h('button', { type: 'button', class: 'plain' }, 'Clear the search');
  const emptyBox = h('div', { class: 'empty-state', hidden: true }, emptyText, clearButton);
  list.after(emptyBox);
  let entries = [];
  const refresh = () => {
    const query = input.value;
    const shown = filterRows(query, entries, fields.map((field) => (entry) => valueOf(entry.row, field)));
    list.replaceChildren(...shown.map((entry) => entry.element));
    count.textContent = entries.length === 0 ? '' : filterStatus(query, shown.length, entries.length, nouns);
    // With nothing found the empty state below says so; the count is then only heard, not seen twice.
    count.classList.toggle('visually-hidden', entries.length > 0 && shown.length === 0);
    const none = entries.length === 0;
    emptyBox.hidden = shown.length > 0;
    emptyBox.classList.toggle('searching', !none);
    emptyText.textContent = none ? empty : filterStatus(query, 0, entries.length, nouns);
    clearButton.hidden = none;
    list.hidden = shown.length === 0;
    element.hidden = none;
  };
  const clear = () => {
    input.value = '';
    refresh();
    input.focus();
  };
  input.addEventListener('input', refresh);
  input.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && input.value !== '') {
      event.preventDefault();
      clear();
    }
  });
  clearButton.addEventListener('click', clear);
  return {
    element,
    input,
    refresh,
    clear,
    set(next) {
      entries = Array.isArray(next) ? next : [];
      refresh();
    },
  };
}
