// A site's home page: a short introduction (description, kind, hub, owners), the libraries as
// cards and the files changed lately across them. Everything administrative sits in one
// "Manage site" menu for the people who may use it; members see none of it.

import {
  api,
  directoryRow,
  formatDate,
  h,
  kindLabel,
  libraryKindChoices,
  messageFor,
  offerRequest,
  pageFor,
  queryId,
  can,
  confirmDialog,
  deleteLibraryText,
  quotaSubmit,
  quotaText,
  usagePercent,
  requireMe,
  seg,
  setupTopbar,
  showCrumbs,
  showMessage,
  siteChrome,
} from './common.js';
import { setupMenu } from './menu.js';
import { showToast } from './toast.js';
import { buildUndo, performUndo } from './undo.js';
import { relativeTime } from './files.js';
import { libraryCardModel, libraryIcon, listCardModel, ownerChip, recentAcrossLibraries, recentIcon } from './site-home.js';
import { checklistModel, newlyDone, readWelcome, showChecklist, unsetParts, unsetText, writeWelcome } from './new-site.js';
import { sparks } from './quests.js';
import { motionNow } from './flee.js';
import { settle, settleAll } from './skeleton.js';
import { setupTour } from './tour.js';
import {
  overwriteNote,
  shareConnectErrorText,
  sharePointWriteChoice,
  sourceWriteErrorText,
  validBucket,
  validPrefix,
  validRepository,
  validSharePath,
} from './source-panel.js';
import { CONNECT_HINT, CONNECT_SENTENCE } from './sharepoint.js';
import { shareConnectBody, shareModeNote } from './share-writes.js';

const $ = (id) => document.getElementById(id);
const error = $('error');

/** How many libraries' first pages "Recent in this site" reads, and how many kinds are asked. */
const RECENT_LIBRARIES = 6;
const KINDS_ASKED = 24;
const RECENT_SHOWN = 8;

const me = await requireMe();
setupTopbar(me, error);
const siteId = queryId(location.search);
const MISSING = 'This site does not exist, or you do not have access to it.';
const ARCHIVED = 'This site is archived. It can be read but not changed.';
if (!siteId) fail(MISSING);

const here = await showCrumbs($('crumbs'), siteId, { linkLast: false });
if (!here) {
  offerRequest(error, siteId);
  fail(MISSING);
}
const site = here.path[here.path.length - 1];
let info = (await siteChrome(siteId, { currentId: siteId, footer: true })).site;
$('title').textContent = site.name;
document.title = `${site.name} — ShareCraft`;
const manageSite = can(here.access, 'manage_site');
const manageAccess = can(here.access, 'manage_access');

// What was done is said in a toast (refusals stay in the dialog or above the page).
const announce = (text) => showToast(text);

// Get started (round 24, drawn further down): arriving from the New site wizard (`welcome=1`),
// and the parts it could not set (`unset`). Both leave the address once read.
const params = new URLSearchParams(location.search);
const welcome = params.get('welcome') === '1';
const unset = unsetParts(params.get('unset'));
if (welcome || params.has('unset')) history.replaceState(null, '', `${location.pathname}?id=${seg(siteId)}${location.hash}`);
let libraryFacts = null; // what showLibraries found: { count, files, first }
let checklistFacts = null; // people, look and hubs, read for owners only
let newLibraryButton = null; // the New library card's button, which the checklist opens too
let listTypes = null;
const mayGetStarted = () => manageSite && !info?.archived && !readWelcome(me.id, siteId).dismissed;

// ---- Manage site: one menu, shown only to people who may use something in it ----

$('settings-link').href = `/site-settings.html?id=${seg(siteId)}`;
$('look-link').href = `/site-look.html?id=${seg(siteId)}`;
$('access-link').href = `/access.html?id=${seg(siteId)}`;
$('groups-link').href = `/groups.html?site=${seg(siteId)}`;
$('explorer-link').href = `/explorer.html?root=${seg(siteId)}`;
$('bin-link').href = `/bin.html?site=${seg(siteId)}`;
$('settings-link').hidden = !(manageSite || me.is_admin);
$('look-link').hidden = !manageSite;
$('access-link').hidden = !manageAccess;
$('groups-link').hidden = !manageSite;
$('explorer-link').hidden = !manageAccess;
$('bin-link').hidden = !(manageSite || manageAccess);
// Usage is shown to people who manage the site; administrators may set the quota anywhere.
$('quota-item').hidden = !(manageSite || me.is_admin);
const mayManage = manageSite || manageAccess || me.is_admin;
$('manage-wrap').hidden = !mayManage;
if (mayManage) setupMenu($('manage-button'), $('manage-menu'));

/** Opens `dialog` with `first` focused; focus goes back to the Manage site button when it closes. */
function openDialog(dialog, first, back = $('manage-button')) {
  dialog.showModal();
  first?.focus();
  dialog.addEventListener('close', () => back?.isConnected && back.focus(), { once: true });
}

// ---- the introduction: description, kind and hub as chips, owners as avatar chips ----

/**
 * What the site is: its description, kind, hub and owners, and the archived banner. Also whether
 * the hub entry of Manage site is offered: people who manage the site may join it to a hub or
 * leave the one it joined; a hub joins none, and an archived site cannot change its hub.
 */
function showAbout() {
  if (!info) return;
  $('about').hidden = false;
  $('description').textContent = info.description ?? '';
  $('description').hidden = !info.description;
  $('kind-chip').textContent = kindLabel(info.kind);
  const hubChip = $('hub-chip');
  hubChip.hidden = !(info.is_hub || info.hub);
  if (info.is_hub) hubChip.replaceChildren('Hub: other sites can join it');
  else if (info.hub) hubChip.replaceChildren('In the hub ', h('a', { href: pageFor('site', info.hub.id) }, info.hub.name));
  const owners = info.owners ?? [];
  $('owners-row').hidden = owners.length === 0;
  $('owners').replaceChildren(...owners.map((name) => ownerChip(name)));
  $('archived-banner').hidden = !info.archived;
  if (info.archived?.at) {
    $('archived-banner').replaceChildren(
      ARCHIVED,
      ' ',
      h('small', {}, `Archived ${formatDate(info.archived.at)}${info.archived.by ? ` by ${info.archived.by}` : ''}.`),
    );
  }
  $('hub-item').hidden = !(can(info.access, 'manage_site') && !info.is_hub && !info.archived);
  // Owners are told on the page itself when the site is nearly full; the figures are in Storage quota.
  const warning = manageSite && info.used !== undefined && info.quota_warning;
  $('storage-warning').hidden = !warning;
  if (warning) $('storage-warning').textContent = quotaText(info);
}

/** Reads the site and its bars again (after its hub or quota changed) and draws the introduction. */
async function refreshSite(fallback) {
  info = (await siteChrome(siteId, { currentId: siteId, footer: true })).site ?? fallback ?? info;
  showAbout();
  showGetStarted();
}

showAbout();
settle($('about'), { drawn: Boolean(info) }); // its placeholder goes (skeleton.js)

// ---- Join or leave a hub… ----

$('hub-item').addEventListener('click', async () => {
  showMessage($('hub-error'), '');
  const joined = info?.hub;
  $('leave-hub').hidden = !joined;
  $('join-hub').hidden = true;
  $('hub-field').hidden = true;
  $('hub-close').textContent = 'Cancel';
  if (joined) {
    $('hub-text').replaceChildren('This site has joined the hub ', h('strong', {}, joined.name), '. Leaving it takes the hub’s navigation off this site.');
    openDialog($('hub-dialog'), $('hub-close'));
    return;
  }
  const hubs = await api('GET', '/hubs');
  const choices = hubs.ok ? hubs.data.filter((hub) => hub.id !== siteId) : [];
  $('hub-choice').replaceChildren(...choices.map((hub) => h('option', { value: hub.id }, hub.name)));
  $('hub-field').hidden = choices.length === 0;
  $('join-hub').hidden = choices.length === 0;
  if (!hubs.ok) $('hub-text').textContent = messageFor(hubs.error);
  else if (choices.length === 0) {
    $('hub-text').textContent = 'There is no hub you can join this site to.';
    $('hub-close').textContent = 'Close';
  } else $('hub-text').textContent = 'A site in a hub shows the hub’s navigation and is listed on the hub’s page.';
  openDialog($('hub-dialog'), choices.length ? $('hub-choice') : $('hub-close'));
});

/** Joins the hub `hub`, or leaves the one joined (`null`); refusals stay in the dialog. */
async function setHub(hub) {
  showMessage($('hub-error'), '');
  const result = await api('PUT', `/sites/${seg(siteId)}/joined-hub`, { hub });
  if (!result.ok) return showMessage($('hub-error'), messageFor(result.error));
  $('hub-dialog').close();
  await refreshSite(result.data);
  announce(info?.hub ? `This site joined the hub ${info.hub.name}.` : 'This site left its hub.');
}

$('hub-close').addEventListener('click', () => $('hub-dialog').close());
$('hub-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  if ($('hub-choice').value) await setHub($('hub-choice').value);
});
$('leave-hub').addEventListener('click', () => setHub(null));

// ---- Storage quota… ----

/**
 * Fills the storage dialog: for people who manage the site what it holds against its quota
 * (warning from 90%); administrators get the field to set or remove the quota too, and where
 * they do not manage the site, the field without the figures.
 */
async function fillStorage() {
  let data = info;
  if (manageSite && (!data || data.used === undefined)) {
    const result = await api('GET', `/sites/${seg(siteId)}`);
    if (result.ok) data = result.data;
  }
  const known = manageSite && data && data.used !== undefined;
  const text = $('storage-text');
  text.textContent = known ? quotaText(data) : 'The current quota and usage are shown to people who manage this site.';
  text.className = known && data.quota_warning ? 'note' : 'meta';
  const percent = known ? usagePercent(data.used, data.quota) : null;
  const bar = $('storage-bar');
  bar.hidden = percent === null;
  if (percent !== null) {
    bar.value = percent;
    bar.textContent = `${percent}%`;
    bar.setAttribute('aria-label', `${percent}% of the storage quota used`);
    bar.classList.toggle('warn', Boolean(data.quota_warning));
  }
  for (const id of ['quota-field', 'quota-set']) $(id).hidden = !me.is_admin;
  // There is nothing to remove where the site is known to have no quota.
  $('quota-remove').hidden = !me.is_admin || (known && data.quota == null);
  $('quota-close').textContent = me.is_admin ? 'Cancel' : 'Close';
  if (me.is_admin) $('quota-gb').value = known && data.quota != null ? String(Math.round((data.quota / 1024 ** 3) * 100) / 100) : '';
}

$('quota-item').addEventListener('click', async () => {
  showMessage($('quota-error'), '');
  await fillStorage();
  openDialog($('quota-dialog'), me.is_admin ? $('quota-gb') : $('quota-close'));
});
$('quota-close').addEventListener('click', () => $('quota-dialog').close());

/** Sets the quota to `bytes` (null for none); the dialog closes and says what changed. */
async function putQuota(bytes) {
  const result = await api('PUT', `/sites/${seg(siteId)}/quota`, { bytes });
  if (!result.ok) return showMessage($('quota-error'), messageFor(result.error));
  $('quota-dialog').close();
  if (manageSite) await refreshSite();
  announce(bytes === null ? 'The quota was removed.' : 'The quota was set.');
}

$('quota-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  showMessage($('quota-error'), '');
  const asked = quotaSubmit($('quota-gb').value, { blind: true });
  if (asked.error) return showMessage($('quota-error'), asked.error);
  await putQuota(asked.bytes);
});

$('quota-remove').addEventListener('click', async () => {
  showMessage($('quota-error'), '');
  const sure = await confirmDialog('Remove the storage quota of this site? It will then have no limit.', 'Remove quota');
  if (sure) await putQuota(null);
  else $('quota-remove').focus();
});

// ---- New library: a card-shaped button opening a dialog ----

// A new library is a document, image or template library; administrators may make asset libraries.
$('library-kind').replaceChildren(
  ...libraryKindChoices(me.is_admin).map((choice) => h('option', { value: choice.value }, choice.label)),
);
const mayAddLibrary = () => manageSite && !info?.archived;
const mayAddList = () => manageSite && !info?.archived;

function githubLibraryChosen() {
  return document.querySelector('input[name="library-source"]:checked')?.value === 'github';
}

function showGithubLibraryFields() {
  const chosen = githubLibraryChosen();
  $('github-library-fields').hidden = !chosen;
  $('github-repository').required = chosen;
}

// The approved S3 storage names, as the server gives them: null until they are read.
let s3Storage = null;
let s3StorageFailed = false;
// The approved SharePoint libraries, as the server gives them (id, name, site): null until read.
let sharePointLibraries = null;
let sharePointFailed = false;

function s3LibraryChosen() {
  return document.querySelector('input[name="library-source"]:checked')?.value === 's3';
}

/** The submit button is off while S3 storage is chosen but none can be used. */
function updateSubmitState() {
  const blocked = s3LibraryChosen() && (s3StorageFailed || s3Storage === null || s3Storage.length === 0);
  const noSharePoint = sharePointLibraryChosen() && (sharePointFailed || sharePointLibraries === null || sharePointLibraries.length === 0);
  $('new-library-submit').disabled = blocked || noSharePoint;
}

async function showS3LibraryFields() {
  const chosen = s3LibraryChosen();
  $('s3-library-fields').hidden = !chosen;
  $('s3-endpoint').required = chosen;
  $('s3-bucket').required = chosen;
  $('s3-key-id').required = chosen;
  $('s3-secret').required = chosen;
  if (chosen && s3Storage === null) {
    const result = await api('GET', '/s3/endpoints');
    s3StorageFailed = !result.ok || !Array.isArray(result.data);
    s3Storage = s3StorageFailed ? null : result.data.map((entry) => entry.name);
    $('s3-endpoint').replaceChildren(...(s3Storage ?? []).map((name) => h('option', { value: name }, name)));
  }
  const none = chosen && !s3StorageFailed && (s3Storage ?? []).length === 0;
  const failed = chosen && s3StorageFailed;
  showMessage(
    $('s3-none'),
    none
      ? 'An administrator must approve S3 storage under Sharing settings first.'
      : failed ? 'The approved storage could not be loaded. Choose S3 storage again to retry.' : '',
  );
  $('s3-none').hidden = !(none || failed);
  $('s3-endpoint').hidden = none || failed;
  updateSubmitState();
}

/** Only an administrator is offered the choice of read and write; others connect read-only. */
function showS3ModeChoice() {
  $('s3-mode-set').hidden = !(me.is_admin === true && s3LibraryChosen());
  showS3ModeNote();
}

/** The charge sentence is said only while Read and write is chosen; Read only says what it does. */
function showS3ModeNote() {
  $('s3-mode-note').textContent = s3Mode() === 'read_write'
    ? 'What people add and change here is saved in the bucket, and your provider may charge for each change.'
    : 'ShareCraft only reads from the bucket.';
}

const s3Mode = () => (me.is_admin === true ? document.querySelector('input[name="s3-mode"]:checked')?.value : null) ?? 'read_only';
for (const choice of document.querySelectorAll('input[name="s3-mode"]')) choice.addEventListener('change', showS3ModeNote);

/** The sentence for a refused S3 library, in place. */
function s3ErrorText(result) {
  const write = sourceWriteErrorText(result.error, result.data);
  if (write) return write;
  if (result.error === 's3_endpoint_not_approved') {
    return 'That storage is not approved. Ask an administrator to approve it under Sharing settings.';
  }
  if (result.error === 's3_place_in_use') return 'Another library already reads that folder of this bucket.';
  if (typeof result.data?.message === 'string') return result.data.message;
  return messageFor(result.error);
}

function shareLibraryChosen() {
  return document.querySelector('input[name="library-source"]:checked')?.value === 'share';
}

function showShareLibraryFields() {
  const chosen = shareLibraryChosen();
  $('share-library-fields').hidden = !chosen;
  $('share-path').required = chosen;
  // Only an administrator is offered the choice; read and write is the default (D154).
  $('share-mode-set').hidden = !(chosen && me.is_admin === true);
  showShareModeNote();
}

const shareMode = () => document.querySelector('input[name="share-mode"]:checked')?.value ?? 'read_write';

function showShareModeNote() {
  $('share-mode-note').textContent = shareModeNote(shareMode(), me.is_admin === true);
}

for (const choice of document.querySelectorAll('input[name="share-mode"]')) choice.addEventListener('change', showShareModeNote);

function sharePointLibraryChosen() {
  return document.querySelector('input[name="library-source"]:checked')?.value === 'sharepoint';
}

$('sharepoint-sentence').textContent = CONNECT_SENTENCE;

/** Only an administrator is offered Read and write; everyone else connects read-only. */
const sharePointMode = () => {
  const chosen = document.querySelector('input[name="sharepoint-mode"]:checked')?.value;
  return sharePointWriteChoice(me.is_admin === true).some((choice) => choice.value === chosen) ? chosen : 'read_only';
};

/** The hint says what the chosen mode does with the files. */
function showSharePointModeNote() {
  $('sharepoint-hint').textContent = sharePointMode() === 'read_write'
    ? 'Files stay in SharePoint. What people add and change here is saved to SharePoint, and ShareCraft keeps a copy of the files on this server. ShareCraft checks the library first.'
    : CONNECT_HINT;
}
for (const choice of document.querySelectorAll('input[name="sharepoint-mode"]')) {
  choice.addEventListener('change', showSharePointModeNote);
}
showSharePointModeNote();

async function showSharePointLibraryFields() {
  const chosen = sharePointLibraryChosen();
  $('sharepoint-library-fields').hidden = !chosen;
  $('sharepoint-mode-set').hidden = !(chosen && sharePointWriteChoice(me.is_admin === true).length > 1);
  $('sharepoint-approval').required = chosen;
  if (chosen && sharePointLibraries === null) {
    const result = await api('GET', '/sharepoint/libraries');
    sharePointFailed = !result.ok || !Array.isArray(result.data);
    sharePointLibraries = sharePointFailed ? null : result.data;
    $('sharepoint-approval').replaceChildren(
      ...(sharePointLibraries ?? []).map((entry) => h('option', { value: entry.id }, `${entry.name} (${entry.site})`)),
    );
  }
  const none = chosen && !sharePointFailed && (sharePointLibraries ?? []).length === 0;
  const failed = chosen && sharePointFailed;
  showMessage(
    $('sharepoint-none'),
    none
      ? 'An administrator must approve a SharePoint library under Sharing settings first.'
      : failed ? 'The approved libraries could not be loaded. Choose SharePoint library again to retry.' : '',
  );
  $('sharepoint-none').hidden = !(none || failed);
  $('sharepoint-approval').hidden = none || failed;
  updateSubmitState();
}

/** The sentence for a refused SharePoint library: the server's own words where it gives them. */
function sharePointErrorText(result) {
  if (typeof result.data?.message === 'string' && result.data.message !== '') return result.data.message;
  if (result.error === 'invalid_request') return 'Check the folder. Write it like Reports/2026, without . or .. in it.';
  return messageFor(result.error);
}

/** Makes a library that shows an approved SharePoint library or a folder of it (read-only unless an administrator chose Read and write). */
async function createSharePointLibrary(name, say) {
  const approval = $('sharepoint-approval').value;
  if (!approval) return say('Choose the SharePoint library.', $('sharepoint-approval'));
  say('');
  $('new-library-submit').disabled = true;
  const body = { name, approval, kind: $('library-kind').value, mode: sharePointMode() };
  const folder = $('sharepoint-folder').value.trim();
  if (folder) body.folder = folder;
  const result = await api('POST', `/sites/${seg(siteId)}/libraries/sharepoint`, body);
  updateSubmitState();
  if (result.ok) {
    location.assign(pageFor('library', result.data.id));
    return;
  }
  say(sharePointErrorText(result), result.error === 'sharepoint_folder_not_found' ? $('sharepoint-folder') : null);
}

for (const choice of document.querySelectorAll('input[name="library-source"]')) {
  choice.addEventListener('change', () => {
    showGithubLibraryFields();
    showS3LibraryFields();
    showS3ModeChoice();
    showShareLibraryFields();
    showSharePointLibraryFields();
  });
}

/** Clears the secret field whenever the dialog closes, however it closes. */
function clearS3Secret() {
  $('s3-secret').value = '';
}

$('new-library-cancel').addEventListener('click', () => $('new-library-dialog').close());
$('new-library-dialog').addEventListener('close', clearS3Secret);
addEventListener('pagehide', clearS3Secret);
$('new-library').addEventListener('submit', async (event) => {
  event.preventDefault();
  const say = (text, field = null) => {
    showMessage($('new-library-error'), text);
    if (field) field.focus();
    else if (text) $('new-library-error').focus();
  };
  const name = $('library-name').value.trim();
  if (!name) {
    return say('Give the library a name.', $('library-name'));
  }
  if (s3LibraryChosen()) return createS3Library(name, say);
  if (shareLibraryChosen()) return createShareLibrary(name, say);
  if (sharePointLibraryChosen()) return createSharePointLibrary(name, say);
  const fromGithub = githubLibraryChosen();
  const repository = $('github-repository').value.trim();
  if (fromGithub && !validRepository(repository)) {
    return say('Write the repository as owner/repository, not as a web address.', $('github-repository'));
  }
  say('');
  $('new-library-submit').disabled = true;
  let result;
  let sentGithubToken = false;
  if (fromGithub) {
    const body = { name, repository, kind: $('library-kind').value };
    const branch = $('github-branch').value.trim();
    const folder = $('github-folder').value.trim();
    if (branch) body.branch = branch;
    if (folder) body.folder = folder;
    const tokenField = $('github-token');
    sentGithubToken = tokenField.value !== '';
    if (sentGithubToken) body.token = tokenField.value;
    tokenField.value = '';
    result = await api('POST', `/sites/${seg(siteId)}/libraries/github`, body);
  } else {
    result = await api('POST', `/sites/${seg(siteId)}/libraries`, { name, kind: $('library-kind').value });
  }
  $('new-library-submit').disabled = false;
  if (result.ok) location.assign(pageFor('library', result.data.id));
  else {
    const text = fromGithub && result.error === 'invalid_request'
      ? 'Check the repository, branch, folder and token, then try again.'
      : messageFor(result.error);
    say(`${text}${sentGithubToken ? ' Retype the token before trying again.' : ''}`);
  }
});

/**
 * Makes a library read from an S3 bucket. The secret access key is read once, cleared from its
 * field before the request, and never kept in a variable, storage or an error message.
 */
async function createS3Library(name, say) {
  const bucketField = $('s3-bucket');
  const prefixField = $('s3-prefix');
  const keyField = $('s3-key-id');
  const secretField = $('s3-secret');
  const endpoint = $('s3-endpoint').value;
  const bucket = bucketField.value.trim();
  const prefix = prefixField.value.trim();
  const keyId = keyField.value.trim();
  const bucketCheck = validBucket(bucket);
  if (!bucketCheck.ok) return say(bucketCheck.reason, bucketField);
  const prefixCheck = validPrefix(prefix);
  if (!prefixCheck.ok) return say(prefixCheck.reason, prefixField);
  if (!endpoint) return say('Choose the storage.', $('s3-endpoint'));
  if (keyId === '') return say('Give the access key ID.', keyField);
  if (secretField.value === '') return say('Give the secret access key.', secretField);
  say('');
  $('new-library-submit').disabled = true;
  const body = {
    name,
    endpoint,
    bucket,
    access_key_id: keyId,
    secret_access_key: secretField.value,
    kind: $('library-kind').value,
  };
  if (s3Mode() === 'read_write') body.mode = 'read_write';
  if (prefix) body.prefix = prefix;
  secretField.value = '';
  const result = await api('POST', `/sites/${seg(siteId)}/libraries/s3`, body);
  delete body.secret_access_key;
  updateSubmitState();
  if (result.ok) {
    // A storage that cannot refuse a conflicting save is told to the person before they go on.
    const note = body.mode === 'read_write' && result.data?.source?.conditional !== 'yes'
      ? overwriteNote(result.data?.source?.conditional)
      : '';
    if (note === '') {
      location.assign(pageFor('library', result.data.id));
      return;
    }
    $('new-library-note').textContent = `The library was created. ${note}`;
    $('new-library-open').href = pageFor('library', result.data.id);
    $('new-library-done').hidden = false;
    $('new-library-submit').hidden = true;
    $('new-library-cancel').hidden = true;
    $('new-library-open').focus();
    return;
  }
  const field = result.data?.reason === 'prefix' ? prefixField : result.data?.reason === 'bucket' ? bucketField : null;
  // A key that cannot write: the person may connect the library read-only instead.
  $('s3-readonly-row').hidden = result.error !== 's3_not_writable';
  say(`${s3ErrorText(result)} Retype the secret access key before trying again.`, field);
}

/** The sentence for a refused file-share library: the server's own words where it gives them. */
function shareErrorText(result) {
  if (result.error === 'share_not_approved') {
    return 'That folder is not approved. Ask an administrator to approve this folder under Sharing settings.';
  }
  if (result.error === 'invalid_request') {
    return typeof result.data?.message === 'string'
      ? result.data.message
      : 'This kind of library cannot be read from a file share. Choose a document or image library.';
  }
  if (typeof result.data?.message === 'string') return result.data.message;
  return shareConnectErrorText(result.error) || messageFor(result.error);
}

/** Makes a library that shows a folder of a file share: read and write by default (D154). */
async function createShareLibrary(name, say) {
  const pathField = $('share-path');
  const path = pathField.value.trim();
  const check = validSharePath(path);
  if (!check.ok) return say(check.reason, pathField);
  say('');
  $('new-library-submit').disabled = true;
  const result = await api(
    'POST',
    `/sites/${seg(siteId)}/libraries/share`,
    shareConnectBody({ name, path, kind: $('library-kind').value, mode: shareMode(), isAdmin: me.is_admin === true }),
  );
  $('new-library-submit').disabled = false;
  if (result.ok) {
    location.assign(pageFor('library', result.data.id));
    return;
  }
  // The refusal is read where it appears: the error line takes the focus.
  say(shareErrorText(result));
}

$('s3-readonly-instead').addEventListener('click', () => {
  document.querySelector('input[name="s3-mode"][value="read_only"]').checked = true;
  $('s3-readonly-row').hidden = true;
  showS3ModeNote();
  showMessage($('new-library-error'), 'Read only is chosen. Retype the secret access key, then create the library.');
  $('s3-secret').focus();
});

function newLibraryCard() {
  const button = h(
    'button',
    { type: 'button', class: 'new-card' },
    h('span', { class: 'new-plus', 'aria-hidden': 'true' }, '+'),
    'New library',
  );
  button.addEventListener('click', () => {
    $('library-name').value = '';
    $('library-kind').value = 'document';
    document.querySelector('input[name="library-source"][value="empty"]').checked = true;
    for (const id of ['github-repository', 'github-branch', 'github-folder', 'github-token']) $(id).value = '';
    for (const id of ['s3-bucket', 's3-prefix', 's3-key-id']) $(id).value = '';
    clearS3Secret();
    $('share-path').value = '';
    document.querySelector('input[name="share-mode"][value="read_write"]').checked = true;
    $('sharepoint-folder').value = '';
    document.querySelector('input[name="sharepoint-mode"][value="read_only"]').checked = true;
    showSharePointModeNote();
    showShareLibraryFields();
    showSharePointLibraryFields();
    showGithubLibraryFields();
    showS3LibraryFields();
    document.querySelector('input[name="s3-mode"][value="read_only"]').checked = true;
    $('s3-readonly-row').hidden = true;
    showS3ModeChoice();
    showMessage($('new-library-error'), '');
    $('new-library-done').hidden = true;
    $('new-library-submit').hidden = false;
    $('new-library-cancel').hidden = false;
    openDialog($('new-library-dialog'), $('library-name'), button);
  });
  newLibraryButton = button;
  return h('li', { class: 'library-card new' }, button);
}

// ---- Lists: shown beside libraries, with creation only for site managers ----

async function loadListTypes() {
  if (listTypes !== null) return listTypes;
  const result = await api('GET', `/types?site=${seg(siteId)}`);
  listTypes = result.ok ? result.data : [];
  if (!result.ok) showMessage($('new-list-error'), messageFor(result.error));
  return listTypes;
}

async function openNewList(button) {
  $('list-name').value = '';
  $('list-description').value = '';
  showMessage($('new-list-error'), '');
  const types = await loadListTypes();
  $('list-type').replaceChildren(...types.map((type) => h('option', { value: type.id }, type.name)));
  $('list-type-note').textContent = types.length
    ? 'A list has one content type. Its item form follows that type.'
    : 'Make a content type under Columns and types before making a list.';
  $('list-type').hidden = types.length === 0;
  $('new-list-submit').disabled = types.length === 0;
  openDialog($('new-list-dialog'), types.length ? $('list-name') : $('new-list-cancel'), button);
}

function newListCard() {
  const button = h(
    'button',
    { type: 'button', class: 'new-card' },
    h('span', { class: 'new-plus', 'aria-hidden': 'true' }, '+'),
    'New list',
  );
  button.addEventListener('click', () => openNewList(button));
  return h('li', { class: 'library-card new' }, button);
}

function listCard(list) {
  const model = listCardModel(list);
  const heading = model.href
    ? h('a', { class: 'card-link', href: model.href }, model.name)
    : h('span', {}, model.name);
  return h(
    'li',
    { class: `library-card${model.unavailable ? ' unavailable' : ''}` },
    h('span', { class: 'lib-pic list-pic', 'aria-hidden': 'true' }, '≡'),
    h(
      'div',
      { class: 'lib-body' },
      h('h3', {}, heading),
      h('p', { class: 'lib-facts' }, model.status),
    ),
  );
}

async function showLists() {
  const result = await api('GET', `/sites/${seg(siteId)}/lists`);
  if (!result.ok) {
    showMessage($('lists-error'), messageFor(result.error));
    return;
  }
  const lists = Array.isArray(result.data) ? result.data : [];
  $('lists').replaceChildren(...lists.map(listCard), ...(mayAddList() ? [newListCard()] : []));
  $('lists-empty').hidden = lists.length > 0 || mayAddList();
}

$('new-list-cancel').addEventListener('click', () => $('new-list-dialog').close());
$('new-list').addEventListener('submit', async (event) => {
  event.preventDefault();
  const name = $('list-name').value.trim();
  const type = $('list-type').value;
  if (!name) {
    showMessage($('new-list-error'), 'Give the list a name.');
    return $('list-name').focus();
  }
  if (!type) {
    showMessage($('new-list-error'), 'Choose a content type.');
    return $('list-type').focus();
  }
  showMessage($('new-list-error'), '');
  $('new-list-submit').disabled = true;
  const result = await api('POST', `/sites/${seg(siteId)}/lists`, {
    name,
    type,
    description: $('list-description').value.trim(),
  });
  $('new-list-submit').disabled = false;
  if (result.ok) return location.assign(pageFor('list', result.data.id));
  showMessage($('new-list-error'), messageFor(result.error));
  $('new-list-error').focus();
});

// ---- the libraries as cards, and the files changed lately across them ----

/** The libraries of the site the person can see, their kinds and first pages, then both sections. */
async function showLibraries() {
  const result = await api('GET', `/nodes/${seg(siteId)}/children?limit=500`);
  if (!result.ok) {
    showMessage(error, messageFor(result.error));
    return;
  }
  const libraries = result.data.items.filter((item) => item.kind === 'library');
  const read = libraries.slice(0, RECENT_LIBRARIES);
  // The kinds (a library the person sees only in part answers nothing) and a few first pages, together.
  const [kinds, pages] = await Promise.all([
    Promise.all(
      libraries.map((library, index) =>
        library.access && index < KINDS_ASKED ? api('GET', `/libraries/${seg(library.id)}`) : null,
      ),
    ),
    Promise.all(read.map((library) => api('GET', `/nodes/${seg(library.id)}/children?limit=100`))),
  ]);
  const models = libraries.map((library, index) => {
    const page = index < read.length && pages[index].ok ? pages[index].data : null;
    return libraryCardModel({
      ...library,
      kind: kinds[index]?.ok ? kinds[index].data.kind : undefined,
      count: page ? page.items.length : undefined,
      more: Boolean(page?.next),
    });
  });
  libraryFacts = {
    count: libraries.length,
    files: read.some((library, index) => pages[index].ok && pages[index].data.items.some((item) => item.kind === 'document')),
    first: libraries.find((library) => library.access) ?? null,
  };
  $('empty').hidden = libraries.length > 0 || mayAddLibrary();
  $('libraries').replaceChildren(...models.map(libraryCard), ...(mayAddLibrary() ? [newLibraryCard()] : []));
  showRecent(read.map((library, index) => ({ library, items: pages[index].ok ? pages[index].data.items : [] })));
  showGetStarted();
}

/** One library card: its icon, name (the card's one link), kind, count and access; owners get Actions. */
function libraryCard(model) {
  const marks = [
    model.limited ? h('span', { class: 'mark' }, 'Limited access') : null,
    model.ownPermissions ? h('span', { class: 'mark' }, 'Own permissions') : null,
  ].filter(Boolean);
  const facts = [model.kind, model.count].filter(Boolean).join(' · ');
  return h(
    'li',
    { class: 'library-card' },
    h('span', { class: 'lib-pic' }, libraryIcon(model.icon)),
    h(
      'div',
      { class: 'lib-body' },
      h('h3', {}, h('a', { class: 'card-link', href: model.href }, model.name)),
      h('p', { class: 'lib-facts' }, facts),
      marks.length ? h('p', { class: 'card-badges' }, ...marks) : null,
    ),
    // People who manage the site may delete a library (to the recycle bin), unless it is archived.
    mayAddLibrary() ? libraryActions(model) : null,
  );
}

/** The small Actions menu of a library card: Delete, which asks first, naming the library. */
function libraryActions(model) {
  const menuId = `library-menu-${model.id}`;
  const button = h(
    'button',
    { type: 'button', class: 'plain menu-button dots', 'aria-label': `Actions for ${model.name}` },
    h('span', { 'aria-hidden': 'true' }, '⋯'),
  );
  const remove = h('button', { type: 'button', role: 'menuitem', class: 'danger' }, 'Delete');
  const menu = h('ul', { id: menuId, class: 'menu end', 'aria-label': `Actions for ${model.name}` }, h('li', { role: 'none' }, remove));
  remove.addEventListener('click', async () => {
    showMessage(error, '');
    if (!(await confirmDialog(deleteLibraryText(model.name), 'Delete library'))) return button.focus();
    const result = await api('DELETE', `/nodes/${seg(model.id)}`);
    if (!result.ok) {
      showMessage(error, messageFor(result.error));
      return button.focus();
    }
    info = (await siteChrome(siteId, { currentId: siteId, footer: true })).site ?? info;
    showAbout();
    await showLibraries();
    $('libraries').querySelector('.card-link, .new-card')?.focus();
    // Asked first, then undoable for a while: Undo restores it from the recycle bin.
    const undo = buildUndo({ op: 'delete', done: [model.id] }, [{ id: model.id, name: model.name }]);
    showToast(`Deleted the library ${model.name}`, {
      action: {
        label: 'Undo',
        run: async () => {
          const outcome = await performUndo(undo, api);
          info = (await siteChrome(siteId, { currentId: siteId, footer: true })).site ?? info;
          showAbout();
          await showLibraries();
          showToast(outcome.message, { kind: outcome.ok ? 'ok' : 'error' });
        },
      },
    });
  });
  const wrap = h('div', { class: 'menu-wrap lib-actions' }, button, menu);
  setupMenu(button, menu);
  return wrap;
}

/** "Recent in this site": the files changed last in the first pages of `lists`, with their library. */
function showRecent(lists) {
  const files = recentAcrossLibraries(lists, RECENT_SHOWN);
  $('recent-empty').hidden = files.length > 0;
  $('recent').replaceChildren(
    ...files.map((file) =>
      h(
        'li',
        { class: 'recent-file' },
        recentIcon(file),
        h(
          'span',
          { class: 'recent-text' },
          h('a', { href: file.href, title: file.name }, file.name),
          h(
            'small',
            {},
            file.libraryName ? `${file.libraryName} · ` : '',
            h('time', { datetime: file.at, title: formatDate(file.at) }, relativeTime(file.at)),
          ),
        ),
      ),
    ),
  );
}

// ---- Get started: a checklist for the owners of a new site (round 24) ----

/** People, the look and the hubs, for the checklist: read once, again after something changed them. */
async function readChecklistFacts() {
  const [groups, access, look, hubs] = await Promise.all([
    api('GET', `/sites/${seg(siteId)}/groups`),
    manageAccess ? api('GET', `/nodes/${seg(siteId)}/access`) : null,
    api('GET', `/sites/${seg(siteId)}/look/settings`),
    api('GET', '/hubs'),
  ]);
  const siteGroups = groups.ok ? groups.data : [];
  const inGroups = siteGroups.reduce((sum, group) => sum + (Number(group.member_count) || 0), 0);
  // People and groups given access on the site itself, besides its own three groups (links are not people).
  const own = new Set(siteGroups.map((group) => group.id));
  const given = access?.ok ? access.data.assignments.filter((a) => a.principal.kind !== 'link' && !own.has(a.principal.id)).length : 0;
  checklistFacts = {
    people: inGroups + given,
    lookSet: look.ok ? look.data.look != null : false,
    hubs: hubs.ok ? hubs.data.filter((hub) => hub.id !== siteId).length : 0,
  };
}

/** Draws the Get started card, or hides it (see showChecklist). */
function showGetStarted() {
  const card = $('get-started');
  if (!checklistFacts || !libraryFacts || !mayGetStarted()) {
    card.hidden = true;
    return;
  }
  const model = checklistModel(info, {
    ...checklistFacts,
    files: libraryFacts.files,
    libraries: libraryFacts.count,
    baseline: readWelcome(me.id, siteId).baseline ?? undefined,
  });
  card.hidden = !showChecklist({ manages: manageSite, archived: Boolean(info?.archived), dismissed: false, welcome, complete: model.complete });
  if (card.hidden) return;
  // What was done since the last look: those ticks pop, the bar fills up to them, and finishing
  // the list sets off sparks.
  const seenKey = `sharecraft-gs-seen:${me.id}:${siteId}`;
  let seen = null;
  try {
    seen = JSON.parse(localStorage.getItem(seenKey) ?? 'null');
  } catch {
    seen = null;
  }
  const fresh = newlyDone(model, seen);
  try {
    localStorage.setItem(seenKey, JSON.stringify(model.items.filter((item) => item.done).map((item) => item.key)));
  } catch {
    // not kept: nothing is celebrated next time
  }
  const bar = $('gs-bar');
  bar.max = model.total;
  fillBar(bar, Math.max(0, model.done - fresh.length), model.done);
  $('gs-summary').textContent = model.summary;
  $('gs-list').replaceChildren(...model.items.map((item) => checklistItem(item, fresh.includes(item.key))));
  if (fresh.length && model.complete) setTimeout(() => sparks($('gs-bar')), 500);
}

/** Moves `bar` from `from` to `to` over half a second (at once without lively motion). */
function fillBar(bar, from, to) {
  if (from === to || motionNow() === 'off' || typeof requestAnimationFrame !== 'function') {
    bar.value = to;
    return;
  }
  const started = performance.now();
  const step = (now) => {
    const t = Math.min(1, (now - started) / 600);
    const eased = 1 - (1 - t) ** 3;
    bar.value = from + (to - from) * eased;
    if (t < 1) requestAnimationFrame(step);
  };
  bar.value = from;
  requestAnimationFrame(step);
}

/** One step of the checklist: a tick, what to do (a link, or a button for a dialog) and a hint. */
function checklistItem(item, fresh = false) {
  const label = `${item.label}${item.done ? ' (done)' : ''}`;
  const link = (href) => h('a', { class: 'gs-action', href }, label);
  const button = (run) => {
    const element = h('button', { type: 'button', class: 'gs-action' }, label);
    element.addEventListener('click', run);
    return element;
  };
  let action;
  if (item.key === 'people') action = link(manageAccess ? `/access.html?id=${seg(siteId)}` : `/groups.html?site=${seg(siteId)}`);
  else if (item.key === 'upload') {
    action = libraryFacts.first ? link(`${pageFor('library', libraryFacts.first.id)}#upload`) : button(() => newLibraryButton?.click());
  } else if (item.key === 'look') action = link(`/site-look.html?id=${seg(siteId)}`);
  else if (item.key === 'hub') action = button(() => $('hub-item').click());
  else action = button(() => newLibraryButton?.click());
  return h(
    'li',
    { class: `gs-item${item.done ? ' done' : ''}${fresh ? ' just-done' : ''}` },
    h('span', { class: 'gs-tick', 'aria-hidden': 'true' }, item.done ? '✓' : ''),
    h('span', { class: 'gs-text' }, action, h('span', { class: 'gs-hint' }, item.done ? 'Done.' : item.hint)),
  );
}

$('gs-dismiss').addEventListener('click', () => {
  writeWelcome(me.id, siteId, { dismissed: true });
  $('get-started').hidden = true;
  $('title').tabIndex = -1;
  $('title').focus();
  showToast('Get started is dismissed. Everything in it is in Manage site.');
});

if (mayGetStarted()) await readChecklistFacts();
await Promise.all([showLibraries(), showLists()]);
settle($('get-started'));
settleAll(); // whatever the page could not draw is put back as it was
// What the wizard could not set on the new site is said once, with the way to try again.
if (unset.length) {
  showToast(unsetText(unset), {
    kind: 'error',
    action: {
      label: 'Try again in Site settings',
      run: () => location.assign(`/site-settings.html?id=${seg(siteId)}#${unset[0]}`),
    },
  });
}
setInterval(() => {
  for (const time of $('recent').querySelectorAll('time')) time.textContent = relativeTime(time.dateTime);
}, 60_000);

// ---- on a hub's page: the sites that joined it which the person can see ----

if (info?.is_hub) {
  const result = await api('GET', `/hubs/${seg(siteId)}/sites`);
  if (result.ok) {
    $('members').hidden = false;
    $('members-empty').hidden = result.data.length > 0;
    $('member-sites').replaceChildren(...result.data.map(directoryRow));
  }
}

function fail(text) {
  settleAll();
  showMessage(error, text);
  throw new Error(text);
}

// The tour of a site, the first time (tour.js).
setupTour();
