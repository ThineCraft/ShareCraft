// A library's kind and settings, for the people who manage its site: description, kind (asset
// only for administrators), folders on or off, the file types it allows and blocks, and the
// largest file it takes. The server decides every change; refusals are shown as sentences.

import {
  api,
  bannerSrc,
  brandImageHref,
  can,
  confirmDialog,
  formatSize,
  h,
  libraryKindChoices,
  libraryKindLabel,
  libraryReasonText,
  megabytesText,
  messageFor,
  pageFor,
  parseMegabytes,
  parseTypeList,
  queryId,
  requireMe,
  seg,
  setupTopbar,
  showCrumbs,
  showMessage,
  siteChrome,
  typeListText,
} from './common.js';
import { mountFramer } from './framer.js';
import { applyHeroFrame, sameFrame } from './hero.js';
import { pickImage } from './image-picker.js';
import { studioLimits } from './look-studio.js';
import {
  modeSwitchText,
  blockedText,
  overwriteNote,
  relativeTime,
  sourceName,
  sourceSummary,
  sourceWriteErrorText,
  webhookInstructions,
  writeCheckText,
  writeCountsText,
} from './source-panel.js';
import { RESTRICTED_NOTE, SOURCE_DISCONNECT, SOURCE_INTRO, sharePointHiddenLines } from './sharepoint.js';
import { queuedKind, queueTexts } from './write-queue.js';
import { shareIntro } from './share-writes.js';

const $ = (id) => document.getElementById(id);
const error = $('error');
// The GitHub wording, kept so that showing an S3 library and then a GitHub one restores it exactly.
const SHARE_DISCONNECT =
  'Disconnect this file share? Its files leave this library and go to the recycle bin without their content. Nothing on the share is changed.';
const githubIntro = $('source-intro').textContent;
const githubDisconnect = $('disconnect-text').textContent;
const githubDisconnectButton = $('source-disconnect').textContent;
const VERSIONING = {
  enabled: 'This bucket keeps earlier versions',
  none: 'This bucket keeps no earlier versions',
};
const MISSING = 'This library does not exist, or you do not have access to it.';
const sourceError = (code) =>
  code === 'invalid_request'
    ? 'Check the branch, folder, poll interval and token, then try again.'
    : messageFor(code);

const me = await requireMe();
setupTopbar(me, error);
const libraryId = queryId(location.search);
if (!libraryId) fail(MISSING);
const here = await showCrumbs($('crumbs'), libraryId);
if (!here) fail(MISSING);
const self = here.path[here.path.length - 1];
if (self.kind !== 'library') {
  location.replace(pageFor(self.kind, self.id));
  await new Promise(() => {});
}
const first = await api('GET', `/libraries/${seg(libraryId)}`);
await siteChrome(here.path[0].id, {
  currentId: libraryId,
  hero: {
    library: libraryId,
    url: first.ok ? (first.data.hero_image?.url ?? null) : null,
    frame: first.ok ? (first.data.hero_frame ?? null) : null,
  },
});
if (!can(here.access, 'manage_site')) fail('Only the owners of this site can change the settings of its libraries.');
if (!first.ok) fail(first.status === 404 ? MISSING : messageFor(first.error));
let library = first.data;
/** The brand centre (its images and limits), fetched once when the banner picture picker first opens. */
let brand = null;
/** The saving of the banner picture's framing (one at a time). */
let frameSaveTimer = 0;
let frameSaving = Promise.resolve();
/** The framer of the banner picture (framer.js); a person's changes are saved as they make them. */
const framer = mountFramer({
  stage: $('framer-stage'),
  picture: $('framer-picture'),
  window: $('framer-window'),
  zoom: $('framer-zoom'),
  zoomText: $('framer-zoom-text'),
  reset: $('framer-reset'),
  headerBox,
  live: liveHero,
  onChange: () => {
    showMessage($('framer-saved'), '');
    clearTimeout(frameSaveTimer);
    frameSaveTimer = setTimeout(saveFraming, 400);
  },
});
show(library);
$('settings').hidden = false;

let source = null;
const sourceAnswer = await api('GET', `/libraries/${seg(libraryId)}/source`);
if (sourceAnswer.ok) {
  source = sourceAnswer.data;
  showSource();
} else if (sourceAnswer.status !== 404) {
  showMessage(error, messageFor(sourceAnswer.error));
}

function fail(text) {
  showMessage(error, text);
  throw new Error(text);
}

/** Fills the form with `settings` as the server answered them (lists already normalised). */
function show(settings) {
  library = settings;
  $('title').textContent = `Settings of ${settings.name}`;
  document.title = `${settings.name} settings — ShareCraft`;
  $('description').value = settings.description ?? '';
  // Only administrators set the asset kind or change a library away from it.
  const choices = libraryKindChoices(me.is_admin);
  if (!choices.some((choice) => choice.value === settings.kind)) {
    choices.push({ value: settings.kind, label: libraryKindLabel(settings.kind) });
  }
  $('kind').replaceChildren(...choices.map((choice) => h('option', { value: choice.value }, choice.label)));
  $('kind').value = settings.kind;
  $('kind').disabled = settings.kind === 'asset' && !me.is_admin;
  $('folders').checked = settings.folders;
  $('allowed').value = typeListText(settings.allowed_types);
  $('blocked').value = typeListText(settings.blocked_types);
  $('max-mb').value = megabytesText(settings.max_file_bytes);
  showEffective(settings);
  showHero(settings.hero_image ?? null);
  showFramer(settings.hero_image ?? null, settings.hero_frame ?? null);
}


/** The banner picture as a tile: the picture, its name, Change (or Choose) and Remove. */
function showHero(image) {
  const picture = h('span', { class: 'slot-picture', 'aria-hidden': 'true' });
  const url = brandImageHref(image?.url) ? bannerSrc(image.url) : null;
  if (url) {
    const img = h('img', { src: url, alt: '' });
    img.addEventListener('error', () => (img.hidden = true));
    picture.append(img);
  } else {
    picture.append(h('span', { class: 'slot-empty' }, 'No picture'));
  }
  const choose = h('button', { type: 'button', class: 'secondary small' }, image ? 'Change the banner picture' : 'Choose a banner picture');
  choose.addEventListener('click', async () => {
    if (brand === null) {
      const answer = await api('GET', '/brand');
      brand = answer.ok ? answer.data : { images: [] };
    }
    // The organisation's limit on images from the site's own libraries holds for site owners
    // here as on Change the look: brand-centre images only (the server judges it again).
    const limits = studioLimits(brand.policy, !brand.can_manage);
    const picked = await pickImage({
      siteId: library.site,
      brandImages: brand.images ?? [],
      title: 'Choose the banner picture',
      brandOnly: limits.siteImages.disabled ? limits.siteImages.reason : null,
    });
    if (!picked) return;
    await saveHero(picked.brand_image ? { brand_image: picked.brand_image } : { doc: picked.doc });
  });
  const remove = image ? h('button', { type: 'button', class: 'ghost small', 'aria-label': 'Remove the banner picture' }, 'Remove') : null;
  remove?.addEventListener('click', () => saveHero(null));
  $('hero-slot').replaceChildren(
    h(
      'div',
      { class: 'slot card' },
      picture,
      h('span', { class: 'slot-name' }, image?.name ?? 'None'),
      h('span', { class: 'slot-actions' }, choose, remove),
    ),
  );
}

/** Sends the banner picture alone (`{doc}`, `{brand_image}` or null) and shows the answer. */
async function saveHero(slot) {
  showMessage(error, '');
  showMessage($('saved'), '');
  const result = await api('PATCH', `/libraries/${seg(libraryId)}`, { hero_image: slot });
  if (!result.ok) return showMessage(error, messageFor(result.error));
  library = { ...library, hero_image: result.data.hero_image ?? null, hero_frame: result.data.hero_frame ?? null };
  showHero(library.hero_image);
  showFramer(library.hero_image, library.hero_frame);
  // The header at the top shows the new picture from the next page on; its framing at once.
  applyHeroFrame(liveHero(), library.hero_frame);
  showMessage($('saved'), slot ? 'Banner picture saved.' : 'Banner picture removed.');
}

/** The library's banner picture drawn in the site header at the top of this page, if any. */
function liveHero() {
  return document.querySelector('.site-header .band-hero');
}

/**
 * The size of the header the picture is framed for: the site header at the top of this page
 * where it shows a banner picture, else a common desktop header (1200 by 160).
 */
function headerBox() {
  const header = document.querySelector('.site-header');
  const rect = header?.querySelector('.band-image') ? header.getBoundingClientRect() : null;
  return rect && rect.width > 0 && rect.height > 0 ? { width: rect.width, height: rect.height } : { width: 1200, height: 160 };
}

/** The framer for `image` (hidden without one), framed by `frame`. */
function showFramer(image, frame) {
  const url = brandImageHref(image?.url) ? bannerSrc(image.url) : null;
  $('hero-framer').hidden = url === null;
  if (url !== null) framer.show(url, frame);
}

/** Sends the framing as it now is (after any save already on its way) and says when it is kept. */
function saveFraming() {
  frameSaving = frameSaving.then(async () => {
    const frame = framer.frame;
    if (sameFrame(frame, library.hero_frame)) return;
    showMessage(error, '');
    const result = await api('PATCH', `/libraries/${seg(libraryId)}`, { hero_frame: frame });
    if (!result.ok) {
      const text =
        result.error === 'invalid_library_settings' ? libraryReasonText(result.data?.reason) : messageFor(result.error);
      return showMessage(error, text);
    }
    library = { ...library, hero_frame: result.data.hero_frame ?? null };
    if (sameFrame(framer.frame, frame)) showMessage($('framer-saved'), 'Banner position saved.');
  });
}
/** What the library takes in effect, one line each (the kind's own list included). */
function showEffective(settings) {
  const lines = [];
  lines.push(
    Array.isArray(settings.effective_allowed_types)
      ? `Takes only ${typeListText(settings.effective_allowed_types)}`
      : 'Takes every type the organisation allows',
  );
  if (settings.blocked_types?.length) lines.push(`Never takes ${typeListText(settings.blocked_types)}`);
  lines.push(typeof settings.max_file_bytes === 'number' ? `Files up to ${formatSize(settings.max_file_bytes)}` : 'No size limit of its own');
  lines.push(settings.folders ? 'Folders on' : 'Folders off');
  $('effective').replaceChildren(...lines.map((line) => h('li', {}, line)));
}

const sameList = (a, b) => JSON.stringify(a ?? null) === JSON.stringify(b ?? null);

$('settings').addEventListener('submit', async (event) => {
  event.preventDefault();
  showMessage(error, '');
  showMessage($('saved'), '');
  const allowed = parseTypeList($('allowed').value);
  if (allowed.error) return showMessage(error, `Allowed file types: ${allowed.error}`);
  const blocked = parseTypeList($('blocked').value);
  if (blocked.error) return showMessage(error, `Blocked file types: ${blocked.error}`);
  const largest = parseMegabytes($('max-mb').value);
  if (largest.error) return showMessage(error, largest.error);
  // Only what changed is sent, so a manager of an asset library never sends its kind.
  const change = {};
  const description = $('description').value.trim();
  if (description !== (library.description ?? '')) change.description = description;
  if (!$('kind').disabled && $('kind').value !== library.kind) change.kind = $('kind').value;
  if ($('folders').checked !== library.folders) change.folders = $('folders').checked;
  const allowedTypes = allowed.types.length ? allowed.types : null;
  if (!sameList(allowedTypes, library.allowed_types)) change.allowed_types = allowedTypes;
  if (!sameList(blocked.types, library.blocked_types)) change.blocked_types = blocked.types;
  if (largest.bytes !== (library.max_file_bytes ?? null)) change.max_file_bytes = largest.bytes;
  if (Object.keys(change).length === 0) {
    show(library);
    return showMessage($('saved'), 'Nothing has changed.');
  }
  const result = await api('PATCH', `/libraries/${seg(libraryId)}`, change);
  if (!result.ok) {
    const text =
      result.error === 'invalid_library_settings' ? libraryReasonText(result.data?.reason) : messageFor(result.error);
    return showMessage(error, text);
  }
  show(result.data);
  showMessage($('saved'), 'Saved. Files already in the library stay; any the new settings refuse are marked.');
});

/** Fills the connected repository form without ever putting a token into it. */
function showSource({ keepModePanel = false } = {}) {
  $('source-section').hidden = source === null;
  if (source === null) return;
  const s3 = source.kind === 's3';
  const share = source.kind === 'share';
  const sharePoint = source.kind === 'sharepoint';
  const writable = s3 && source.mode === 'read_write';
  $('share-source').hidden = !share;
  $('sharepoint-source').hidden = !sharePoint;
  $('source-intro').textContent = sharePoint
    ? source.mode === 'read_write'
      ? 'This library shows the files in a SharePoint library. Files open from SharePoint when someone asks for them.'
      : SOURCE_INTRO
    : share
    ? shareIntro(source)
    : s3
    ? writable
      ? 'This library shows the files in an S3 bucket. You can add files and folders here, and they are saved to the bucket. Renaming, moving, copying and deleting are not available yet.'
      : 'This library shows the files in an S3 bucket. Its files cannot be changed in ShareCraft.'
    : githubIntro;
  $('disconnect-text').textContent = sharePoint
    ? SOURCE_DISCONNECT
    : share
    ? SHARE_DISCONNECT
    : s3
    ? 'Disconnecting stops updates from S3 storage. The files stay in this library. Nothing in the bucket is changed.'
    : githubDisconnect;
  $('source-disconnect').textContent = s3 || share || sharePoint ? 'Disconnect' : githubDisconnectButton;
  $('github-repo-line').hidden = s3 || share || sharePoint;
  $('source-settings').hidden = s3 || share || sharePoint;
  $('webhook-box').hidden = s3 || share || sharePoint;
  $('s3-source').hidden = !s3;
  if (!keepModePanel) showQueueModePanel();
  if (sharePoint) return showSharePointSource();
  if (share) return showShareSource();
  if (s3) return showS3Source();
  $('source-repository').textContent = `github.com/${source.repository}`;
  $('source-branch').value = source.branch;
  $('source-folder').value = source.folder ?? '';
  $('source-poll').value = String(source.poll_seconds);
  $('source-token').value = '';
  $('source-token-state').textContent = source.token_set ? '— set' : '— not set';
  $('source-token-remove').hidden = !source.token_set;
  $('webhook-state').textContent = source.webhook?.configured
    ? 'A webhook secret is configured. Creating another replaces it.'
    : 'No webhook secret is configured.';
}

/**
 * The read-and-write panel a file share or GitHub library's own module offers (modePanel, a node
 * or null); hidden when it offers none. SharePoint keeps its own section.
 */
function showQueueModePanel(note = null) {
  const box = $('queue-mode-panel');
  const kind = queuedKind(source);
  // A file share's switch made in the panel redraws the rest of the section from the new answer,
  // so what it says of the library follows the new mode.
  const changed = (answer) => {
    source = answer;
    showSource({ keepModePanel: true });
  };
  // A GitHub switch PATCHes the mode; once it is done the page shows the new answer, with what it
  // did.
  const act = async (body) => {
    const result = await api('PATCH', `/libraries/${seg(libraryId)}/source`, body);
    if (result.ok) {
      source = result.data;
      showSource();
      showQueueModePanel(queueTexts(kind).modeDone?.(body.mode, result.data) ?? null);
      $('queue-mode-panel').querySelector('button, [role="status"]')?.focus?.();
    }
    return result;
  };
  const isAdmin = me?.is_admin === true;
  const panel =
    kind === 'share'
      ? queueTexts(kind).modePanel(source, isAdmin, changed)
      : kind === 'github'
      ? queueTexts(kind).modePanel(source, isAdmin, { act, note })
      : null;
  box.replaceChildren(...(panel ? [panel] : []));
  box.hidden = !panel;
}

$('source-settings').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (source === null) return;
  showMessage($('source-error'), '');
  showMessage($('source-saved'), '');
  const branch = $('source-branch').value.trim();
  const folder = $('source-folder').value.trim();
  const pollSeconds = Number($('source-poll').value);
  if (!branch) {
    showMessage($('source-error'), 'Give the branch a name.');
    $('source-branch').focus();
    return;
  }
  if (!Number.isInteger(pollSeconds) || pollSeconds < 60 || pollSeconds > 86_400) {
    showMessage($('source-error'), 'Check every must be a whole number from 60 to 86,400 seconds.');
    $('source-poll').focus();
    return;
  }
  const change = {};
  if (branch !== source.branch) change.branch = branch;
  if (folder !== (source.folder ?? '')) change.folder = folder;
  if (pollSeconds !== source.poll_seconds) change.poll_seconds = pollSeconds;
  const tokenField = $('source-token');
  const replacingToken = tokenField.value !== '';
  if (replacingToken) change.token = tokenField.value;
  tokenField.value = '';
  if (Object.keys(change).length === 0) {
    showSource();
    showMessage($('source-saved'), 'Nothing has changed.');
    return;
  }
  const result = await api('PATCH', `/libraries/${seg(libraryId)}/source`, change);
  if (!result.ok) {
    showMessage(
      $('source-error'),
      `${sourceError(result.error)}${replacingToken ? ' Retype the replacement token before trying again.' : ''}`,
    );
    return;
  }
  source = result.data;
  showSource();
  showMessage($('source-saved'), 'Source settings saved. An update has started.');
});

$('source-token-replace').addEventListener('click', () => {
  showMessage($('source-error'), '');
  if ($('source-token').value === '') {
    showMessage($('source-error'), 'Enter the replacement token.');
    $('source-token').focus();
    return;
  }
  $('source-settings').requestSubmit();
});

$('source-token-remove').addEventListener('click', async () => {
  if (source === null || !source.token_set) return;
  showMessage($('source-error'), '');
  showMessage($('source-saved'), '');
  $('source-token').value = '';
  const result = await api('PATCH', `/libraries/${seg(libraryId)}/source`, { clear_token: true });
  if (!result.ok) return showMessage($('source-error'), sourceError(result.error));
  source = result.data;
  showSource();
  showMessage($('source-saved'), 'Token removed. An update has started.');
});

/** When the share is next checked, in words; '' when the server gave no time. */
function nextCheckText(iso) {
  if (typeof iso !== 'string' || iso === '') return '';
  const at = new Date(iso).getTime();
  if (!Number.isFinite(at)) return '';
  const seconds = Math.round((at - Date.now()) / 1000);
  if (seconds <= 5) return 'Due now';
  if (seconds < 60) return `In ${seconds} seconds`;
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return `In ${minutes} ${minutes === 1 ? 'minute' : 'minutes'}`;
  const hours = Math.round(minutes / 60);
  return hours < 24 ? `In ${hours} ${hours === 1 ? 'hour' : 'hours'}` : `In ${Math.round(hours / 24)} days`;
}

/** The file-share facts, as the server answered them; the path is there for owners only. */
function showShareSource() {
  const hasPath = typeof source.path === 'string' && source.path !== '';
  $('share-path-line').hidden = !hasPath;
  $('share-path-text').textContent = hasPath ? source.path : '';
  const files = Number(source.files);
  const bytes = Number(source.bytes);
  const hidden = Number(source.hidden);
  const fileText = Number.isFinite(files) ? `${files.toLocaleString('en-GB')} ${files === 1 ? 'file' : 'files'}` : 'Not counted yet';
  const sizeText = Number.isFinite(bytes) && bytes > 0 ? `, ${formatSize(bytes)}` : '';
  const hiddenText = Number.isFinite(hidden) && hidden > 0 ? `; ${hidden.toLocaleString('en-GB')} not shown` : '';
  $('share-counts').textContent = Number.isFinite(files) ? `${fileText}${sizeText}${hiddenText}` : fileText;
  const summary = sourceSummary(source);
  $('share-state').textContent = summary.headline;
  $('share-next').textContent = ['connecting', 'syncing'].includes(source.state)
    ? 'Being listed now'
    : nextCheckText(source.next_check_at) || 'Not scheduled';
  $('share-poll').value = String(source.poll_seconds);
}

/** Reads the share's answer again after a change, so the page shows what the server holds. */
async function readShare() {
  const answer = await api('GET', `/libraries/${seg(libraryId)}/source`);
  if (answer.ok) {
    source = answer.data;
    showSource();
  }
  return answer;
}

$('share-settings').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (source === null || source.kind !== 'share') return;
  showMessage($('share-error'), '');
  showMessage($('share-saved'), '');
  const pollSeconds = Number($('share-poll').value);
  if (!Number.isInteger(pollSeconds) || pollSeconds < 60 || pollSeconds > 86_400) {
    showMessage($('share-error'), 'Check every must be a whole number from 60 to 86,400 seconds.');
    $('share-poll').focus();
    return;
  }
  if (pollSeconds === source.poll_seconds) return showMessage($('share-saved'), 'Nothing has changed.');
  const result = await api('PATCH', `/libraries/${seg(libraryId)}/source`, { poll_seconds: pollSeconds });
  if (!result.ok) {
    showMessage($('share-error'), result.error === 'invalid_request' ? 'Check every must be a whole number from 60 to 86,400 seconds.' : messageFor(result.error));
    $('share-error').focus?.();
    return;
  }
  await readShare();
  showMessage($('share-saved'), 'Check interval saved.');
});

$('share-update').addEventListener('click', async () => {
  if (source === null || source.kind !== 'share') return;
  showMessage($('share-error'), '');
  showMessage($('share-saved'), '');
  const result = await api('POST', `/libraries/${seg(libraryId)}/source/sync`);
  if (!result.ok) return showMessage($('share-error'), messageFor(result.error));
  await readShare();
  showMessage($('share-saved'), 'A check has started.');
});

/** The SharePoint facts, as the server answered them; the address is there for owners only. */
function showSharePointSource() {
  const name = sourceName(source);
  $('sharepoint-library-text').textContent = name;
  const hasAddress = typeof source.web_url === 'string' && source.web_url !== '';
  $('sharepoint-address-line').hidden = !hasAddress;
  $('sharepoint-address-text').textContent = hasAddress ? source.web_url : '';
  const files = Number(source.files);
  const bytes = Number(source.bytes);
  const fileText = Number.isFinite(files) ? `${files.toLocaleString('en-GB')} ${files === 1 ? 'file' : 'files'}` : 'Not counted yet';
  const sizeText = Number.isFinite(bytes) && bytes > 0 ? `, ${formatSize(bytes)}` : '';
  $('sharepoint-counts').textContent = Number.isFinite(files) ? `${fileText}${sizeText}` : fileText;
  const lines = sharePointHiddenLines(source.hidden_by);
  $('sharepoint-hidden').hidden = lines.length === 0;
  $('sharepoint-hidden-lines').replaceChildren(...lines.map((line) => h('li', {}, line)));
  $('sharepoint-state').textContent = sourceSummary(source).headline;
  $('sharepoint-last').textContent = relativeTime(source.last_checked_at) || 'Not checked yet';
  $('sharepoint-next').textContent = ['connecting', 'syncing'].includes(source.state)
    ? 'Being listed now'
    : nextCheckText(source.next_check_at) || 'Not scheduled';
  $('sharepoint-poll').value = String(source.poll_seconds);
  // Administrators only: showing folders with their own SharePoint permissions widens who can read them.
  const approved = source.approved !== false;
  $('sharepoint-restricted-box').hidden = !(me.is_admin === true && approved);
  $('sharepoint-restricted').checked = source.show_restricted === true;
  $('sharepoint-restricted-note').textContent = RESTRICTED_NOTE;
  showSharePointMode();
}

/** What people can do in the SharePoint library, and the one switch this person may use. */
function showSharePointMode() {
  const writable = source.mode === 'read_write';
  $('sharepoint-mode-text').textContent = writable
    ? 'Read and write. What people change here is saved to SharePoint.'
    : 'Read only. Files open from SharePoint but cannot be changed in ShareCraft.';
  const choice = modeSwitchText(source, me.is_admin === true && source.approved !== false);
  $('sharepoint-mode-switch').hidden = choice === null;
  if (choice !== null) {
    $('sharepoint-mode-switch').textContent = choice.label;
    $('sharepoint-mode-switch').dataset.to = choice.to;
  }
}

$('sharepoint-mode-switch').addEventListener('click', async () => {
  if (source === null || source.kind !== 'sharepoint') return;
  const button = $('sharepoint-mode-switch');
  const to = button.dataset.to;
  showMessage($('sharepoint-mode-error'), '');
  showMessage($('sharepoint-mode-status'), '');
  button.disabled = true;
  button.setAttribute('aria-busy', 'true');
  const result = await api('PATCH', `/libraries/${seg(libraryId)}/source`, { mode: to });
  button.disabled = false;
  button.removeAttribute('aria-busy');
  if (!result.ok) {
    showMessage($('sharepoint-mode-error'), sourceWriteErrorText(result.error, result.data) || messageFor(result.error));
    button.focus();
    return;
  }
  source = result.data;
  showSource();
  const left = writeCheckText(result.data);
  const done = to === 'read_write' ? 'This library is now read and write.' : 'This library is now read only.';
  showMessage($('sharepoint-mode-status'), left ? `${done} ${left}` : done);
  // The button may be gone now (an owner who is not an administrator cannot switch back): focus stays on the page.
  (button.hidden ? $('sharepoint-mode-text') : button).focus();
});

/** Reads the answer again after a change, so the page shows what the server holds. */
async function readSharePoint() {
  const answer = await api('GET', `/libraries/${seg(libraryId)}/source`);
  if (answer.ok) {
    source = answer.data;
    showSource();
  }
  return answer;
}

$('sharepoint-settings').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (source === null || source.kind !== 'sharepoint') return;
  showMessage($('sharepoint-error'), '');
  showMessage($('sharepoint-saved'), '');
  const pollSeconds = Number($('sharepoint-poll').value);
  if (!Number.isInteger(pollSeconds) || pollSeconds < 60 || pollSeconds > 86_400) {
    showMessage($('sharepoint-error'), 'Check every must be a whole number from 60 to 86,400 seconds.');
    $('sharepoint-poll').focus();
    return;
  }
  if (pollSeconds === source.poll_seconds) return showMessage($('sharepoint-saved'), 'Nothing has changed.');
  const result = await api('PATCH', `/libraries/${seg(libraryId)}/source`, { poll_seconds: pollSeconds });
  if (!result.ok) {
    showMessage($('sharepoint-error'), result.error === 'invalid_request' ? 'Check every must be a whole number from 60 to 86,400 seconds.' : messageFor(result.error));
    return $('sharepoint-error').focus();
  }
  source = result.data;
  showSource();
  showMessage($('sharepoint-saved'), 'Check interval saved.');
});

$('sharepoint-update').addEventListener('click', async () => {
  if (source === null || source.kind !== 'sharepoint') return;
  showMessage($('sharepoint-error'), '');
  showMessage($('sharepoint-saved'), '');
  const result = await api('POST', `/libraries/${seg(libraryId)}/source/sync`);
  if (!result.ok) return showMessage($('sharepoint-error'), messageFor(result.error));
  await readSharePoint();
  showMessage($('sharepoint-saved'), 'A check has started.');
});

$('sharepoint-restricted').addEventListener('change', async () => {
  if (source === null || source.kind !== 'sharepoint') return;
  const box = $('sharepoint-restricted');
  const wanted = box.checked;
  showMessage($('sharepoint-restricted-msg'), '');
  $('sharepoint-restricted-msg').classList.remove('ok');
  const result = await api('PATCH', `/libraries/${seg(libraryId)}/source`, { show_restricted: wanted });
  if (!result.ok) {
    box.checked = !wanted;
    showMessage($('sharepoint-restricted-msg'), messageFor(result.error));
    return box.focus();
  }
  source = result.data;
  showSource();
  showMessage(
    $('sharepoint-restricted-msg'),
    wanted ? 'Those folders will be shown after the next check.' : 'Those folders will be left out after the next check.',
  );
  $('sharepoint-restricted-msg').classList.add('ok');
});

/** The S3 storage facts, as the server answered them (the key's last four characters only). */
function showS3Source() {
  $('s3-storage').textContent = source.endpoint ?? '';
  $('s3-bucket').textContent = source.bucket ?? '';
  $('s3-folder').textContent = source.prefix ? source.prefix : '(whole bucket)';
  $('s3-key').textContent = `Access key ending …${source.key?.id_ends ?? ''} · secret set`;
  $('s3-versioning').textContent = VERSIONING[source.versioning] ?? 'Not known';
  $('s3-poll').value = String(source.poll_seconds);
  showS3Mode();
}

/** The mode in words, what is waiting to be saved, the overwrite sentence, and the one switch offered. */
function showS3Mode() {
  const writable = source.mode === 'read_write';
  const blocked = writable && source.write_state === 'blocked';
  $('s3-mode-text').textContent = blocked
    ? blockedText(source)
    : writable
      ? 'Read and write. What people add here is saved in the bucket, and your provider may charge for each change.'
      : 'Read only. Files open from the bucket but cannot be changed in ShareCraft.';
  const counts = writable ? writeCountsText(source.writes) : '';
  $('s3-writes-text').textContent = counts;
  $('s3-writes-text').hidden = counts === '';
  const note = writable ? overwriteNote(source.conditional) : '';
  $('s3-overwrite').textContent = note;
  $('s3-overwrite').hidden = note === '';
  const choice = modeSwitchText(source, me.is_admin === true && source.may_choose_read_write !== false);
  $('s3-mode-switch').hidden = choice === null;
  if (choice !== null) {
    $('s3-mode-switch').textContent = choice.label;
    $('s3-mode-switch').dataset.to = choice.to;
  }
}

$('s3-mode-switch').addEventListener('click', async () => {
  if (source === null || source.kind !== 's3') return;
  const button = $('s3-mode-switch');
  const to = button.dataset.to;
  showMessage($('s3-mode-error'), '');
  showMessage($('s3-mode-status'), '');
  button.disabled = true;
  button.setAttribute('aria-busy', 'true');
  const result = await api('PATCH', `/libraries/${seg(libraryId)}/source`, { mode: to });
  button.disabled = false;
  button.removeAttribute('aria-busy');
  if (!result.ok) {
    showMessage($('s3-mode-error'), sourceWriteErrorText(result.error, result.data) || s3Error(result));
    button.focus();
    return;
  }
  source = result.data;
  showSource();
  showMessage($('s3-mode-status'), to === 'read_write' ? 'This library is now read and write.' : 'This library is now read only.');
  // The button may be gone now (an owner who is not an administrator cannot switch back): focus stays on the page.
  (button.hidden ? $('s3-mode-text') : button).focus();
});

/** A refused S3 change in plain words; the server's own sentence where it gives one. */
function s3Error(result) {
  if (result.error === 'invalid_request') return 'Check the access key ID and secret access key, then try again.';
  if (result.error === 's3_endpoint_not_approved') {
    return 'This storage is no longer approved by an administrator. Ask an administrator to approve it under Sharing settings.';
  }
  if (typeof result.data?.message === 'string') return result.data.message;
  return messageFor(result.error);
}

$('s3-settings').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (source === null || source.kind !== 's3') return;
  showMessage($('s3-error'), '');
  showMessage($('s3-saved'), '');
  const pollSeconds = Number($('s3-poll').value);
  if (!Number.isInteger(pollSeconds) || pollSeconds < 60 || pollSeconds > 86_400) {
    showMessage($('s3-error'), 'Check every must be a whole number from 60 to 86,400 seconds.');
    $('s3-poll').focus();
    return;
  }
  if (pollSeconds === source.poll_seconds) return showMessage($('s3-saved'), 'Nothing has changed.');
  const result = await api('PATCH', `/libraries/${seg(libraryId)}/source`, { poll_seconds: pollSeconds });
  if (!result.ok) return showMessage($('s3-error'), s3Error(result));
  source = result.data;
  showSource();
  showMessage($('s3-saved'), 'Check interval saved.');
});

$('s3-update').addEventListener('click', async () => {
  if (source === null || source.kind !== 's3') return;
  showMessage($('s3-error'), '');
  showMessage($('s3-saved'), '');
  const result = await api('POST', `/libraries/${seg(libraryId)}/source/sync`);
  if (!result.ok) return showMessage($('s3-error'), messageFor(result.error));
  showMessage($('s3-saved'), 'An update has started.');
});

function clearKeyForm() {
  $('s3-new-key-id').value = '';
  $('s3-new-secret').value = '';
}

function closeKeyForm() {
  clearKeyForm();
  $('s3-key-form').hidden = true;
  $('s3-key-open').setAttribute('aria-expanded', 'false');
}

// A page left or restored from the back-forward cache never keeps a typed key.
addEventListener('pagehide', closeKeyForm);

$('s3-key-open').addEventListener('click', () => {
  if (!$('s3-key-form').hidden) return closeKeyForm();
  $('s3-key-form').hidden = false;
  $('s3-key-open').setAttribute('aria-expanded', 'true');
  $('s3-new-key-id').focus();
});

$('s3-key-cancel').addEventListener('click', () => {
  closeKeyForm();
  $('s3-key-open').focus();
});

// The new secret is read once, cleared from its field before the request, and never kept.
$('s3-key-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (source === null || source.kind !== 's3') return;
  showMessage($('s3-key-error'), '');
  const keyField = $('s3-new-key-id');
  const secretField = $('s3-new-secret');
  if (keyField.value.trim() === '') {
    showMessage($('s3-key-error'), 'Give the new access key ID.');
    return keyField.focus();
  }
  if (secretField.value === '') {
    showMessage($('s3-key-error'), 'Give the new secret access key.');
    return secretField.focus();
  }
  const body = { access_key_id: keyField.value.trim(), secret_access_key: secretField.value };
  clearKeyForm();
  const result = await api('PATCH', `/libraries/${seg(libraryId)}/source`, body);
  delete body.secret_access_key;
  if (!result.ok) {
    return showMessage($('s3-key-error'), `${s3Error(result)} Retype both fields before trying again.`);
  }
  source = result.data;
  closeKeyForm();
  showSource();
  showMessage($('s3-saved'), 'Key replaced. An update has started.');
});

function hideWebhookSecret() {
  $('webhook-steps').replaceChildren();
  $('webhook-once').textContent = '';
  $('webhook-reveal').hidden = true;
}

$('webhook-dismiss').addEventListener('click', hideWebhookSecret);
addEventListener('pagehide', hideWebhookSecret);

$('webhook-create').addEventListener('click', async () => {
  if (source === null) return;
  showMessage($('webhook-error'), '');
  hideWebhookSecret();
  const result = await api('POST', `/libraries/${seg(libraryId)}/source/webhook`);
  if (!result.ok) return showMessage($('webhook-error'), messageFor(result.error));
  const lines = webhookInstructions(result.data, result.data.secret);
  $('webhook-once').textContent = result.data.replaced
    ? 'The earlier secret was replaced. Copy these details now; they are shown only once.'
    : 'Copy these details now; the secret is shown only once.';
  $('webhook-steps').replaceChildren(...lines.map((line) => h('li', {}, line)));
  $('webhook-reveal').hidden = false;
  source = { ...source, webhook: { ...source.webhook, configured: true } };
  $('webhook-state').textContent = 'A webhook secret is configured. Creating another replaces it.';
});

$('source-disconnect').addEventListener('click', async () => {
  if (source === null) return;
  showMessage($('disconnect-error'), '');
  const s3 = source.kind === 's3';
  const share = source.kind === 'share';
  const sharePoint = source.kind === 'sharepoint';
  const sure = await confirmDialog(
    sharePoint
      ? SOURCE_DISCONNECT
      : share
      ? SHARE_DISCONNECT
      : s3
      ? `Disconnect ${sourceName(source)}? Updates from S3 storage stop, but the files stay in this library. Nothing in the bucket is changed.`
      : `Disconnect github.com/${source.repository}? Updates from GitHub stop, but the files stay in this library.`,
    sharePoint ? 'Disconnect SharePoint library' : share ? 'Disconnect file share' : s3 ? 'Disconnect storage' : 'Disconnect repository',
  );
  if (!sure) return $('source-disconnect').focus();
  const disconnect = () => api('DELETE', `/libraries/${seg(libraryId)}/source`);
  let result = await disconnect();
  // A read-and-write GitHub library answers in GitHub's own words. With changes still waiting,
  // it offers to discard them (made read-only first, kept in History) and disconnect.
  const refusal = result.ok ? null : queueTexts(queuedKind(source))?.disconnectRefusal?.(result.error, result.data);
  if (refusal?.discard && (await confirmDialog(refusal.discard, 'Discard and disconnect'))) {
    const readOnly = await api('PATCH', `/libraries/${seg(libraryId)}/source`, {
      mode: 'read_only',
      discard_waiting: true,
    });
    result = readOnly.ok ? await disconnect() : readOnly;
  }
  if (!result.ok) {
    const words =
      queueTexts(queuedKind(source))?.disconnectRefusal?.(result.error, result.data)?.text ?? messageFor(result.error);
    showMessage($('disconnect-error'), words);
    $('disconnect-error').focus();
    return;
  }
  source = null;
  hideWebhookSecret();
  clearKeyForm();
  showSource();
  showMessage(
    $('saved'),
    sharePoint
      ? 'Disconnected from SharePoint. Its files went to the recycle bin without their content. Nothing in SharePoint was changed.'
      : share
      ? 'Disconnected from the file share. Its files went to the recycle bin without their content. Nothing on the share was changed.'
      : s3 ? 'Disconnected from S3 storage. The files stay in this library.' : 'Disconnected from GitHub. The files stay in this library.',
  );
});
