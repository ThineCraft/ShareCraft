// The organisation's settings, for administrators: whether links for anyone may be made and
// used and how long one may last; the default language and time zone; and the global
// navigation shown on every page. The server decides; refusals are shown as sentences.

import {
  api,
  confirmDialog,
  formatDate,
  fillSelect,
  h,
  megabytesText,
  parseMegabytes,
  parseTypeList,
  typeListText,
  languageChoices,
  messageFor,
  organisationChrome,
  requireMe,
  setupTopbar,
  showMessage,
  timeZoneChoices,
} from './common.js';
import { mountAdminShell } from './admin-shell.js';
import { changedLine, lastChanges, SETTING_SECTIONS } from './settings-history.js';
import { libraryNames, rootUsers, storageSummary } from './storage-view.js';
import { navigationBody, navigationEditor, placePicker } from './navigation.js';
import { validSharePath } from './source-panel.js';
import { LOGIN_HELP, loginErrorText, loginRows, loginServers, removeLoginQuestion, runsAsLoginLine } from './share-logins.js';
import {
  APPROVE_AGAIN_NOTE,
  GRANT_HELP,
  GRANT_WHO,
  SECRET_NOTE,
  SETUP_STEPS,
  SETUP_WARNING,
  SIGNIN_UNVERIFIED,
  SIGNIN_WHO,
  checkText,
  connectedText,
  dateParts,
  expiryOf,
  LOST_TOUCH,
  grantApproved,
  grantBody,
  setupBody,
  ACCESS_WRITE_NOTE,
  graphExplorerRequest,
  libraryRows,
  microsoftErrorText,
  needsGrant,
  organisationOf,
  pollDelay,
  pollGivesUp,
  removeTenantQuestion,
  setUpByText,
  signinPanel,
  signinStartErrorText,
  signinView,
  SETUP_COMMAND_INTRO,
  SIGNIN_START_PENDING,
  NOT_HTTPS_NOTICE,
  OPEN_SIGNIN_LINK,
  originAllowsMicrosoftSignin,
  publishingLine,
  publishSecondsLeft,
  SETUP_ONE_LINE_NOTE,
  SETUP_POLICY_NOTE,
  SETUP_SAVED_LINES,
  setupClientOrganisation,
  setupCommandView,
  tenantRows,
  validClientId,
  withdrawQuestion,
} from './sharepoint.js';

const $ = (id) => document.getElementById(id);
const error = $('error');
const status = $('status');

let me;
try {
  me = await requireMe();
} catch (err) {
  status.textContent = err.message;
  throw err;
}
setupTopbar(me, error);
mountAdminShell({ me, current: 'settings' });
await organisationChrome();

let globalEditor = null;
let regional = null;
let scanner = null; // the scanner settings as the server last answered them

// ---- S3 storage state and wording (declared before the first call that can reach it) ----

let s3Answer = null; // the S3 settings as the server last answered them: endpoints and in_use
/** Every connected library (GET /api/admin/sources), to say which use each approved storage. */
let connectedRows = [];
let sharesAnswer = null; // the file-share settings as the server last answered them
let m365Answer = null; // the Microsoft 365 tenants and approved libraries as the server last answered them
let m365Editing = null; // the tenant whose secret is being replaced, or null when adding
let m365Grant = null; // what "Check" under the grant request asks again
// The sign-in run this page shows. Nothing secret is kept: the address of the Microsoft sign-in is
// shown only as a link when the browser refused the tab, and is never stored.
let signinRun = null; // {id, purpose, organisation, openUrl: string | null}
let signinLast = null; // the last status answer for that run
let signinTimer = null; // the next poll
let signinBusy = false; // a start is being answered, or a run is waiting or working
let publishTimer = null; // the one-second tick of the ShareCraft Setup publishing countdown
let signinShown = null; // the kind of panel on show, so that focus moves only when it changes
let signinDismissed = null; // a finished run the administrator closed
let signinPolling = false; // whether a run is being followed (the timers rest while the page is hidden)
let signinPollSeq = 0; // each poll takes a number; an answer with an old number is ignored
let signinFailures = 0; // polls that failed in a row
let signinFailSince = null; // when the failures began
let signinArranged = null; // whether sign-in was available when "Set it up by hand" is arranged for this page load
let cmdRun = null; // the setup command on show: {expiresAt, state}
let cmdTimer = null; // the next poll of its state
let cmdClock = null; // the tick that keeps its minutes right
let cmdSeq = 0; // each poll takes a number; an answer with an old number is ignored
let cmdFailures = 0;
let cmdFailSince = null;
let cmdPolling = false; // whether it is being followed (the timers rest while the page is hidden)
/** Where the panel sits for each purpose: under the card, the connections table or the refusal. */
const PANEL_HOSTS = { setup: 'm365-setup-panel-host', renew: 'm365-renew-panel-host', grant: 'm365-grant-panel-host' };
const SIGNIN_POLL_MS = 3000;
const SIGNIN_TICK_MS = 15000;

// Whether Microsoft can send a sign-in back to this page (D121), and the wait for a new ShareCraft Setup (D122).
const ORIGIN_OK = originAllowsMicrosoftSignin(location.origin);

/** Seconds until a brand-new ShareCraft Setup is published at Microsoft (D122); 0 when there is nothing to wait for. */
const publishLeft = () => publishSecondsLeft(m365Answer?.setup_client?.registered_at ?? null);
const MIB = 1024 * 1024;

/** The sentence for each reason the server gives for an endpoint, in plain words. */
const S3_REASON = {
  empty: 'Fill in this field.',
  not_https: 'Use an https address.',
  has_path: 'Give the address without a path.',
  has_query: 'Give the address without a query.',
  has_credentials: 'Leave user names and passwords out of the address.',
  bad_host: 'The address needs a host name.',
  address_literal: 'Use a host name, not an IP address.',
  bad_port: 'The port is not one S3 storage uses.',
  bad_region: 'The region is not valid.',
  bad_name: 'The name is not valid.',
  name_taken: 'Another storage already has this name.',
  too_many: 'There are too many storage entries.',
  bad_range: 'A private range is not valid. Write it like 10.0.0.0/8.',
  reserved: 'That range cannot be allowed.',
  unknown_field: 'That is not a field ShareCraft knows.',
  bad_path_style: 'Choose path style or virtual-hosted style.',
};
/** The field each entry reason is shown beside. */
const S3_FIELD = {
  bad_name: 'name',
  name_taken: 'name',
  not_https: 'url',
  has_path: 'url',
  has_query: 'url',
  has_credentials: 'url',
  bad_host: 'url',
  address_literal: 'url',
  bad_port: 'url',
  bad_region: 'region',
  bad_path_style: 'style',
  bad_range: 'allow',
  reserved: 'allow',
};
const S3_FIELDS = ['name', 'url', 'region', 'style', 'allow'];


// The four tabs. The hash names the tab (#general, #safety, #storage, #navigation) or an element
// inside a panel (#m365, #s3, ...): that panel is shown and the element scrolled to. Panels are only
// hidden, never removed, so every field keeps what was typed in it when another tab is chosen.
const TAB_NAMES = ['general', 'safety', 'storage', 'navigation'];
const tabList = $('settings-tabs');
const tabButtons = [...tabList.querySelectorAll('[role=tab]')];

function hashTarget() {
  let id = '';
  try {
    id = decodeURIComponent(location.hash.slice(1));
  } catch {
    return { tab: 'general', element: null };
  }
  if (TAB_NAMES.includes(id)) return { tab: id, element: null };
  const element = id ? document.getElementById(id) : null;
  const panel = element?.closest('[role=tabpanel]');
  return panel ? { tab: panel.id.replace(/^panel-/, ''), element } : { tab: 'general', element: null };
}

function selectTab(name) {
  for (const button of tabButtons) {
    const on = button.dataset.tab === name;
    button.setAttribute('aria-selected', String(on));
    button.tabIndex = on ? 0 : -1;
    $(button.getAttribute('aria-controls')).hidden = !on;
    if (on) button.scrollIntoView?.({ block: 'nearest', inline: 'nearest' });
  }
}

/** Shows the tab the hash asks for; with `scroll`, brings an element the hash names into view. */
function applyHash(scroll = false) {
  const { tab, element } = hashTarget();
  selectTab(tab);
  if (scroll && element && !element.hidden) {
    element.scrollIntoView?.({ block: 'start' });
    markArrival(element);
  }
}

/**
 * Marks for a moment what the address led to (a setting found in the palette, a link from the
 * Overview), so the eye lands on it: its field, check box or section glows once.
 */
function markArrival(element) {
  const target = element.closest('.field, label.check, section') ?? element;
  target.classList.remove('arrived');
  void target.offsetWidth; // restart the animation when the same setting is asked for again
  target.classList.add('arrived');
  // A timer, not animationend: with reduced motion there is no animation, only an outline.
  setTimeout(() => target.classList.remove('arrived'), 2000);
}

function chooseTab(name) {
  if (location.hash === `#${name}`) applyHash();
  else location.hash = name; // a new history entry, so Back returns to the tab before
}

tabList.addEventListener('click', (event) => {
  const button = event.target.closest('[role=tab]');
  if (button) chooseTab(button.dataset.tab);
});
tabList.addEventListener('keydown', (event) => {
  const at = tabButtons.indexOf(event.target.closest('[role=tab]'));
  if (at < 0) return;
  const last = tabButtons.length - 1;
  const to = { ArrowLeft: at === 0 ? last : at - 1, ArrowRight: at === last ? 0 : at + 1, Home: 0, End: last }[event.key];
  if (to === undefined) return;
  event.preventDefault();
  tabButtons[to].focus();
  chooseTab(tabButtons[to].dataset.tab);
});
addEventListener('hashchange', () => applyHash(true));
applyHash();

if (!me.is_admin) {
  status.textContent = 'Only administrators can change the organisation settings.';
} else {
  tabList.hidden = false;
  const result = await api('GET', '/settings/sharing');
  if (result.ok) {
    show(result.data);
    $('settings').hidden = false;
    $('sharing-heading').hidden = false;
  } else {
    showMessage(error, messageFor(result.error));
  }
  await showRegional();
  await showMicrosoftSignin();
  await showFiles();
  await showScanner();
  await showS3Storage();
  await showShares();
  await showMicrosoft365();
  await showGlobal();
  await showConnectedSummary();
  applyHash(true); // sections appear as they load: an element the hash names can be scrolled to now
  await showHistory();
  // After any save, the lines catch up (the saves themselves stay as they are).
  document.addEventListener('submit', () => setTimeout(showHistory, 800));
  $('save-global')?.addEventListener('click', () => setTimeout(showHistory, 800));
}

/** Under each heading: who last changed what it holds, and when, with a link to the history. */
async function showHistory() {
  const result = await api('GET', '/admin/events?kinds=setting.&limit=200');
  if (!result.ok) return;
  const changes = lastChanges(result.data.events);
  for (const section of SETTING_SECTIONS) {
    const heading = $(section.heading);
    if (!heading) continue;
    heading.parentElement.querySelector(`.changed-by[data-for="${section.heading}"]`)?.remove();
    const line = changedLine(changes, section.keys);
    if (!line) continue;
    heading.after(h('p', { class: 'changed-by', 'data-for': section.heading }, line, ' · ', h('a', { href: '/activity-log.html?filter=settings' }, 'History')));
  }
}

function show(settings) {
  $('anyone-links').checked = settings.anyone_links;
  $('max-days').value = String(settings.anyone_link_max_days);
  $('desktop-sync').checked = settings.desktop_sync !== false;
  $('desktop-installer-url').value = settings.desktop_installer_url || '';
}

function note(text, isError) {
  error.classList.toggle('ok', !isError);
  showMessage(error, text);
}

/** Shows `text` in the message paragraph `id`; `ok` for a confirmation rather than a refusal. */
function noteIn(id, text, ok = false) {
  $(id).classList.toggle('ok', ok);
  showMessage($(id), text);
}

$('settings').addEventListener('submit', async (event) => {
  event.preventDefault();
  const typed = $('max-days').value.trim();
  const days = /^[0-9]{1,3}$/.test(typed) ? Number(typed) : 0;
  if (days < 1 || days > 365) return note('Enter a whole number of days from 1 to 365.', true);
  const installer = $('desktop-installer-url').value.trim();
  if (installer && (!installer.startsWith('https://') || installer.length > 500)) {
    return note('The installer address must start with https:// and be at most 500 characters, or be left blank.', true);
  }
  const result = await api('PUT', '/settings/sharing', {
    anyone_links: $('anyone-links').checked,
    anyone_link_max_days: days,
    desktop_sync: $('desktop-sync').checked,
    desktop_installer_url: installer,
  });
  if (result.ok) show(result.data);
  note(result.ok ? 'Saved.' : messageFor(result.error), !result.ok);
});

// ---- the organisation's default language and time zone ----

function showDefaults(defaults) {
  regional = defaults;
  fillSelect($('default-language'), languageChoices(defaults.default_language), defaults.default_language);
  fillSelect($('default-zone'), timeZoneChoices(defaults.default_time_zone), defaults.default_time_zone);
}

async function showRegional() {
  const result = await api('GET', '/settings/regional');
  if (!result.ok) return noteIn('regional-msg', messageFor(result.error));
  showDefaults(result.data);
  $('regional').hidden = false;
}

$('regional-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  noteIn('regional-msg', '');
  const change = {};
  if ($('default-language').value !== regional?.default_language) change.default_language = $('default-language').value;
  if ($('default-zone').value !== regional?.default_time_zone) change.default_time_zone = $('default-zone').value;
  if (Object.keys(change).length === 0) return noteIn('regional-msg', 'Nothing has changed.', true);
  const result = await api('PUT', '/settings/regional', change);
  if (!result.ok) return noteIn('regional-msg', messageFor(result.error));
  showDefaults(result.data);
  await organisationChrome();
  noteIn('regional-msg', 'Saved.', true);
});

// ---- the global navigation ----

/** The sites, for links in the global bar: `[{id, name, kind}]`. */
async function sites() {
  const result = await api('GET', '/sites');
  return result.ok ? result.data.map((site) => ({ id: site.id, name: site.name, kind: 'site' })) : [];
}

async function showGlobal() {
  const [answer, groups] = await Promise.all([api('GET', '/navigation?edit=1'), api('GET', '/groups')]);
  if (!answer.ok) return noteIn('global-msg', messageFor(answer.error));
  globalEditor = navigationEditor({
    items: answer.data.items,
    groups: groups.ok ? groups.data : [],
    picker: placePicker({ first: sites, label: 'Site, library or folder' }),
    label: 'Links of the global navigation',
  });
  $('global-editor').replaceChildren(globalEditor.element);
  $('global').hidden = false;
}

$('save-global').addEventListener('click', async () => {
  noteIn('global-msg', '');
  if (!globalEditor) return;
  const body = navigationBody({ automatic: false, items: globalEditor.items() });
  if (body.error) return noteIn('global-msg', body.error);
  const result = await api('PUT', '/navigation', body);
  if (!result.ok) return noteIn('global-msg', messageFor(result.error));
  await organisationChrome();
  noteIn('global-msg', 'The global navigation was saved.', true);
});

// ---- file types blocked everywhere ----

function showBlocked(types) {
  $('blocked-types').value = typeListText(types);
  $('blocked-list').replaceChildren(...types.map((type) => h('li', {}, type)));
  $('blocked-list').hidden = types.length === 0;
}

async function showFiles() {
  const result = await api('GET', '/settings/files');
  if (!result.ok) return noteIn('files-msg', messageFor(result.error));
  showBlocked(result.data.blocked_file_types);
  $('files').hidden = false;
}

$('files-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  noteIn('files-msg', '');
  const typed = parseTypeList($('blocked-types').value);
  if (typed.error) return noteIn('files-msg', typed.error);
  const result = await api('PUT', '/settings/files', { blocked_file_types: typed.types });
  if (!result.ok) return noteIn('files-msg', messageFor(result.error));
  showBlocked(result.data.blocked_file_types);
  noteIn('files-msg', 'Saved. It applies to every new upload, copy, move and rename at once.', true);
});

// ---- the malware scanner ----

function showScannerSettings(settings) {
  scanner = settings;
  $('scanner-url').value = settings.scanner_url;
  $('scanner-timeout').value = String(settings.scanner_timeout_seconds);
  $('scanner-max').value = megabytesText(settings.scanner_max_bytes);
  $('scanner-unavailable').value = settings.scanner_unavailable;
  $('scanner-too-large').value = settings.scanner_too_large;
}

async function showScanner() {
  const result = await api('GET', '/settings/scanner');
  if (!result.ok) return noteIn('scanner-msg', messageFor(result.error));
  showScannerSettings(result.data);
  $('scanner').hidden = false;
}

/** What the server said when it asked the scanner (the settings are kept either way). */
function testAnswer(answer) {
  if (!answer.ok) {
    return { text: `Saved, but the scanner did not answer: ${answer.error}. New files wait until it does.`, ok: false };
  }
  if (!answer.settings?.scanner_url) return { text: 'Saved. There is no scanner, so new files are available at once.', ok: true };
  return { text: `Saved. The scanner answered${answer.server ? ` (${answer.server})` : ''}.`, ok: true };
}

/** Sends `change` and shows the scanner's answer. */
async function sendScanner(change) {
  noteIn('scanner-msg', 'Asking the scanner…', true);
  const result = await api('PUT', '/settings/scanner', change);
  if (!result.ok) return noteIn('scanner-msg', messageFor(result.error));
  if (result.data.settings) showScannerSettings(result.data.settings);
  const told = testAnswer(result.data);
  noteIn('scanner-msg', told.text, told.ok);
}

$('scanner-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const typed = $('scanner-timeout').value.trim();
  const seconds = /^[0-9]{1,4}$/.test(typed) ? Number(typed) : 0;
  if (seconds < 5 || seconds > 3600) return noteIn('scanner-msg', 'Enter the wait as a whole number of seconds from 5 to 3600.');
  const largest = parseMegabytes($('scanner-max').value);
  if (largest.error || largest.bytes === null) {
    return noteIn('scanner-msg', 'Enter the largest file the scanner takes as a number of megabytes.');
  }
  const wanted = {
    scanner_url: $('scanner-url').value.trim(),
    scanner_timeout_seconds: seconds,
    scanner_max_bytes: largest.bytes,
    scanner_unavailable: $('scanner-unavailable').value,
    scanner_too_large: $('scanner-too-large').value,
  };
  const change = {};
  for (const [key, value] of Object.entries(wanted)) if (value !== scanner?.[key]) change[key] = value;
  if (Object.keys(change).length === 0) return noteIn('scanner-msg', 'Nothing has changed.', true);
  await sendScanner(change);
});

// Test asks the scanner again at the address as saved; nothing typed but unsaved is sent.
$('scanner-test').addEventListener('click', async () => {
  if (!scanner) return;
  if (!scanner.scanner_url) return noteIn('scanner-msg', 'There is no scanner to test. Enter its address and save first.');
  await sendScanner({ scanner_url: scanner.scanner_url });
});

// ---- S3 storage ----



function clearS3Errors() {
  for (const field of S3_FIELDS) showMessage($(`s3-err-${field}`), '');
}

function showS3Rows(answer) {
  const rows = answer.endpoints.map((endpoint, index) =>
    h(
      'tr',
      {},
      h('th', { scope: 'row' }, endpoint.name),
      h('td', {}, endpoint.url),
      h('td', {}, endpoint.region),
      h('td', {}, endpoint.path_style ? 'Path style' : 'Virtual-hosted style'),
      h('td', {}, endpoint.allow.length > 0 ? endpoint.allow.join(', ') : 'None'),
      h('td', {}, (answer.in_use?.[endpoint.name] ?? 0) > 0 ? h('a', { href: '/storage.html?show=s3' }, String(answer.in_use[endpoint.name])) : '0'),
      h(
        'td',
        {},
        h('button', { type: 'button', class: 'plain', 'data-index': String(index), 'aria-label': `Remove ${endpoint.name}` }, 'Remove'),
      ),
    ),
  );
  $('s3-rows').replaceChildren(...rows);
  $('s3-none').hidden = answer.endpoints.length > 0;
}

async function showS3Storage() {
  const result = await api('GET', '/settings/s3');
  if (!result.ok) return showMessage(error, messageFor(result.error));
  s3Answer = result.data;
  showS3Rows(s3Answer);
  $('s3').hidden = false;
}

/** A refused endpoint: its reason beside the field it concerns, or in the form's message. */
function s3Refused(result, newIndex) {
  if (result.error !== 'invalid_s3_endpoint') return noteIn('s3-msg', messageFor(result.error));
  const { entry, reason } = result.data ?? {};
  const text = S3_REASON[reason] ?? 'The storage was not saved. Check the entry and try again.';
  const field = entry === newIndex ? S3_FIELD[reason] : undefined;
  if (field) {
    showMessage($(`s3-err-${field}`), text);
    return $(`s3-${field}`).focus();
  }
  const where = typeof entry === 'number' && entry !== newIndex ? `Storage ${entry + 1}: ` : '';
  return noteIn('s3-msg', `${where}${text}`);
}

/** Saves the whole list of endpoints the server keeps; `newIndex` names the entry being added. */
async function sendS3(endpoints, newIndex, done) {
  const result = await api('PUT', '/settings/s3', { endpoints });
  if (!result.ok) return s3Refused(result, newIndex);
  s3Answer = result.data;
  showS3Rows(s3Answer);
  noteIn('s3-msg', done, true);
}

$('s3-add').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (!s3Answer) return;
  clearS3Errors();
  noteIn('s3-msg', '');
  const entry = {
    name: $('s3-name').value.trim(),
    url: $('s3-url').value.trim(),
    region: $('s3-region').value.trim(),
    path_style: $('s3-style').value === 'path',
    allow: $('s3-allow')
      .value.split(',')
      .map((range) => range.trim())
      .filter((range) => range !== ''),
  };
  const endpoints = [...s3Answer.endpoints, entry];
  await sendS3(endpoints, s3Answer.endpoints.length, 'Added. Libraries can connect to it now.');
  if (s3Answer.endpoints.length === endpoints.length) {
    $('s3-name').value = '';
    $('s3-url').value = '';
    $('s3-region').value = '';
    $('s3-style').value = 'path';
    $('s3-allow').value = '';
  }
});

$('s3-rows').addEventListener('click', async (event) => {
  const button = event.target.closest('button[data-index]');
  if (!button || !s3Answer) return;
  const index = Number(button.dataset.index);
  const endpoint = s3Answer.endpoints[index];
  if (!endpoint) return;
  const users = s3Answer.in_use?.[endpoint.name] ?? 0;
  const sure = await confirmDialog(
    users > 0
      ? `Remove ${endpoint.name}? ${users} ${users === 1 ? 'library reads' : 'libraries read'} from it, and their reads stop at once.`
      : `Remove ${endpoint.name}?`,
    'Remove storage',
  );
  if (!sure) return button.focus();
  noteIn('s3-msg', '');
  await sendS3(
    s3Answer.endpoints.filter((_, position) => position !== index),
    -1,
    `Removed ${endpoint.name}.`,
  );
});

// ---- file shares ----

/** The sentence for a refused folder: the server's own words, then what to do about it. */
function shareRefusal(result) {
  if (result.error === 'share_not_approved') {
    return 'That folder holds, or is inside, the folder ShareCraft keeps its own data in, so it cannot be approved.';
  }
  if (result.error === 'invalid_share_path') {
    return typeof result.data?.message === 'string' ? result.data.message : 'That is not a folder path ShareCraft can use.';
  }
  if (result.error === 'invalid_request') return 'Check the values: the cache is at least 256 MB, a listing 30 to 3600 seconds, and the file count at least 1.';
  return messageFor(result.error);
}

function showShareSettings(answer) {
  sharesAnswer = answer;
  const roots = Array.isArray(answer.roots) ? answer.roots : [];
  $('shares-roots').replaceChildren(
    ...roots.map((root, index) =>
      h(
        'li',
        {},
        h('span', { class: 'root-text' }, h('span', {}, root), usedLine(rootUsers(root, connectedRows), 'share')),
        h('button', { type: 'button', class: 'plain', 'data-index': String(index), 'aria-label': `Remove ${root}` }, 'Remove'),
      ),
    ),
  );
  $('shares-roots').hidden = roots.length === 0;
  $('shares-none').hidden = roots.length > 0;
  $('shares-runs-as-name').textContent = answer.runs_as ? `: ${answer.runs_as}` : '';
  showLogins(answer);
  const used = Number(answer.cache?.bytes);
  $('shares-cache-use').textContent = Number.isFinite(used) ? `The cache holds ${megabytesText(used)} MB now.` : '';
  $('shares-cache').value = megabytesText(answer.cache_max_bytes);
  $('shares-list-seconds').value = String(answer.list_seconds ?? '');
  $('shares-max-files').value = String(answer.max_files ?? '');
}

async function showShares() {
  const result = await api('GET', '/settings/shares');
  if (!result.ok) return showMessage(error, messageFor(result.error));
  showShareSettings(result.data);
  $('shares').hidden = false;
}

/** Sends the whole list of approved folders; the server accepts all of it or none. */
async function sendRoots(roots, done) {
  const result = await api('PUT', '/settings/shares', { roots });
  if (!result.ok) {
    noteIn('shares-msg', '');
    return result;
  }
  showShareSettings(result.data);
  noteIn('shares-msg', done, true);
  return result;
}

$('shares-add').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (!sharesAnswer) return;
  noteIn('shares-msg', '');
  showMessage($('shares-path-error'), '');
  const path = $('shares-path').value.trim();
  const check = validSharePath(path);
  if (!check.ok) {
    showMessage($('shares-path-error'), check.reason);
    return $('shares-path').focus();
  }
  if (sharesAnswer.roots.includes(path)) {
    showMessage($('shares-path-error'), 'That folder is already approved.');
    return $('shares-path').focus();
  }
  const result = await sendRoots([...sharesAnswer.roots, path], 'Approved. Libraries can connect to it now.');
  if (result.ok) {
    $('shares-path').value = '';
    return;
  }
  // The server names the reason, not the folder: the new folder is the one just typed.
  showMessage($('shares-path-error'), shareRefusal(result));
  $('shares-path-error').focus();
});

// ---- file share logins ----

$('logins-note').textContent = LOGIN_HELP;

/** Shows the stored logins (never a password), the server choice and the runs-as line. */
function showLogins(answer) {
  const servers = loginServers(answer.roots);
  const rows = loginRows(answer.logins, (iso) => formatDate(iso));
  // Logins are for Windows servers: the line shows whenever a UNC root exists or a login is stored.
  const windows = servers.length > 0 || rows.length > 0;
  $('logins-runs-as').hidden = !(windows && answer.runs_as);
  $('logins-runs-as').textContent = answer.runs_as ? runsAsLoginLine(answer.runs_as) : '';
  $('logins-rows').replaceChildren(
    ...rows.map((row) =>
      h(
        'tr',
        {},
        h('td', {}, row.unc),
        h('td', {}, row.username),
        h('td', {}, row.set),
        h(
          'td',
          {},
          h('button', { type: 'button', class: 'plain', 'data-server': row.server, 'data-action': 'change', 'aria-label': `Change the login for ${row.unc}` }, 'Change'),
          ' ',
          h('button', { type: 'button', class: 'plain', 'data-server': row.server, 'data-action': 'remove', 'aria-label': `Remove the login for ${row.unc}` }, 'Remove'),
        ),
      ),
    ),
  );
  $('logins-table').hidden = rows.length === 0;
  $('logins-none').hidden = rows.length > 0;
  const choice = $('logins-server');
  const current = servers.includes(choice.value) ? choice.value : (servers[0] ?? '');
  choice.replaceChildren(...servers.map((server) => h('option', { value: server }, `\\\\${server}`)));
  choice.value = current;
  $('logins-form').hidden = servers.length === 0;
  $('logins-password').value = ''; // a password is never put back
}

/** Sends a login change and shows the answer; the password field is cleared either way. */
async function sendLogin(method, server, body, done) {
  noteIn('logins-msg', '');
  const result = await api(method, `/settings/shares/logins/${encodeURIComponent(server)}`, body);
  $('logins-password').value = '';
  if (!result.ok) {
    noteIn('logins-msg', loginErrorText(result.error, server) || messageFor(result.error));
    $('logins-msg').focus();
    return result;
  }
  showShareSettings(result.data);
  noteIn('logins-msg', done, true);
  return result;
}

$('logins-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const server = $('logins-server').value;
  const username = $('logins-username').value.trim();
  const password = $('logins-password').value;
  if (!server || !username || !password) {
    noteIn('logins-msg', loginErrorText('invalid_request'));
    return (username ? $('logins-password') : $('logins-username')).focus();
  }
  const result = await sendLogin('PUT', server, { username, password }, `Saved the login for \\\\${server}.`);
  if (result.ok) $('logins-username').value = '';
});

$('logins-rows').addEventListener('click', async (event) => {
  const button = event.target.closest('button[data-server]');
  if (!button || !sharesAnswer) return;
  const server = button.dataset.server;
  if (button.dataset.action === 'change') {
    const login = sharesAnswer.logins?.find((entry) => entry.server === server);
    $('logins-server').value = server;
    $('logins-username').value = login?.username ?? '';
    $('logins-password').value = '';
    return $('logins-password').focus();
  }
  const sure = await confirmDialog(removeLoginQuestion(server, sharesAnswer.runs_as ?? 'the account the server runs under'), 'Remove login');
  if (!sure) return button.focus();
  const result = await sendLogin('DELETE', server, undefined, `Removed the login for \\\\${server}.`);
  if (result.ok) $('logins-msg').focus(); // the button is gone: the confirmation takes the focus
});
$('shares-roots').addEventListener('click', async (event) => {
  const button = event.target.closest('button[data-index]');
  if (!button || !sharesAnswer) return;
  const root = sharesAnswer.roots[Number(button.dataset.index)];
  if (root === undefined) return;
  const sure = await confirmDialog(
    `Stop approving ${root}?${rootUsers(root, connectedRows).length ? ` ${libraryNames(rootUsers(root, connectedRows))} ${rootUsers(root, connectedRows).length === 1 ? 'reads' : 'read'} from it.` : ''} Libraries that read from it stop opening files at once, and their next check shows that the folder is no longer approved. Nothing on the share is changed.`,
    'Remove folder',
  );
  if (!sure) return button.focus();
  noteIn('shares-msg', '');
  const result = await sendRoots(
    sharesAnswer.roots.filter((_, position) => position !== Number(button.dataset.index)),
    `Removed ${root}.`,
  );
  if (!result.ok) {
    noteIn('shares-msg', shareRefusal(result));
    $('shares-msg').focus();
  } else $('shares-msg').focus(); // the button is gone: the confirmation takes the focus
});

/** A whole number in `text` between `low` and `high`, or null. */
function wholeNumber(text, low, high) {
  const typed = text.trim();
  if (!/^[0-9]{1,12}$/.test(typed)) return null;
  const number = Number(typed);
  return number >= low && number <= high ? number : null;
}

$('shares-limits').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (!sharesAnswer) return;
  noteIn('shares-msg', '');
  const fail = (text, field) => {
    noteIn('shares-msg', text);
    field.focus();
  };
  const cacheText = $('shares-cache').value.trim();
  const megabytes = /^\d+(\.\d+)?$/.test(cacheText) ? Number(cacheText) : NaN;
  if (!(megabytes >= 256)) return fail('Enter the cache size as a number of megabytes, at least 256.', $('shares-cache'));
  const seconds = wholeNumber($('shares-list-seconds').value, 30, 3600);
  if (seconds === null) return fail('Enter the longest listing as a whole number of seconds from 30 to 3600.', $('shares-list-seconds'));
  const files = wholeNumber($('shares-max-files').value, 1, Number.MAX_SAFE_INTEGER);
  if (files === null) return fail('Enter the most files as a whole number, 1 or more.', $('shares-max-files'));
  const wanted = { cache_max_bytes: Math.round(megabytes * MIB), list_seconds: seconds, max_files: files };
  const change = {};
  for (const [key, value] of Object.entries(wanted)) if (value !== sharesAnswer[key]) change[key] = value;
  if (Object.keys(change).length === 0) return noteIn('shares-msg', 'Nothing has changed.', true);
  const result = await api('PUT', '/settings/shares', change);
  if (!result.ok) {
    noteIn('shares-msg', shareRefusal(result));
    $('shares-msg').focus();
    return;
  }
  showShareSettings(result.data);
  noteIn('shares-msg', 'Saved. The new limits apply to the next listing and the next file opened.', true);
});

// ---- Microsoft 365: connections and approved SharePoint libraries ----

$('m365-setup').replaceChildren(...SETUP_STEPS.map((step) => h('li', {}, step)));
$('m365-warning').textContent = SETUP_WARNING;
$('m365-approve-again').textContent = APPROVE_AGAIN_NOTE;

async function showMicrosoft365() {
  const result = await api('GET', '/settings/microsoft365');
  if (!result.ok) return noteIn('m365-msg', messageFor(result.error));
  m365Answer = result.data;
  arrangeSignin();
  showTenants();
  showApproved();
  showSigninCard();
  showCommandCard();
  resumeSignin();
  $('m365').hidden = false;
}

// ---- Microsoft sign-in (people signing in with their work or school account) ----

/** Fills the section from the server's answer. The secret field is always emptied. */
function drawMicrosoftSignin(answer) {
  $('ms-enabled').checked = answer.enabled;
  $('ms-tenant').value = answer.tenant_id ?? '';
  $('ms-client').value = answer.client_id ?? '';
  $('ms-secret').value = '';
  $('ms-secret-note').textContent = answer.secret_saved ? 'Saved. Type a new one only to replace it.' : 'No secret is saved yet.';
  $('ms-expires').value = answer.secret_expires ?? '';
  $('ms-hours').value = String(answer.session_hours);
  $('ms-redirect').textContent = answer.redirect_uri;
  $('ms-role').textContent = answer.app_role;
  const when = answer.last_outcome_at ? formatDate(answer.last_outcome_at) : '';
  let outcome = 'Nobody has signed in with Microsoft yet.';
  if (answer.last_outcome === 'ok') outcome = `Last Microsoft sign-in: succeeded, ${when}.`;
  else if (answer.last_outcome) outcome = `Last Microsoft sign-in: refused (${answer.last_outcome}), ${when}.`;
  $('ms-outcome').textContent = outcome;
}

async function showMicrosoftSignin() {
  const result = await api('GET', '/settings/microsoft-signin');
  $('microsoft-signin').hidden = false;
  if (!result.ok) return noteIn('ms-msg', messageFor(result.error));
  drawMicrosoftSignin(result.data);
}

$('microsoft-signin').addEventListener('click', copyBeside);

$('ms-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  noteIn('ms-msg', '');
  const fail = (text, field) => {
    noteIn('ms-msg', text);
    field.focus();
  };
  const tenant = $('ms-tenant').value.trim();
  const client = $('ms-client').value.trim();
  const secret = $('ms-secret').value;
  const hours = Number($('ms-hours').value.trim());
  const expires = expiryOf($('ms-expires').value);
  if (!validClientId(tenant)) return fail('Enter the directory (tenant) ID, like 00000000-0000-0000-0000-000000000000.', $('ms-tenant'));
  if (!validClientId(client)) return fail('Enter the application (client) ID, like 00000000-0000-0000-0000-000000000000.', $('ms-client'));
  if (!Number.isInteger(hours) || hours < 1 || hours > 720) return fail('Enter a session length from 1 to 720 hours.', $('ms-hours'));
  if (expires === null) return fail('Enter the day the secret expires as a date.', $('ms-expires'));
  const body = { enabled: $('ms-enabled').checked, tenant_id: tenant, client_id: client, session_hours: hours };
  if (secret !== '') body.client_secret = secret;
  if (expires !== '') body.secret_expires = expires;
  $('ms-secret').value = ''; // the secret is read once and never put back
  const result = await api('PUT', '/settings/microsoft-signin', body);
  delete body.client_secret;
  if (!result.ok) {
    const text = result.data?.message || messageFor(result.error);
    noteIn('ms-msg', `${text}${secret !== '' ? ' Retype the client secret before trying again.' : ''}`);
    return $('ms-msg').focus();
  }
  drawMicrosoftSignin(result.data);
  noteIn('ms-msg', 'Saved.', true);
});

/** Puts the form back to adding a connection; the secret field is always emptied. */
function resetTenantForm() {
  m365Editing = null;
  for (const id of ['m365-name', 'm365-address', 'm365-client', 'm365-secret', 'm365-expires']) $(id).value = '';
  $('m365-form-heading').textContent = 'Add a connection';
  $('m365-save').textContent = 'Save connection';
  $('m365-secret').required = false;
  $('m365-secret-note').textContent = '';
  $('m365-cancel').hidden = true;
}

function showTenants() {
  // The end of a secret is a day, shown as the server gives it (2027-01-31), not moved by a time zone.
  const rows = tenantRows(m365Answer.tenants);
  $('m365-tenants').replaceChildren(
    ...rows.map((row) =>
      h(
        'tr',
        {},
        h('th', { scope: 'row' }, row.name),
        h('td', {}, row.address),
        h('td', {}, row.clientId),
        h(
          'td',
          {},
          ...dateParts(row.secret).map((part) => (part.nowrap ? h('span', { class: 'nowrap' }, part.text) : part.text)),
          row.warning ? h('small', { class: 'meta' }, ' ', row.warning) : null,
        ),
        h('td', {}, setUpByText(row.setUpBy)),
        h(
          'td',
          {},
          row.checkPending
            ? h('button', { type: 'button', class: 'plain', 'data-id': row.id, 'data-action': 'check-again', 'aria-label': `Check again that ${row.name} can sign in` }, 'Check again')
            : null,
          row.checkPending ? ' ' : null,
          // Renew is for a connection ShareCraft set up; one made by hand is renewed in Microsoft Entra.
          signinAvailable() && row.setUpBy === 'signin'
            ? h('button', { type: 'button', class: 'plain', 'data-id': row.id, 'data-action': 'renew', 'aria-label': `Renew the client secret of ${row.name}` }, 'Renew secret')
            : null,
          signinAvailable() && row.setUpBy === 'signin' ? ' ' : null,
          h('button', { type: 'button', class: 'plain', 'data-id': row.id, 'data-action': 'replace', 'aria-label': `Replace the client secret of ${row.name}` }, 'Replace'),
          ' ',
          h('button', { type: 'button', class: 'plain', 'data-id': row.id, 'data-action': 'remove', 'aria-label': `Remove ${row.name}` }, 'Remove'),
        ),
      ),
    ),
  );
  $('m365-tenants-table').hidden = rows.length === 0;
  $('m365-tenants-none').hidden = rows.length > 0;
  $('m365-approve-tenant').replaceChildren(...rows.map((row) => h('option', { value: row.id }, `${row.name} (${row.address})`)));
  $('m365-secret-note').textContent = m365Editing ? SECRET_NOTE : '';
}

function showApproved() {
  const rows = libraryRows(m365Answer.libraries);
  $('m365-libraries').replaceChildren(
    ...rows.map((row) =>
      h(
        'tr',
        { 'data-approval': row.id },
        h('th', { scope: 'row' }, row.name),
        h('td', {}, row.site),
        h('td', {}, connectedText(row.connected)),
        h(
          'td',
          {},
          h('button', { type: 'button', class: 'plain', 'data-id': row.id, 'data-action': 'check', 'aria-label': `Check ${row.name}` }, 'Check'),
          ' ',
          h('button', { type: 'button', class: 'plain', 'data-id': row.id, 'data-action': 'withdraw', 'aria-label': `Stop approving ${row.name}` }, 'Remove'),
        ),
      ),
    ),
  );
  $('m365-libraries-table').hidden = rows.length === 0;
  $('m365-libraries-none').hidden = rows.length > 0;
}

/** Shows the Graph Explorer request for a site the app may not read yet, or hides it. */
function showGrant(answer, again) {
  m365Grant = needsGrant(answer) ? again : null;
  $('m365-grant').hidden = m365Grant === null;
  // With sign-in, "Grant access" is the main button and the Graph Explorer request is the fallback.
  $('m365-grant-signin').hidden = m365Grant === null || !signinAvailable();
  $('m365-grant-who').textContent = GRANT_WHO;
  $('m365-grant-help').textContent = GRANT_HELP;
  $('m365-grant-request').textContent = m365Grant ? graphExplorerRequest(answer.site_id, answer.client_id) : '';
  $('m365-grant-check').hidden = m365Grant === null;
  noteIn('m365-grant-msg', '', true);
}

$('m365-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  noteIn('m365-msg', '');
  const fail = (text, field) => {
    noteIn('m365-msg', text);
    field.focus();
  };
  const name = $('m365-name').value.trim();
  const address = $('m365-address').value.trim();
  const clientId = $('m365-client').value.trim();
  const secret = $('m365-secret').value;
  const expires = expiryOf($('m365-expires').value);
  if (!name) return fail(microsoftErrorText('invalid_name'), $('m365-name'));
  if (!address) return fail('Enter the SharePoint address.', $('m365-address'));
  if (!validClientId(clientId)) return fail(microsoftErrorText('invalid_request'), $('m365-client'));
  if (!m365Editing && secret === '') return fail('Enter the client secret.', $('m365-secret'));
  if (expires === null) return fail('Enter the day the secret ends as a date.', $('m365-expires'));
  const body = { name, address, client_id: clientId };
  if (secret !== '') body.client_secret = secret;
  if (expires !== '') body.secret_expires = expires;
  $('m365-secret').value = ''; // the secret is read once and never put back
  noteIn('m365-msg', 'Signing in to Microsoft 365…', true);
  const id = m365Editing ?? crypto.randomUUID();
  const result = await api('PUT', `/settings/microsoft365/tenants/${encodeURIComponent(id)}`, body);
  delete body.client_secret;
  if (!result.ok) {
    const text = microsoftErrorText(result.error, result.data) || messageFor(result.error);
    noteIn('m365-msg', `${text}${secret !== '' ? ' Retype the client secret before trying again.' : ''}`);
    return $('m365-msg').focus();
  }
  resetTenantForm();
  await showMicrosoft365();
  noteIn('m365-msg', 'Saved. ShareCraft signed in with the client secret.', true);
  $('m365-msg').focus();
});

$('m365-cancel').addEventListener('click', () => {
  resetTenantForm();
  noteIn('m365-msg', '');
});

$('m365-tenants').addEventListener('click', async (event) => {
  const button = event.target.closest('button[data-id]');
  if (!button || !m365Answer) return;
  const tenant = m365Answer.tenants.find((entry) => entry.id === button.dataset.id);
  if (!tenant) return;
  noteIn('m365-msg', '');
  if (button.dataset.action === 'renew') {
    if (!ORIGIN_OK) return;
    const tab = openSigninTab(); // inside the click, before any await
    return startSignin({ purpose: 'renew', tenant: tenant.id }, organisationOf(tenant.host), tab);
  }
  if (button.dataset.action === 'check-again') {
    const checked = await api('POST', `/settings/microsoft365/tenants/${encodeURIComponent(tenant.id)}/check`);
    if (!checked.ok) {
      noteIn('m365-msg', microsoftErrorText(checked.error, checked.data) || messageFor(checked.error));
      return $('m365-msg').focus();
    }
    if (checked.data.ok === true) await showMicrosoft365();
    noteIn('m365-msg', checked.data.message ?? '', checked.data.ok === true);
    return $('m365-msg').focus();
  }
  if (button.dataset.action === 'replace') {
    // The address, name and id are put back; the secret field is left empty and takes the focus.
    m365Editing = tenant.id;
    $('m365-name').value = tenant.name;
    $('m365-address').value = tenant.host;
    $('m365-client').value = tenant.client_id;
    $('m365-expires').value = '';
    $('m365-secret').value = '';
    $('m365-form-heading').textContent = `Replace the client secret of ${tenant.name}`;
    $('m365-save').textContent = 'Save connection';
    $('m365-secret-note').textContent = SECRET_NOTE;
    $('m365-cancel').hidden = false;
    return $('m365-secret').focus();
  }
  const sure = await confirmDialog(removeTenantQuestion(tenant.name, tenant.set_up_by), 'Remove connection');
  if (!sure) return button.focus();
  const result = await api('DELETE', `/settings/microsoft365/tenants/${encodeURIComponent(tenant.id)}`);
  if (!result.ok) {
    noteIn('m365-msg', microsoftErrorText(result.error, result.data) || messageFor(result.error));
    return $('m365-msg').focus();
  }
  if (m365Editing === tenant.id) resetTenantForm();
  await showMicrosoft365();
  noteIn('m365-msg', `Removed ${tenant.name}.`, true);
  $('m365-msg').focus(); // the button is gone: the confirmation takes the focus
});

/** Approves the library at `address` through `tenant`, and shows the grant request when needed. */
async function approveLibrary(tenant, address) {
  noteIn('m365-approve-msg', 'Asking SharePoint…', true);
  const result = await api('POST', '/settings/microsoft365/libraries', { tenant, address });
  if (result.ok) {
    $('m365-approve-address').value = '';
    showGrant(null, null);
    await showMicrosoft365();
    noteIn('m365-approve-msg', `Approved ${result.data.name}. Site owners can connect it now.`, true);
    return $('m365-approve-msg').focus();
  }
  if (result.error === 'library_not_granted') {
    showGrant(result.data, { tenant, address });
    noteIn('m365-approve-msg', result.data?.message ?? '');
    return $('m365-approve-msg').focus();
  }
  showGrant(null, null);
  noteIn('m365-approve-msg', microsoftErrorText(result.error, result.data) || messageFor(result.error));
  $('m365-approve-msg').focus();
  if (result.error === 'library_already_approved') flashRow(result.data?.approval);
}

/** Flashes the row of the approval `id` in Approved libraries twice, to show which one it is. */
function flashRow(id) {
  if (typeof id !== 'string') return;
  const row = [...$('m365-libraries').querySelectorAll('tr[data-approval]')].find((tr) => tr.dataset.approval === id);
  if (!row) return;
  row.classList.remove('flash');
  void row.offsetWidth; // restarts the animation when asked again
  row.classList.add('flash');
  row.scrollIntoView({ block: 'nearest' });
  setTimeout(() => row.classList.remove('flash'), 1500);
}

$('m365-approve').addEventListener('submit', async (event) => {
  event.preventDefault();
  const tenant = $('m365-approve-tenant').value;
  const address = $('m365-approve-address').value.trim();
  if (!tenant) return noteIn('m365-approve-msg', 'Add a connection first.');
  if (!address) {
    noteIn('m365-approve-msg', 'Enter the address of the library.');
    return $('m365-approve-address').focus();
  }
  await approveLibrary(tenant, address);
});

$('m365-libraries').addEventListener('click', async (event) => {
  const button = event.target.closest('button[data-id]');
  if (!button || !m365Answer) return;
  const library = m365Answer.libraries.find((entry) => entry.id === button.dataset.id);
  if (!library) return;
  noteIn('m365-approve-msg', '');
  if (button.dataset.action === 'check') {
    const result = await api('POST', `/settings/microsoft365/libraries/${encodeURIComponent(library.id)}/check`);
    if (!result.ok) return noteIn('m365-approve-msg', microsoftErrorText(result.error, result.data) || messageFor(result.error));
    showGrant(result.data, { check: library.id });
    noteIn('m365-approve-msg', `${library.name}: ${checkText(result.data)}`, result.data.ok === true);
    return $('m365-approve-msg').focus();
  }
  const sure = await confirmDialog(withdrawQuestion(library.name, library.connected), 'Remove approval');
  if (!sure) return button.focus();
  const result = await api('DELETE', `/settings/microsoft365/libraries/${encodeURIComponent(library.id)}`);
  if (!result.ok) {
    noteIn('m365-approve-msg', microsoftErrorText(result.error, result.data) || messageFor(result.error));
    return $('m365-approve-msg').focus();
  }
  showGrant(null, null);
  await showMicrosoft365();
  noteIn('m365-approve-msg', `Stopped approving ${library.name}.`, true);
  $('m365-approve-msg').focus();
});

$('m365-grant-copy').addEventListener('click', async () => {
  const text = $('m365-grant-request').textContent;
  try {
    await navigator.clipboard.writeText(text);
    noteIn('m365-grant-msg', 'Copied.', true);
  } catch {
    // No clipboard: the request is selected so that it can be copied by hand.
    const range = document.createRange();
    range.selectNodeContents($('m365-grant-request'));
    const selection = getSelection();
    selection?.removeAllRanges();
    selection?.addRange(range);
    noteIn('m365-grant-msg', 'Press Ctrl+C to copy the selected request.', true);
  }
});

$('m365-grant-check').addEventListener('click', async () => {
  if (!m365Grant) return;
  if (m365Grant.check) {
    const result = await api('POST', `/settings/microsoft365/libraries/${encodeURIComponent(m365Grant.check)}/check`);
    if (!result.ok) return noteIn('m365-grant-msg', microsoftErrorText(result.error, result.data) || messageFor(result.error));
    if (result.data.ok) showGrant(null, null);
    else showGrant(result.data, m365Grant);
    return noteIn('m365-approve-msg', checkText(result.data), result.data.ok === true);
  }
  await approveLibrary(m365Grant.tenant, m365Grant.address);
});

// ---- Microsoft 365: set up, grant access and renew with one administrator sign-in ----

function signinAvailable() {
  return m365Answer?.signin_available === true;
}

/**
 * With no sign-in available the manual parts show open, as they always did; with one they fold
 * under "Set it up by hand". Runs on every answer, so the parts fold once a setup command has
 * made Set up with Microsoft available.
 */
function arrangeSignin() {
  const available = signinAvailable();
  if (signinArranged === available) return;
  const first = signinArranged === null;
  signinArranged = available;
  for (const id of ['m365-manual', 'm365-grant-manual']) {
    const details = $(id);
    const summary = details.querySelector(':scope > summary');
    if (summary) summary.hidden = !available;
    if (!available) details.open = true;
    else if (!first) details.open = false;
  }
}

/** Every button that starts a sign-in or a setup command: off for an address Microsoft cannot return to, off while a run is going. */
function syncSigninButtons() {
  const left = publishLeft();
  $('m365-signin-start').disabled = !ORIGIN_OK || left > 0 || signinBusy;
  $('m365-grant-start').disabled = !ORIGIN_OK || signinBusy;
  for (const id of ['m365-command-make', 'm365-command-again']) $(id).disabled = !ORIGIN_OK;
  for (const button of document.querySelectorAll('#m365-tenants button[data-action="renew"]')) button.disabled = !ORIGIN_OK || signinBusy;
  for (const id of ['m365-signin-notice', 'm365-command-notice', 'm365-grant-notice']) {
    $(id).hidden = ORIGIN_OK;
    $(id).textContent = ORIGIN_OK ? '' : NOT_HTTPS_NOTICE;
  }
  const line = $('m365-signin-publishing');
  line.hidden = left <= 0;
  line.textContent = left > 0 ? publishingLine(left) : '';
}

/** Runs the publishing countdown once a second until it is over, then lets the button go. */
function tickPublishing() {
  clearInterval(publishTimer);
  publishTimer = null;
  syncSigninButtons();
  if (publishLeft() > 0) publishTimer = setInterval(() => {
    syncSigninButtons();
    if (publishLeft() <= 0) {
      clearInterval(publishTimer);
      publishTimer = null;
    }
  }, 1000);
}

function showSigninCard() {
  const available = signinAvailable();
  $('m365-signin-card').hidden = !available;
  if (available) {
    $('m365-signin-who').textContent = SIGNIN_WHO;
    $('m365-signin-unverified').textContent = SIGNIN_UNVERIFIED;
  }
  tickPublishing();
}

/** Draws the panel for a status answer. Focus moves only when the kind of panel changes. */
function renderSignin(run, quiet = false) {
  const view = signinView(run, { organisation: signinRun?.organisation ?? '' });
  const panel = $('m365-signin-panel');
  if (view === null) {
    panel.hidden = true;
    signinShown = null;
    signinBusy = false;
    $('m365-signin-opener').hidden = true;
    syncSigninButtons();
    return;
  }
  const host = $(PANEL_HOSTS[run.purpose] ?? PANEL_HOSTS.setup);
  if (panel.parentElement !== host) host.append(panel);
  panel.hidden = false;
  $('m365-signin-title').textContent = view.title;
  const statusLine = $('m365-signin-status');
  statusLine.classList.toggle('ok', view.ok);
  // Progress is a status; a stopped run's sentence is an alert.
  statusLine.setAttribute('role', view.ok ? 'status' : 'alert');
  if (statusLine.textContent !== view.status) statusLine.textContent = view.status;
  // The link is only for a browser that refused the tab, and only while the run waits for the sign-in.
  const opener = $('m365-signin-opener');
  opener.hidden = !(signinRun?.openUrl && view.kind === 'waiting');
  if (!opener.hidden) {
    const link = $('m365-signin-open');
    link.href = signinRun.openUrl;
    link.textContent = OPEN_SIGNIN_LINK;
  }
  const steps = $('m365-signin-steps');
  steps.hidden = view.steps.length === 0;
  steps.replaceChildren(
    ...view.steps.map((row) => h('li', {}, h('span', { class: 'grow' }, row.label), h('strong', {}, row.mark))),
  );
  const actions = $('m365-signin-actions');
  const key = view.buttons.map((button) => button.action).join(' ');
  if (actions.dataset.key !== key) {
    actions.dataset.key = key;
    actions.replaceChildren(
      ...view.buttons.map((button, index) =>
        h('button', { type: 'button', class: index === 0 && button.action !== 'cancel' && button.action !== 'dismiss' ? '' : 'plain', 'data-action': button.action }, button.label),
      ),
    );
  }
  const active = view.kind === 'waiting' || view.kind === 'working';
  signinBusy = active;
  syncSigninButtons();
  if (view.openManual) {
    const manual = $('m365-manual');
    if (manual && 'open' in manual) manual.open = true;
  }
  if (view.kind !== signinShown) {
    const before = signinShown;
    signinShown = view.kind;
    if (!quiet && (view.focus === 'status' || (before === 'waiting' && view.kind === 'working'))) statusLine.focus();
  }
}

function stopPolling() {
  clearTimeout(signinTimer);
  signinTimer = null;
  signinPolling = false;
  signinPollSeq += 1; // an answer still on its way is ignored
  signinFailures = 0;
  signinFailSince = null;
}

/** Sets the timer and the clock going; nothing runs while the page is hidden. */
function armPolling(delay) {
  clearTimeout(signinTimer);
  signinTimer = null;
  if (!signinPolling || document.hidden) return;
  signinTimer = setTimeout(pollSignin, delay);
}

function beginPolling() {
  stopPolling();
  signinPolling = true;
  armPolling(SIGNIN_POLL_MS);
}

document.addEventListener('visibilitychange', () => {
  if (!signinPolling || !signinRun) return;
  if (document.hidden) {
    clearTimeout(signinTimer);
    signinTimer = null;
    signinPollSeq += 1;
    // Time spent hidden never counts toward giving up.
    signinFailures = 0;
    signinFailSince = null;
  } else {
    // Back on the page: ask at once, then carry on.
    signinPollSeq += 1;
    pollSignin();
  }
});

async function pollSignin() {
  clearTimeout(signinTimer);
  signinTimer = null;
  if (!signinRun) return;
  const id = signinRun.id;
  signinPollSeq += 1;
  const seq = signinPollSeq;
  const result = await api('GET', `/settings/microsoft365/signins/${encodeURIComponent(id)}`);
  if (seq !== signinPollSeq || !signinRun || signinRun.id !== id) return;
  if (!result.ok) {
    if (result.status === 404) return finishSignin(signinLast);
    const now = Date.now();
    signinFailSince ??= now;
    if (pollGivesUp(signinFailSince, now)) {
      stopPolling();
      const line = $('m365-signin-status');
      line.setAttribute('role', 'alert');
      line.classList.remove('ok');
      line.textContent = LOST_TOUCH;
      return;
    }
    signinFailures += 1;
    armPolling(pollDelay(signinFailures));
    return;
  }
  signinFailures = 0;
  signinFailSince = null;
  signinLast = result.data;
  renderSignin(result.data);
  const kind = signinPanel(result.data);
  if (kind === 'waiting' || kind === 'working') {
    armPolling(SIGNIN_POLL_MS);
    return;
  }
  await finishSignin(result.data);
}

/** The run has ended: the link is let go, and the tables show what it did. */
async function finishSignin(run) {
  stopPolling();
  if (signinRun) signinRun.openUrl = null;
  if (run === null) {
    renderSignin(null);
    return;
  }
  if (grantApproved(run)) showGrant(null, null);
  await showMicrosoft365();
  renderSignin(run, true);
}

/**
 * Opens the blank tab the Microsoft sign-in will use. It must run inside the click itself, before any
 * await, so that pop-up blockers allow it (D123). Null when the browser refused it.
 */
function openSigninTab() {
  try {
    return window.open('', '_blank');
  } catch {
    return null;
  }
}

/** A sign-in address the page will follow: https, or this computer. */
function safeSigninUrl(text) {
  try {
    const url = new URL(text);
    if (url.protocol === 'https:' || url.hostname === 'localhost' || url.hostname === '127.0.0.1') return url.href;
  } catch {
    // Not an address.
  }
  return null;
}

/** Closes the blank tab of a start that did not begin a sign-in. */
function closeSigninTab(tab) {
  try {
    tab?.close();
  } catch {
    // Already gone.
  }
}

/**
 * Starts a run, sends the tab opened in the click to Microsoft, and follows the run. "tab" is that
 * blank tab, or null when the browser refused it: the link "Open the Microsoft sign-in" shows then.
 */
async function startSignin(body, organisation, tab = null) {
  noteIn('m365-msg', '');
  $('m365-command-unregistered').hidden = true;
  let result;
  try {
    result = await api('POST', '/settings/microsoft365/signins', { ...body, origin: location.origin });
  } catch (error) {
    closeSigninTab(tab);
    throw error;
  }
  if (!result.ok) {
    closeSigninTab(tab);
    if (result.error === 'address_not_registered') {
      const note = $('m365-command-unregistered');
      note.textContent = ADDRESS_NOT_REGISTERED;
      note.hidden = false;
    }
    noteIn('m365-msg', signinStartErrorText(result.error, result.data) || messageFor(result.error));
    return $('m365-msg').focus();
  }
  const answer = result.data;
  const url = safeSigninUrl(answer.authorize_url);
  let openUrl = null;
  if (url === null) closeSigninTab(tab);
  else if (tab && !tab.closed) {
    try {
      tab.opener = null;
      tab.location.href = url;
    } catch {
      openUrl = url;
    }
  } else {
    openUrl = url;
  }
  stopPolling();
  signinDismissed = null;
  signinRun = { id: answer.run, purpose: body.purpose, organisation, openUrl };
  signinLast = { purpose: body.purpose, state: 'waiting', steps: [] };
  signinShown = null;
  renderSignin(signinLast);
  beginPolling();
}
/** A run the page did not start: one still going after a reload, or one that can be continued. */
function resumeSignin() {
  if (signinRun) return;
  const active = m365Answer.active_run ?? null;
  const last = m365Answer.last_run ?? null;
  const run = active ?? (last && last.can_continue === true && last.run !== signinDismissed ? last : null);
  if (run === null) return;
  const tenant = (m365Answer.tenants ?? []).find((entry) => entry.id === run.connection);
  signinRun = { id: run.run, purpose: run.purpose, organisation: organisationOf(tenant?.host ?? ''), openUrl: null };
  signinLast = run;
  renderSignin(run, true);
  if (active) beginPolling();
}

$('m365-signin-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const address = $('m365-signin-address').value.trim();
  if (!address) {
    noteIn('m365-msg', 'Enter the SharePoint address.');
    return $('m365-signin-address').focus();
  }
  const body = setupBody({
    address,
    name: $('m365-signin-name').value.trim(),
    library: $('m365-signin-library').value.trim(),
    access: chosenAccess('m365-signin-access'),
  });
  if (!ORIGIN_OK) return;
  const tab = openSigninTab(); // inside the click, before any await
  signinBusy = true;
  syncSigninButtons();
  showStartPending();
  try {
    await startSignin(body, organisationOf(address), tab);
  } finally {
    // Any answer ends the wait; renderSignin draws the run if one began, else the note goes.
    if (signinRun) renderSignin(signinLast, true);
    else {
      $('m365-signin-panel').hidden = true;
      signinShown = null;
      signinBusy = false;
      syncSigninButtons();
    }
  }
});

/** The first Set up with Microsoft after a command can wait about a minute: say so, in the status area. */
function showStartPending() {
  const panel = $('m365-signin-panel');
  const host = $(PANEL_HOSTS.setup);
  if (panel.parentElement !== host) host.append(panel);
  panel.hidden = false;
  $('m365-signin-title').textContent = '';
  const line = $('m365-signin-status');
  line.classList.add('ok');
  line.setAttribute('role', 'status');
  line.textContent = SIGNIN_START_PENDING;
  $('m365-signin-opener').hidden = true;
  $('m365-signin-steps').hidden = true;
  $('m365-signin-actions').replaceChildren();
  $('m365-signin-actions').dataset.key = '';
  signinShown = 'pending';
}

$('m365-signin-actions').addEventListener('click', async (event) => {
  const button = event.target.closest('button[data-action]');
  if (!button || !signinRun) return;
  const action = button.dataset.action;
  if (action === 'cancel') {
    const result = await api('DELETE', `/settings/microsoft365/signins/${encodeURIComponent(signinRun.id)}`);
    if (!result.ok && result.error !== 'signin_finished') {
      noteIn('m365-msg', microsoftErrorText(result.error, result.data) || messageFor(result.error));
      return $('m365-msg').focus();
    }
    // Any poll in flight is ignored: pollSignin takes a new number.
    clearTimeout(signinTimer);
    signinPolling = true;
    signinRun.openUrl = null;
    return pollSignin();
  }
  if (action === 'continue') {
    if (!ORIGIN_OK) return;
    const from = signinLast?.run ?? signinRun.id;
    const tab = openSigninTab(); // inside the click, before any await
    return startSignin({ purpose: 'setup', continue: from }, signinRun.organisation, tab);
  }
  // "Start again" and "Close": the panel goes, and the starting control takes the focus.
  const purpose = signinRun.purpose;
  signinDismissed = signinRun.id;
  stopPolling();
  signinRun = null;
  signinLast = null;
  renderSignin(null);
  if (purpose === 'setup' && signinAvailable()) $('m365-signin-address').focus();
});

// ---- Microsoft 365: the one-line setup command ----
// The command's code is kept in this page's memory only and is never put in the page's address.


function showCommandCard() {
  const allowed = m365Answer?.setup_command_allowed === true;
  const card = $('m365-command-card');
  card.hidden = !allowed;
  if (!allowed) {
    stopCommandPolling();
    cmdRun = null;
    return;
  }
  const client = m365Answer.setup_client ?? null;
  const known = client !== null;
  $('m365-command-heading').hidden = known;
  $('m365-command-intro').hidden = known;
  $('m365-command-intro').textContent = known ? '' : SETUP_COMMAND_INTRO;
  $('m365-command-make').hidden = known;
  $('m365-command-again').hidden = !known;
  const organisation = setupClientOrganisation(client);
  $('m365-command-client').hidden = !organisation;
  $('m365-command-client').textContent = organisation ? `ShareCraft Setup is registered in ${organisation}.` : '';
}

function stopCommandPolling() {
  clearTimeout(cmdTimer);
  clearInterval(cmdClock);
  cmdTimer = null;
  cmdClock = null;
  cmdPolling = false;
  cmdSeq += 1;
  cmdFailures = 0;
  cmdFailSince = null;
}

function armCommandPolling(delay) {
  clearTimeout(cmdTimer);
  clearInterval(cmdClock);
  cmdTimer = null;
  cmdClock = null;
  if (!cmdPolling || document.hidden) return;
  cmdTimer = setTimeout(pollCommand, delay);
  cmdClock = setInterval(() => {
    if (cmdRun) $('m365-command-minutes').textContent = commandTimeLeft();
  }, SIGNIN_TICK_MS);
}

const commandTimeLeft = () => setupCommandView({ state: 'waiting' }, cmdRun.expiresAt).minutes;

function drawCommand(answer, quiet = true) {
  const view = setupCommandView(answer, cmdRun.expiresAt);
  const line = $('m365-command-status');
  line.textContent = view.status;
  line.classList.toggle('ok', view.ok);
  line.setAttribute('role', view.ok ? 'status' : 'alert');
  $('m365-command-lines').hidden = !view.showLines;
  $('m365-command-minutes').textContent = view.minutes;
  if (cmdRun.state !== view.state) {
    cmdRun.state = view.state;
    if (!quiet) line.focus();
  }
  return view;
}

async function pollCommand() {
  clearTimeout(cmdTimer);
  cmdTimer = null;
  if (!cmdRun) return;
  cmdSeq += 1;
  const seq = cmdSeq;
  const result = await api('GET', '/settings/microsoft365/setup-commands/current');
  if (seq !== cmdSeq || !cmdRun) return;
  if (!result.ok) {
    const now = Date.now();
    cmdFailSince ??= now;
    if (pollGivesUp(cmdFailSince, now)) {
      stopCommandPolling();
      const line = $('m365-command-status');
      line.setAttribute('role', 'alert');
      line.classList.remove('ok');
      line.textContent = LOST_TOUCH;
      return;
    }
    cmdFailures += 1;
    armCommandPolling(pollDelay(cmdFailures));
    return;
  }
  cmdFailures = 0;
  cmdFailSince = null;
  // /current answers with the newest live command. Another one (made in another tab or window),
  // or none, means this page's code is void: its lines would serve an expired script.
  const current = result.data ?? {};
  const mine = current.state !== null && typeof current.state === 'string'
    && new Date(current.expires_at).getTime() === new Date(cmdRun.expiresAt).getTime();
  const view = drawCommand(mine ? current : { state: current.state === null ? 'expired' : 'replaced' }, false);
  if (view.polling) return armCommandPolling(SIGNIN_POLL_MS);
  stopCommandPolling();
  if (view.state === 'done') {
    // Set up with Microsoft is now available. The command card goes back to "registered in ..."
    // with Make a new setup client, and the manual parts fold away.
    cmdRun = null;
    $('m365-command-panel').hidden = true;
    await showMicrosoft365();
  }
}

document.addEventListener('visibilitychange', () => {
  if (!cmdPolling || !cmdRun) return;
  if (document.hidden) {
    clearTimeout(cmdTimer);
    clearInterval(cmdClock);
    cmdTimer = null;
    cmdClock = null;
    cmdSeq += 1;
    cmdFailures = 0;
    cmdFailSince = null;
  } else {
    cmdSeq += 1;
    pollCommand();
  }
});

async function makeCommand() {
  noteIn('m365-command-msg', '');
  $('m365-command-unregistered').hidden = true;
  if (!ORIGIN_OK) return;
  const buttons = [$('m365-command-make'), $('m365-command-again')];
  for (const button of buttons) button.disabled = true;
  let result;
  try {
    result = await api('POST', '/settings/microsoft365/setup-commands', { origin: location.origin });
  } finally {
    syncSigninButtons();
  }
  if (!result.ok) {
    noteIn('m365-command-msg', microsoftErrorText(result.error, result.data) || messageFor(result.error));
    return $('m365-command-msg').focus();
  }
  const answer = result.data;
  stopCommandPolling();
  cmdRun = { expiresAt: answer.expires_at, state: null };
  $('m365-command-windows').textContent = answer.windows;
  $('m365-command-pwsh').textContent = answer.pwsh;
  $('m365-command-download').href = answer.download_url;
  $('m365-command-saved1').textContent = SETUP_SAVED_LINES[0];
  $('m365-command-saved2').textContent = SETUP_SAVED_LINES[1];
  $('m365-command-policy').textContent = SETUP_POLICY_NOTE;
  $('m365-command-oneline').textContent = SETUP_ONE_LINE_NOTE;
  $('m365-command-panel').hidden = false;
  drawCommand({ state: 'waiting' });
  $('m365-command-status').focus();
  cmdPolling = true;
  armCommandPolling(SIGNIN_POLL_MS);
}

$('m365-command-make').addEventListener('click', makeCommand);
$('m365-command-again').addEventListener('click', makeCommand);

/** A Copy button beside a `pre.cmd`: copies it, or selects it when there is no clipboard. */
async function copyBeside(event) {
  const button = event.target.closest('button[data-copy]');
  if (!button) return;
  const source = $(button.dataset.copy);
  try {
    await navigator.clipboard.writeText(source.textContent);
    button.textContent = 'Copied';
    setTimeout(() => {
      button.textContent = 'Copy';
    }, 2000);
  } catch {
    // No clipboard: the line is selected so that it can be copied by hand.
    const range = document.createRange();
    range.selectNodeContents(source);
    const selection = getSelection();
    selection?.removeAllRanges();
    selection?.addRange(range);
  }
}

$('m365-command-panel').addEventListener('click', copyBeside);

$('m365-grant-start').addEventListener('click', async () => {
  if (!m365Grant || !m365Answer) return;
  const library = m365Grant.check ? m365Answer.libraries.find((entry) => entry.id === m365Grant.check) : null;
  const tenant = library?.tenant ?? m365Grant.tenant;
  const address = library?.address ?? m365Grant.address;
  if (!tenant || !address) return noteIn('m365-approve-msg', 'This could not be done. Try again in a moment.');
  if (!ORIGIN_OK) return;
  const tab = openSigninTab(); // inside the click, before any await
  const host = m365Answer.tenants.find((entry) => entry.id === tenant)?.host ?? address;
  await startSignin(grantBody(tenant, address, chosenAccess('m365-grant-access')), organisationOf(host), tab);
});

/** The access radio of a group: `read_write` when that one is checked, else `read`. */
function chosenAccess(name) {
  return document.querySelector(`input[name="${name}"]:checked`)?.value === 'read_write' ? 'read_write' : 'read';
}

for (const name of ['m365-signin-access', 'm365-grant-access']) {
  for (const note of document.querySelectorAll(`[data-access-note="${name}"]`)) note.textContent = ACCESS_WRITE_NOTE;
}

$('scan-existing').addEventListener('click', async () => {
  noteIn('scan-existing-msg', '', true);
  const sure = await confirmDialog(
    'Send every file stored before scanning to the scanner? They stay available while they wait; any it finds a threat in are quarantined.',
    'Scan existing files',
  );
  if (!sure) return;
  const result = await api('POST', '/admin/scan-existing');
  if (!result.ok) return noteIn('scan-existing-msg', messageFor(result.error));
  const queued = result.data?.queued ?? 0;
  noteIn('scan-existing-msg', `${queued} ${queued === 1 ? 'file was' : 'files were'} queued for the scanner.`, true);
});

/** "Used by Handbook (Engineering)" linking to Connected libraries, or "Not used by any library". */
function usedLine(rows, kind) {
  if (rows.length === 0) return h('small', { class: 'meta used-by' }, 'Not used by any library yet.');
  return h('small', { class: 'meta used-by' }, 'Used by ', h('a', { href: `/storage.html?show=${kind}` }, libraryNames(rows)), '.');
}

/** Reads the connected libraries, then a line at the top of Connected storage sums them up. */
async function showConnectedSummary() {
  const result = await api('GET', '/admin/sources');
  if (!result.ok) return;
  connectedRows = result.data.libraries;
  if (sharesAnswer) showShareSettings(sharesAnswer);
  const summary = storageSummary(connectedRows);
  const panel = $('panel-storage');
  panel.querySelector('.storage-banner')?.remove();
  const trouble = summary.problems ? ` ${summary.problems === 1 ? '1 is' : `${summary.problems} are`} not in step.` : '';
  panel.prepend(h('p', { class: `storage-banner${summary.problems ? ' stop' : ''}` },
    summary.total === 0 ? 'No library is connected to outside storage yet.' : `${summary.total === 1 ? '1 library is' : `${summary.total} libraries are`} connected to outside storage.${trouble}`,
    ' ', h('a', { href: summary.problems ? '/storage.html?show=attention' : '/storage.html' }, 'See Connected libraries')));
}