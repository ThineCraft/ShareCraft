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
import { navigationBody, navigationEditor, placePicker } from './navigation.js';
import { validSharePath } from './source-panel.js';
import { LOGIN_HELP, loginErrorText, loginRows, loginServers, removeLoginQuestion, runsAsLoginLine } from './share-logins.js';
import {
  APPROVE_AGAIN_NOTE,
  GRANT_HELP,
  SECRET_NOTE,
  SETUP_STEPS,
  SETUP_WARNING,
  checkText,
  connectedText,
  expiryOf,
  graphExplorerRequest,
  libraryRows,
  microsoftErrorText,
  needsGrant,
  removeTenantQuestion,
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
let sharesAnswer = null; // the file-share settings as the server last answered them
let m365Answer = null; // the Microsoft 365 tenants and approved libraries as the server last answered them
let m365Editing = null; // the tenant whose secret is being replaced, or null when adding
let m365Grant = null; // what "Check" under the grant request asks again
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


if (!me.is_admin) {
  status.textContent = 'Only administrators can change the organisation settings.';
} else {
  const result = await api('GET', '/settings/sharing');
  if (result.ok) {
    show(result.data);
    $('settings').hidden = false;
    $('sharing-heading').hidden = false;
  } else {
    showMessage(error, messageFor(result.error));
  }
  await showRegional();
  await showFiles();
  await showScanner();
  await showS3Storage();
  await showShares();
  await showMicrosoft365();
  await showGlobal();
}

function show(settings) {
  $('anyone-links').checked = settings.anyone_links;
  $('max-days').value = String(settings.anyone_link_max_days);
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
  const result = await api('PUT', '/settings/sharing', {
    anyone_links: $('anyone-links').checked,
    anyone_link_max_days: days,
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
      h('td', {}, String(answer.in_use?.[endpoint.name] ?? 0)),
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
        h('span', {}, root),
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
    `Stop approving ${root}? Libraries that read from it stop opening files at once, and their next check shows that the folder is no longer approved. Nothing on the share is changed.`,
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
  showTenants();
  showApproved();
  $('m365').hidden = false;
}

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
        h('td', {}, row.secret, row.warning ? h('small', { class: 'meta' }, ' ', row.warning) : null),
        h(
          'td',
          {},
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
        {},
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
  const sure = await confirmDialog(removeTenantQuestion(tenant.name), 'Remove connection');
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
