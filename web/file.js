// The frame around an editor: the page that opens a file document (a spreadsheet, a word
// document, a PDF, a design) in its editor, which runs in an <iframe> on this origin. The page
// joins the document's file session, hands the editor the stored bytes, and uploads what the
// editor saves while this page holds the editing seat. The server decides who may do what.

import {
  BRIDGES,
  EDITORS,
  SaveQueue,
  classifySave,
  connect as connectEditor,
  connectViewOnly,
  editorUrl,
  nextStatus,
  noticeAfter,
  saveFailure,
  seatBanner,
} from './editor-host.js';
import {
  HELD_TEXT,
  MISSING_DOCUMENT,
  api,
  fileView,
  pollHeld,
  quarantineNotice,
  can,
  confirmDialog,
  goToSignIn,
  h,
  messageFor,
  offerRequest,
  pageFor,
  previewKindOf,
  removedMessage,
  requireMe,
  startPalette,
  roleLine,
  seg,
  showCrumbs,
  linkNearestPlace,
  siteChrome,
} from './common.js';
import { forgetOpened, rememberOpened } from './start.js';
import { sharePointFileNote } from './sharepoint.js';
import { desktopAvailable, desktopLive, offerFor, openFromClick } from './open-desktop.js';
import { fileWaitingText as queuedWaitingText, queueTexts } from './write-queue.js';
import { activityPanel } from './activity.js';
import { historyPanel, historyRows, restoresHere, restoreVersion, versionBar, versionId } from './history.js';
import { downloadNote, liveLook, liveStatus, setupEditorFrame } from './editor-frame.js';
import { connectLive, leaveLoses, liveNotice, onlyEditor, pickBanner, shownBanner, trackUnsaved } from './live-host.js';
import { createViewer } from './file-viewer.js';
import { viewerList } from './viewer.js';
import {
  FETCHING_TEXT,
  SHARE_RETRIES,
  SHARE_RETRY_MS,
  contentRevision,
  discardQuestion,
  fetchingFromShare,
  mayResolve,
  openRefusedText,
  savingMark,
  sourceWriteErrorText,
} from './source-panel.js';

const FIRST_DELAY = 500;
const MAX_DELAY = 8000;
const READY_TIMEOUT = 60_000;
const COPY_TIMEOUT = 10_000; // how long a requested copy waits for the editor's save
const SEAT_GONE =
  'Someone else is editing this file now, so changes you make here are not saved. Download your copy, then reload.';
const NOT_READY = 'The editor is not ready yet.';
const NOT_READY_FOR = 5000; // how long "not ready yet" stays at most, in milliseconds
const MOVED_ON =
  'A newer version was saved while the connection was lost, so changes you make here are not saved. Download your copy, then reload.';
const WRITE_POLL = 4000; // how often a file being saved to a bucket is read again
const NEWER = 'A newer version was saved. Reload to see it.';

const $ = (id) => document.getElementById(id);
const frameBox = $('frame');
const statusPill = frameBox.querySelector('.status');
const statusText = $('status');
const saveButton = $('save');
const downloadLink = $('download');
const desktopButton = $('open-desktop');
const downloadNoteLine = $('download-note');
const accessLink = $('access-link');
const banner = $('banner');
const bannerText = $('banner-text');
const bannerActions = $('banner-actions');
const editorArea = $('editor-area');

// Every piece of state is declared here, before any code below runs.
const clientId = crypto.randomUUID(); // this page load's connection
let me = null;
let docId = '';
let doc = null;             // { id, name, editor, access, revision } from the server
let libraryKindAsk = null;  // the one ask for the library's kind (see libraryKind)
let path = [];               // the breadcrumb path as it was when the page loaded
let folder = null;          // the step above the file in its breadcrumb, where closing goes
let socket = null;
let inSession = false;      // this page opened the file's session (its room)
let joined = false;        // the server answered the join on the current socket
let everJoined = false;
let delay = FIRST_DELAY;
let retryTimer = 0;
let checking = false;       // a still-allowed check is in flight
let removed = false;        // the server removed this page: nothing is shown or kept
let canEdit = false;        // the server says this person may edit the file
let seat = null;            // the seat as the server last described it, without its token
let seatToken = null;       // proves the seat when saving; never written anywhere else
let holder = false;         // this page holds the editing seat
let savingStopped = '';     // why this page stopped saving for good ('' while it may save)
let lostEdit = false;       // it stopped because it held the seat and lost the right to edit
let knownRevision = null;   // the revision the editor's content is based on
const ours = new Set();     // revisions this page stored
let laterRevisions = [];    // revisions announced while an upload was under way, judged after it
let status = nextStatus(undefined, { type: 'opening' });
let editorDirty = false;    // the editor reports unsaved changes
let frame = null;           // the <iframe>
let bridge = null;
let editorReady = false;
let readyTimer = 0;
let initialBytes = null;    // the stored bytes, until the editor has them
let mine = null;            // the editor's last save that this page will not upload
let downloadNext = false;   // the editor's next save goes to the person as their copy
let downloadNextTimer = 0;
const objectUrls = new Set(); // blob: URLs of downloads not yet revoked
let notice = null;          // a banner that stays until what it is about is over
let bannerKey = '';
let roleCheck = 0;          // the latest role request; older answers are dropped
let notReadyTimer = 0;
let writeTimer = 0;          // reads the file again while its change is being saved to a bucket
let chrome = null;          // the frame's header and panels, set up once the viewer and queue exist
let liveMode = false;       // the server opens this document in a live room (G5)
let liveSession = null;     // the live connection, once the editor is ready
let liveMemory = {};        // back-off and reload count, kept across editor reloads
let liveState = null;       // the editor's last live state
let liveCanEdit = false;    // this person may edit, as the room last said
let livePeople = [];        // the room's last People list
let livePaused = false;     // the room paused changes until the latest version is saved
let liveSaving = false;     // a checkpoint upload is under way
let liveTrack = trackUnsaved(undefined, null); // this tab's changes against stored versions
let liveStopped = false;    // the page stopped the live session for good (no reconnect)
let bannerTimer = 0;        // the banner's text, written after its role changed
let liveSavedSince = false; // a version was stored after the document answer was read
let liveBanner = null;      // the live session's one banner (live-host.js pickBanner)
let viewGen = 0;            // counts the files shown in the viewer; older answers are dropped
// A version from the file's History (`?version=`), shown read-only with no session: '' for the
// file as it is now.
const versionRevision = versionId(location.search);
let versionRow = null;      // that version as History lists it, once read
const previewUrl = () => `/api/docs/${seg(docId)}/preview`;

// An answer that comes back after the page moved on to another file (or was removed) is dropped.
const stale = (gen) => removed || gen !== viewGen;

// Whether leaving the page now would lose work: unsaved changes in the editor, or a copy the
// server has not stored.
const somethingToLose = () => editorDirty || queue.kept !== null || mine !== null;

const canSave = () => holder && !savingStopped && !removed;

// Whether this page is the one editing, for the status: a page that stopped saving says
// "Not saved", not "View only", unless it lost the right to edit with nothing to lose.
const editing = () => (holder || (savingStopped !== '' && (!lostEdit || somethingToLose()))) && !removed;

const queue = new SaveQueue(upload, onQueue);
const viewer = createViewer(editorArea, { onStep: (item) => stepTo(item) });

chrome = setupEditorFrame(frameBox, {
  details: () =>
    doc && !removed
      ? [
          { label: 'Name', value: doc.name },
          { label: 'Opens in', value: editorName() },
          { label: 'Your access', value: roleLine(doc.access) },
          { label: 'Status', value: statusText.textContent },
        ]
      : [],
  onActivity: ({ opener }) => {
    if (removed || !doc) return;
    activityPanel().open({ id: docId, name: doc.name, me, opener });
  },
  // A SharePoint file's versions. A page in the file's room (live or not) restores from the
  // version's own page: restore waits for the room to close, which leaving this page does.
  hasHistory: () => !removed && doc?.external?.history === true,
  onHistory: ({ opener }) => {
    if (removed || !doc) return;
    historyPanel().open({
      doc: { id: docId, name: doc.name, editor: doc.editor },
      opener,
      restoreHere: restoresHere({ live: liveMode, session: inSession }),
      onRestored: () => {
        if (versionRevision) {
          location.assign(currentPage());
          return;
        }
        setNotice({ kind: 'newer', text: NEWER, actions: ['reload'] });
        readWrites();
      },
    });
  },
  onRenamed: (node) => {
    if (removed || !doc) return;
    doc = { ...doc, name: node.name };
    viewer.rename(docId, node.name);
    showDetail();
    rememberOpened(me.id, { id: docId, name: doc.name, editor: doc.editor, site: path?.[0]?.name ?? '' });
  },
});

addEventListener('beforeunload', (event) => {
  // A version from History keeps nothing, so leaving it loses nothing.
  if (removed || versionRevision) return;
  // A copy the server has not stored, the person's own copy, and then: live changes still
  // waiting in a live room, or the editor's unsaved changes in a file session.
  if (leaveLoses({ live: liveMode, editorDirty, kept: queue.kept, mine, liveState })) {
    event.preventDefault();
    event.returnValue = '';
  }
});

saveButton.addEventListener('click', () => {
  if (!bridge?.requestSave()) notReady();
});

main().catch((err) => showProblem(err?.message || messageFor('unknown')));

async function main() {
  me = await requireMe();
  startPalette(me);
  docId = documentId();
  if (!docId) {
    showProblem(MISSING_DOCUMENT);
    return;
  }
  const detail = await api('GET', `/docs/${seg(docId)}`);
  if (!detail.ok) {
    showProblem(detail.status === 404 ? MISSING_DOCUMENT : messageFor(detail.error));
    if (detail.status === 404) {
      offerRequest($('problem'), docId);
      forgetOpened(me.id, docId); // gone, or no longer shared: off the start page's Recently opened
    }
    return;
  }
  if (detail.data.editor === 'text') {
    // A text document opens in the text page.
    location.replace(`/doc.html#${seg(docId)}`);
    return;
  }
  doc = detail.data;
  chrome.setNodeId(docId);
  await showPlace();
  rememberOpened(me.id, { id: docId, name: doc.name, editor: doc.editor, site: path?.[0]?.name ?? '' });
  if (versionRevision) {
    await openVersion();
    return;
  }
  knownRevision = doc.revision ?? null;
  showDetail();
  setRole(doc.access);
  showDownload();
  showSharePointNote();
  showWrites();
  if (doc.editor === 'other') loadSiblings();
  await openAsChosen();
}

// ---- a change accepted for a bucket and not yet written ----

/**
 * "Waiting to go to {store}" for a file with a queued change: SharePoint unless the answer names
 * another store (`store`: 'share' or 'github').
 */
function fileWaitingText(external) {
  const texts = queueTexts(typeof external?.store === 'string' ? external.store : 'sharepoint') ?? queueTexts('sharepoint');
  return queuedWaitingText(external, texts.storeName);
}

/**
 * "Saving…" while the change waits for the bucket; "Not saved: why" with Retry and Discard when
 * writing it failed. Only the change's author and the library's owners are told why (the server
 * sends `writes.error` to them only), and only they are offered the buttons (`writes.may_resolve`).
 */
function showWrites(note = '') {
  clearTimeout(writeTimer);
  const box = $('write-banner');
  const external = doc?.external;
  // A SharePoint change with no content of its own (a rename, say) that failed shows as a
  // failed save does: its reason, with Retry and Discard for those the server offers them to.
  const queuedFailed = typeof external?.failed === 'string' && external.failed.trim() !== '';
  const writes = doc?.writes ?? (queuedFailed ? { state: 'failed', error: external.failed, may_resolve: external.may_resolve } : null);
  if (!writes) {
    // A rename or move of a SharePoint file waiting to go there says so too.
    const text = [note, fileWaitingText(doc?.external)].filter(Boolean).join(' ');
    box.classList.add('idle');
    $('write-text').textContent = text;
    $('write-actions').replaceChildren();
    if (text) box.classList.remove('idle');
    return;
  }
  const failed = writes.state === 'failed' || queuedFailed;
  // A SharePoint file's change says it waits to go there, and why when SharePoint said.
  const waiting = failed ? '' : fileWaitingText(external);
  const reason = writes.state === 'failed' ? writes.error : external.failed;
  const text = waiting || savingMark({ saving: failed ? 'failed' : 'saving' }, reason);
  box.classList.remove('idle');
  $('write-text').textContent = note ? `${text} ${note}` : text;
  const mayAct = failed && (mayResolve(writes) || mayResolve(external));
  $('write-actions').replaceChildren(
    ...(mayAct
      ? [
          h('button', { type: 'button', class: 'plain', 'data-write': 'retry' }, 'Retry'),
          h('button', { type: 'button', class: 'plain', 'data-write': 'discard' }, 'Discard'),
        ]
      : []),
  );
  $('write-actions').querySelector('[data-write=retry]')?.addEventListener('click', retryWrite);
  $('write-actions').querySelector('[data-write=discard]')?.addEventListener('click', discardWrite);
  if (!failed) writeTimer = setTimeout(readWrites, WRITE_POLL);
}

/** Reads the file's save state again; says `done` once nothing is waiting. */
async function readWrites(doneText) {
  if (removed) return;
  const result = await api('GET', `/docs/${seg(docId)}`);
  if (!result.ok) return showWrites(result.status === 0 ? '' : messageFor(result.error));
  const was = doc.writes;
  const sharePoint = doc.external?.waiting === true;
  const done = doneText ?? (sharePoint ? 'Sent to SharePoint.' : 'Saved to the bucket.');
  doc = { ...doc, writes: result.data.writes, external: result.data.external ?? doc.external };
  if (was && !doc.writes) {
    showWrites(done);
    writeTimer = setTimeout(() => showWrites(), 6000);
    return;
  }
  showWrites();
}

function writeLibrary() {
  return path.find((step) => step.kind === 'library')?.id;
}

// The kind of the library this file is in, asked once ('document' when it cannot be told).
function libraryKind() {
  const id = writeLibrary();
  if (!id) return Promise.resolve(undefined);
  libraryKindAsk ??= api('GET', `/libraries/${seg(id)}`).then((got) => (got.ok ? got.data?.kind : undefined), () => undefined);
  return libraryKindAsk;
}

async function retryWrite() {
  const library = writeLibrary();
  if (!library) return;
  const result = await api('POST', `/libraries/${seg(library)}/source/writes/${seg(docId)}/retry`);
  if (!result.ok) {
    showWrites(sourceWriteErrorText(result.error, result.data) || messageFor(result.error));
    $('write-actions').querySelector('[data-write=retry]')?.focus();
    return;
  }
  await readWrites();
  $('write-text').focus(); // the buttons are gone: focus stays in the banner
}

async function discardWrite() {
  const library = writeLibrary();
  if (!library) return;
  const isNew = doc.external?.modified_at == null;
  // Only a SharePoint file's change waits in a queue (see showWrites).
  const sharePoint = doc.external?.waiting === true;
  // A SharePoint change that other queued changes depend on asks with their count, and says so
  // to the server; a count that changed meanwhile is asked again.
  let dependents = Number.isInteger(doc.external?.dependents) ? doc.external.dependents : 0;
  let result;
  for (;;) {
    const question = dependents > 0 ? discardQuestion(dependents) : discardQuestion(isNew, sharePoint ? 'sharepoint' : 's3');
    if (!(await confirmDialog(question, 'Discard'))) {
      $('write-actions').querySelector('[data-write=discard]')?.focus();
      return;
    }
    const query = dependents > 0 ? `?dependents=${dependents}` : '';
    result = await api('DELETE', `/libraries/${seg(library)}/source/writes/${seg(docId)}${query}`);
    const count = result.data?.count;
    if (result.ok || result.error !== 'discard_has_dependents' || !Number.isInteger(count) || count === dependents) break;
    dependents = count;
  }
  if (!result.ok) {
    showWrites(sourceWriteErrorText(result.error, result.data) || messageFor(result.error));
    $('write-actions').querySelector('[data-write=discard]')?.focus();
    return;
  }
  // A file that was never in the bucket is gone: back to the folder it was in.
  if (isNew) {
    removed = true;
    location.assign(folder ? pageFor(folder.kind, folder.id) : '/');
    return;
  }
  await readWrites(sharePoint ? 'Discarded. The file shows what is in SharePoint.' : 'Discarded. The file shows what is in the bucket.');
  $('write-text').focus();
}

// ---- what the page shows: the editor, a preview, a download, or why it cannot open ----

/** Opens the file as `fileView` chooses for it now. */
async function openAsChosen() {
  const gen = viewGen;
  const choice = fileView(doc);
  if (choice.view === 'quarantined') return showQuarantined(choice.threat);
  if (choice.view === 'held') return waitWhileHeld(gen);
  if (choice.view === 'editor') return openEditor();
  statusPill.hidden = true;
  frameBox.dataset.state = 'view';
  if (choice.view === 'preview') return showPreview(choice.kind, gen);
  return showNoPreview();
}

function showPreview(kind, gen, again = false) {
  if (kind === 'text') return showTextPreview(gen);
  const url = previewUrl();
  // A preview the browser cannot show (or that the server refuses) says why, or offers the download.
  const failed = () => {
    if (!stale(gen)) previewFailed(url, gen, kind, again);
  };
  if (kind === 'image') viewer.showImage({ url, name: doc.name, onError: failed });
  else viewer.showMedia(kind, { url, name: doc.name, onError: failed });
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

// ---- a file that is read from a file share when it is opened ----

/** Says that the share is being read for this file; read out as a status, and nothing takes the focus. */
function showFetching() {
  statusPill.hidden = false;
  frameBox.dataset.state = 'connecting';
  chrome.setStatus({ tone: 'connecting', word: FETCHING_TEXT });
  viewer.showMessage({ name: doc?.name ?? '', text: FETCHING_TEXT });
}

/** The file cannot be read from where it is kept: the server's sentence, in the viewer. */
function showSourceRefused(text) {
  statusPill.hidden = true;
  frameBox.dataset.state = 'view';
  const box = viewer.showMessage({ name: doc?.name ?? '', text });
  // Said out loud: the message takes the focus (it has no live region of its own).
  box.tabIndex = -1;
  box.focus();
}

/** The share did not answer in the time asked for: say so, and offer another try. */
function showShareRetry() {
  statusPill.hidden = true;
  frameBox.dataset.state = 'view';
  const again = h('button', { type: 'button', class: 'plain' }, 'Try again');
  again.addEventListener('click', () => {
    if (removed) return;
    viewGen += 1;
    openAsChosen();
  });
  viewer.showMessage({
    name: doc?.name ?? '',
    node: h('div', {}, h('p', {}, 'The share did not answer in time, so this file is not open yet.'), again),
  });
  again.focus();
}

/** The file opened after waiting for the share: the fetching status goes and the frame is ready. */
function doneFetching() {
  statusPill.hidden = true;
  frameBox.dataset.state = 'view';
}

/**
 * Asks `request()` (it answers `{status, data, ...}`) and, while the answer says the share is
 * being read, again: at most SHARE_RETRIES more times, SHARE_RETRY_MS apart. Answers null when
 * the page moved on meanwhile.
 */
async function untilReadable(gen, request, onWait) {
  let result = await request();
  let waited = false;
  for (let tries = 0; tries < SHARE_RETRIES && readingShare(result.status, result.data); tries += 1) {
    if (stale(gen)) return null;
    if (tries === 0) onWait();
    waited = true;
    await sleep(SHARE_RETRY_MS);
    if (stale(gen)) return null;
    result = await request();
  }
  return stale(gen) ? null : { ...result, waited };
}

/** Whether an answer says the share is being read for this file (only a file on a share can). */
function readingShare(status, data) {
  return Boolean(doc?.external) && fetchingFromShare(status, data);
}

/** What a refused open of an external file shows; false when the answer is not one of those. */
function showShareFailure(status, data) {
  const refused = openRefusedText(status, data);
  if (refused) {
    showSourceRefused(refused);
    return true;
  }
  if (readingShare(status, data)) {
    showShareRetry();
    return true;
  }
  return false;
}

// Why a picture, sound or film did not show: the server is asked (for one byte of it), and asked
// again while a share is still being read.
async function previewFailed(url, gen, kind, again) {
  const result = await untilReadable(gen, async () => {
    try {
      const response = await fetch(url, { credentials: 'same-origin', headers: { Range: 'bytes=0-0' } });
      const data = response.ok ? null : await response.json().catch(() => null);
      return { status: response.status, data };
    } catch {
      return { status: 0, data: null };
    }
  }, showFetching);
  if (!result || stale(gen)) return;
  const { status, data } = result;
  // The share answered now: show the file again (once, so a file the browser cannot show ends here).
  if (status >= 200 && status < 300 && result.waited && !again) {
    doneFetching();
    return showPreview(kind, gen, true);
  }
  if (status === 404) return showMissing();
  if (showShareFailure(status, data)) return;
  if (status === 423) return recheck(gen);
  return showNoPreview(status === 0 ? messageFor('network') : '');
}

// Text is fetched and put in as text: never as markup, whatever the file holds.
async function showTextPreview(gen) {
  const result = await untilReadable(gen, async () => {
    try {
      const response = await fetch(previewUrl(), { credentials: 'same-origin' });
      if (response.ok) return { status: response.status, response };
      return { status: response.status, data: await response.json().catch(() => null) };
    } catch {
      return { status: 0, data: null };
    }
  }, showFetching);
  if (!result || stale(gen)) return;
  if (!result.response) {
    if (result.status === 0) return showNoPreview(messageFor('network'));
    if (result.status === 404) return showMissing();
    if (showShareFailure(result.status, result.data)) return;
    if (result.status === 423) return recheck(gen);
    return showNoPreview(result.status === 415 ? '' : messageFor('unavailable'));
  }
  if (result.waited) doneFetching();
  const response = result.response;
  const blob = await response.blob();
  const text = await blob.text();
  if (stale(gen)) return;
  viewer.showText({ text, cut: blob.size >= 1024 * 1024, name: doc.name });
}

/** "No preview for this type", with Download (when there is a version to download). */
function showNoPreview(why = '') {
  viewer.showMessage({
    name: doc.name,
    text: why || 'There is no preview for this type of file.',
    detail: why || !knownRevision ? '' : 'Download it to open it on your computer.',
    download: knownRevision ? contentUrl(knownRevision) : null,
    noVersion: !knownRevision,
  });
}

/** The file is gone, or no longer shared: said in the viewer, so the other files stay a step away. */
function showMissing() {
  statusPill.hidden = true;
  frameBox.dataset.state = 'view';
  downloadLink.hidden = true;
  accessLink.hidden = true;
  chrome.setRenamable(false);
  viewer.showMessage({ name: doc?.name ?? '', text: MISSING_DOCUMENT });
}

function showQuarantined(threat) {
  statusPill.hidden = true;
  frameBox.dataset.state = 'failed';
  downloadLink.hidden = true;
  viewer.showMessage({ name: doc.name, node: quarantineNotice(threat), tone: 'stop' });
}

// The scanner holds the file: say so, and look again every 10 seconds, at most 30 times.
async function waitWhileHeld(gen) {
  downloadLink.hidden = true;
  statusPill.hidden = false;
  frameBox.dataset.state = 'connecting';
  chrome.setStatus({ tone: 'connecting', word: HELD_TEXT });
  const box = viewer.showMessage({
    name: doc.name,
    text: `${HELD_TEXT}.`,
    detail: 'It opens here as soon as the scanner has passed it. This page checks again every 10 seconds.',
  });
  const line = box.querySelector('.meta');
  const id = docId;
  const ready = await pollHeld(
    async () => {
      const result = await api('GET', `/docs/${seg(id)}`);
      if (!result.ok) return result.status === 404 ? { missing: true } : null;
      return result.data.scan === 'held' ? null : result.data;
    },
    { stop: () => stale(gen) },
  );
  if (stale(gen)) return;
  if (!ready) {
    chrome.setStatus({ tone: 'connecting', word: 'Still being checked' });
    if (line) line.textContent = 'The scanner has not finished with this file yet. Reload the page later to try again.';
    return;
  }
  if (ready.missing) return showMissing();
  doc = ready;
  knownRevision = doc.revision ?? null;
  showDetail();
  setRole(doc.access);
  showDownload();
  await openAsChosen();
}

// A preview refused as held: the file was held meanwhile (a new version), so ask again.
async function recheck(gen) {
  const result = await api('GET', `/docs/${seg(docId)}`);
  if (stale(gen)) return;
  if (!result.ok) return result.status === 404 ? showMissing() : showNoPreview(messageFor(result.error));
  doc = result.data;
  knownRevision = doc.revision ?? null;
  showDownload();
  if (doc.scan) return openAsChosen();
  return showNoPreview(messageFor('held'));
}

// ---- stepping through the folder's files ----

// The folder's files the viewer steps through, listed once (at most 5,000 entries).
async function loadSiblings() {
  const parent = path.length > 1 ? path[path.length - 2] : null;
  if (!parent || removed) return;
  const children = [];
  let after = null;
  for (let page = 0; page < 10; page += 1) {
    const query = `limit=500${after ? `&after=${encodeURIComponent(after)}` : ''}`;
    const result = await api('GET', `/nodes/${seg(parent.id)}/children?${query}`);
    if (!result.ok) return;
    children.push(...result.data.items);
    after = result.data.next;
    if (!after) break;
  }
  if (removed) return;
  let sort = null;
  try {
    sort = localStorage.getItem('sharecraft-library-sort');
  } catch {
    sort = null; // no storage: by name
  }
  viewer.setList(viewerList(children, docId, sort), docId);
}

// Shows another file of the folder in place: the address, the bar and its actions follow.
async function stepTo(item) {
  const id = item?.id;
  if (removed || !id || id === docId) return;
  const gen = ++viewGen;
  viewer.setCurrent(id);
  const result = await api('GET', `/docs/${seg(id)}`);
  if (stale(gen)) return;
  if (result.ok && result.data.editor !== 'other') {
    location.replace(`/file.html?doc=${seg(id)}`);
    return;
  }
  docId = id;
  history.replaceState(history.state, '', `${location.pathname}?doc=${encodeURIComponent(id)}`);
  chrome.setNodeId(id);
  doc = result.ok ? result.data : { id, name: item.name, editor: 'other', access: null, revision: null };
  knownRevision = doc.revision ?? null;
  showDetail();
  setRole(doc.access);
  showDownload();
  if (!result.ok) {
    if (result.status === 404) return showMissing();
    statusPill.hidden = true;
    frameBox.dataset.state = 'view';
    viewer.showMessage({ name: doc.name, text: messageFor(result.error) });
    return;
  }
  rememberOpened(me.id, { id, name: doc.name, editor: doc.editor, site: path?.[0]?.name ?? '' });
  showCrumbs($('crumbs'), id, { linkLast: false }).then((here) => {
    if (!here || stale(gen)) return;
    path = here.path;
    folder = here.folder;
    chrome.setPlace(path, folder);
  });
  await openAsChosen();
}

async function openEditor() {
  statusPill.hidden = false;
  const editors = await api('GET', '/editors');
  if (removed) return;
  if (!editors.ok) {
    statusPill.hidden = true;
    setNotice({ text: messageFor(editors.error), actions: ['download'] });
    return;
  }
  const installed = editors.data.some((editor) => editor.id === doc.editor);
  if (!installed || !Object.hasOwn(BRIDGES, doc.editor)) {
    statusPill.hidden = true;
    setNotice({
      text: `The ${editorName()} editor is not installed on this server.`,
      actions: ['download'],
    });
    return;
  }
  render();
  if (doc.session === 'live' && BRIDGES[doc.editor].live) {
    // A live document: no file session. The page opens the socket once the editor is ready.
    liveMode = true;
    startEditor();
    return;
  }
  openSocket();
}

// ---- a version from History, read-only ----

// The file page of the file as it is now.
function currentPage() {
  return `/file.html?doc=${seg(docId)}`;
}

/**
 * Shows the version `versionRevision` read-only, with no session: WordCraft and GridCraft load
 * it in the editor, whose saves are kept from the server; other types show their normal preview
 * of it; anything else offers it as a download. A bar says which version it is, with Restore for
 * those who may restore it and a way back to the file as it is now.
 */
async function openVersion() {
  knownRevision = versionRevision;
  showDetail();
  chrome.setRenamable(false);
  setRole(doc.access);
  showDownload();
  const history = await api('GET', `/docs/${seg(docId)}/history`);
  if (removed) return;
  const versions = history.ok && Array.isArray(history.data?.versions) ? history.data.versions : [];
  versionRow = versions.find((version) => version?.revision === versionRevision) ?? null;
  const row = history.ok ? historyRows(history.data).find((one) => one.revision === versionRevision) : null;
  notice = {
    kind: 'version',
    role: 'status',
    text: versionBar(versionRow),
    actions: row?.canRestore ? ['restore', 'current'] : ['current'],
  };
  frameBox.dataset.state = 'view';
  chrome.setStatus({ tone: 'view' });
  const gen = viewGen;
  if (doc.editor !== 'other' && Object.hasOwn(BRIDGES, doc.editor)) {
    const editors = await api('GET', '/editors');
    if (removed) return;
    if (editors.ok && editors.data.some((editor) => editor.id === doc.editor)) {
      statusPill.hidden = false;
      render();
      loadEditor();
      return;
    }
  }
  statusPill.hidden = true;
  render();
  const kind = previewKindOf(doc.name);
  if (!kind) return showNoPreview();
  if (kind === 'text') return showVersionText(gen);
  // Read as the editor reads it: an attachment is what a download manager takes over.
  const url = editorContentUrl(versionRevision);
  const failed = () => {
    if (!stale(gen)) showNoPreview(messageFor('unavailable'));
  };
  if (kind === 'image') viewer.showImage({ url, name: doc.name, onError: failed });
  else viewer.showMedia(kind, { url, name: doc.name, onError: failed });
}

// A text version, fetched and put in as text.
async function showVersionText(gen) {
  const result = await fetchContent(versionRevision);
  if (stale(gen)) return;
  if (!result.ok) {
    const refused = openRefusedText(result.status, result.data);
    return showNoPreview(refused || messageFor(result.error));
  }
  const bytes = result.bytes ?? new Uint8Array();
  const text = new TextDecoder().decode(bytes.subarray(0, 1024 * 1024));
  viewer.showText({ text, cut: bytes.length >= 1024 * 1024, name: doc.name });
}

// Restores the version shown, then opens the file as it is now; a refusal says why on the bar.
async function restoreShownVersion(button) {
  button.disabled = true;
  const answer = await restoreVersion(docId, versionRevision);
  if (removed) return;
  if (answer.ok) {
    location.assign(currentPage());
    return;
  }
  button.disabled = false;
  setNotice({ ...notice, text: `${versionBar(versionRow)} ${answer.text}` });
}

// ---- document ----

// The document id in the address, or '' when the address holds anything else.
function documentId() {
  const id = (new URLSearchParams(location.search).get('doc') ?? '').toLowerCase();
  return /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(id) ? id : '';
}

function editorName() {
  if (doc.editor === 'other') return 'File';
  return Object.hasOwn(EDITORS, doc.editor) ? EDITORS[doc.editor].name : doc.editor;
}

function showDetail() {
  chrome.setName(doc.name);
  chrome.setRenamable(can(doc.access, 'edit'));
  document.title = `${doc.name} — ShareCraft`;
}

// The breadcrumb, and closing the file goes back to the folder it is in.
async function showPlace() {
  const here = await showCrumbs($('crumbs'), docId, { linkLast: false });
  if (!here) return;
  folder = here.folder;
  path = here.path;
  await siteChrome(path[0].id, { frame: true, navigation: false });
  chrome.setPlace(path, folder);
  if (folder) $('back').href = pageFor(folder.kind, folder.id);
}

// Those who manage access get the Access link; everyone else does not.
function setRole(access) {
  accessLink.hidden = removed || !can(access, 'manage_access');
  accessLink.href = `/access.html?id=${seg(docId)}`;
}

function contentUrl(revision) {
  return `/api/docs/${seg(docId)}/content?revision=${encodeURIComponent(revision)}`;
}

// The editor's own read of a revision: the same bytes, answered without the attachment header a
// download manager would take over.
function editorContentUrl(revision) {
  return `${contentUrl(revision)}&for=editor`;
}

/** A SharePoint file says who has it checked out and, to the library's owners, links to its page there. */
function showSharePointNote() {
  const box = $('sharepoint-note');
  const { checkedOut, url, linkText } = sharePointFileNote(removed ? null : doc?.external);
  const parts = [];
  // A GitHub file stored with Git LFS says it stays read-only (the answer marks only those).
  const githubNote = removed ? null : queueTexts('github').fileNote(doc?.external);
  if (githubNote) parts.push(h('span', {}, githubNote));
  if (checkedOut) parts.push(h('span', {}, checkedOut));
  if (url) parts.push(h('a', { href: url, target: '_blank', rel: 'noopener noreferrer' }, linkText));
  box.replaceChildren(...parts.flatMap((part, at) => (at ? [' ', part] : [part])));
  box.hidden = parts.length === 0;
}

// Open in desktop: DriveCraft opens the file. "Live" is the room's own state: other people are editing it here.
desktopButton.addEventListener('click', () => {
  openFromClick({ library: writeLibrary(), item: docId, name: doc.name, live: desktopLive(doc.editor, liveMode && !onlyEditor(livePeople, true)) });
});

// The bar's Download link fetches the revision this page knows; there is none before a save.
function showDownload() {
  downloadLink.hidden = removed || !knownRevision;
  // Open in desktop needs a stored file and a wide window; the server may have it off.
  if (downloadLink.hidden) desktopButton.hidden = true;
  else {
    Promise.all([desktopAvailable(), libraryKind()]).then(([ok, kind]) => {
      desktopButton.hidden = !(ok && !downloadLink.hidden && offerFor({ kind, library: writeLibrary(), item: docId }));
    });
  }
  if (knownRevision && !removed) downloadLink.href = contentUrl(knownRevision);
  else downloadLink.removeAttribute('href');
  // A live document's stored file can be behind what everyone sees (G5 Task 5's mark).
  const note = liveMode && !removed ? downloadNote(doc, { savedSince: liveSavedSince, unsaved: liveTrack.unsaved }) : '';
  if (note) {
    downloadLink.title = `${note}.`;
    downloadLink.setAttribute('aria-label', `Download. ${note}.`);
  } else {
    downloadLink.removeAttribute('title');
    downloadLink.removeAttribute('aria-label');
  }
  // Said on screen too, under the bar (Download is in the menu on a narrow screen).
  const visible = note && !downloadLink.hidden ? `${note}.` : '';
  if (downloadNoteLine.textContent !== visible) downloadNoteLine.textContent = visible;
  downloadNoteLine.hidden = !visible;
}

function showProblem(text, linkNearest = false) {
  statusPill.hidden = true;
  editorArea.replaceChildren();
  $('problem').textContent = text;
  if (linkNearest) linkNearestPlace($('problem'), path);
}

// The server removed this page, or the document is gone: nothing of it stays on the screen or
// in memory, and the page does not reconnect.
function stopRemoved(reason) {
  removed = true;
  clearTimeout(bannerTimer);
  liveSession?.close();
  liveSession = null;
  liveBanner = null;
  livePeople = [];
  clearTimeout(retryTimer);
  clearTimeout(readyTimer);
  queue.drop();
  mine = null;
  initialBytes = null;
  downloadNext = false;
  clearTimeout(downloadNextTimer);
  for (const url of objectUrls) URL.revokeObjectURL(url);
  objectUrls.clear();
  editorDirty = false;
  seatToken = null;
  seat = null;
  holder = false;
  notice = null;
  bridge?.close();
  bridge = null;
  frame?.remove();
  frame = null;
  setRole(null);
  saveButton.hidden = true;
  showDownload();
  chrome.setName('Document');
  chrome.setRenamable(false);
  chrome.setPresence([], null);
  document.title = 'ShareCraft — Document';
  setBanner(null);
  const old = socket;
  socket = null;
  joined = false;
  old?.close();
  showProblem(
    reason === 'missing' ? MISSING_DOCUMENT : removedMessage(reason),
    reason === 'deleted',
  );
  if (reason === 'missing') offerRequest($('problem'), docId);
}

// ---- socket ----

function openSocket() {
  clearTimeout(retryTimer);
  if (removed) return;
  const scheme = location.protocol === 'https:' ? 'wss' : 'ws';
  const ws = new WebSocket(`${scheme}://${location.host}/ws/docs/${seg(docId)}`);
  socket = ws;
  inSession = true;
  joined = false;
  ws.onopen = () => {
    if (ws === socket) ws.send(JSON.stringify({ type: 'join', client: clientId }));
  };
  ws.onmessage = (event) => {
    if (ws !== socket || removed) return;
    let message;
    try {
      message = JSON.parse(event.data);
    } catch {
      ws.close();
      return;
    }
    handle(message);
  };
  ws.onclose = () => {
    if (ws === socket) closed();
  };
}

// The socket is gone: the editor stays, saving pauses, and the page joins again later.
function closed() {
  socket = null;
  joined = false;
  if (removed) return;
  queue.pause();
  updateStatus({ type: 'offline' });
  retryTimer = setTimeout(openSocket, delay);
  delay = Math.min(delay * 2, MAX_DELAY);
  checkStillAllowed();
}

// A closed socket may mean the document or the access to it is gone.
async function checkStillAllowed() {
  if (checking) return;
  checking = true;
  const result = await api('GET', `/docs/${seg(docId)}`); // 401 goes to the sign-in page
  checking = false;
  if (!removed && !result.ok && result.status === 404) stopRemoved('missing');
}

function handle(message) {
  switch (message?.type) {
    case 'joined':
      onJoined(message);
      break;
    case 'seat':
      onSeat(message.seat);
      break;
    case 'save':
      if (message.state === 'saved') onSaved(message.revision ?? null);
      break;
    case 'access':
      onAccess(message.can_edit === true);
      break;
    case 'removed':
      stopRemoved(message.reason);
      break;
    case 'people':
      showPeople(message.participants);
      break;
    default:
      break;
  }
}

function onJoined(message) {
  const first = !everJoined;
  joined = true;
  everJoined = true;
  delay = FIRST_DELAY;
  canEdit = message.can_edit === true;
  showPeople(message.participants);
  const revision = message.revision ?? null;
  updateStatus({ type: 'online' });
  if (first) {
    takeSeat(message.seat);
    knownRevision = contentRevision(revision, doc);
    showDownload();
    render();
    loadEditor();
    return;
  }
  if (savingStopped) {
    seat = withoutToken(message.seat);
    render();
    return;
  }
  const wasHolder = holder;
  if (wasHolder && message.seat?.state !== 'yours') {
    loseSeat(message.seat);
    return;
  }
  takeSeat(message.seat);
  if (holder) {
    judgeRevision(revision, () => stopSaving(wasHolder ? MOVED_ON : NEWER));
  } else {
    judgeRevision(revision, () => setNotice({ kind: 'newer', text: NEWER, actions: ['reload'] }));
  }
  if (!savingStopped) {
    queue.resume();
    // A save refused while the connection was down (its seat token had lapsed, or the server
    // could not be reached) goes again now that the seat is held again.
    const failed = queue.failure?.status;
    if (holder && (failed === 0 || failed === 403 || failed === 503)) queue.retry();
  }
  render();
}

function onSeat(next) {
  if (savingStopped) {
    // A page that lost the right to edit says who has the seat once it may edit again.
    seat = withoutToken(next);
    render();
    return;
  }
  if (holder && next?.state !== 'yours') {
    loseSeat(next);
    return;
  }
  takeSeat(next);
  render();
}

// This page held the seat and no longer does: someone else took it, or the right to edit was
// taken away. Either way it never saves again without a reload. A lost right is told by the
// seat banner, which follows the right to edit if it comes back.
function loseSeat(next) {
  seat = withoutToken(next);
  if (canEdit) {
    stopSaving(SEAT_GONE);
    return;
  }
  savingStopped = 'lost the right to edit';
  lostEdit = true;
  holder = false;
  seatToken = null;
  queue.stop();
  render();
}

// This person's rights changed while connected. The page stays as it is: the role line and the
// Access link follow the server's answer, and the seat follows the server's `seat` message (a
// holder who may no longer edit is sent `seat: free` next, which stops saving).
function onAccess(can) {
  canEdit = can;
  refreshRole();
  render();
}

async function refreshRole() {
  const check = ++roleCheck;
  const result = await api('GET', `/docs/${seg(docId)}`); // 401 goes to the sign-in page
  if (check !== roleCheck || removed) return;
  if (result.ok) {
    doc = { ...doc, name: result.data.name, access: result.data.access };
    showDetail();
    setRole(doc.access);
  } else if (result.status === 404) {
    stopRemoved('missing');
  }
}

function onSaved(revision) {
  judgeRevision(revision, () => {
    if (holder && !savingStopped) stopSaving(NEWER);
    else setNotice({ kind: 'newer', text: NEWER, actions: ['reload'] });
  });
}

// Calls `newer` if `revision` is one this page does not have. While an upload is under way the
// revision may be the one it is storing, so the question waits for its answer.
function judgeRevision(revision, newer) {
  if (revision == null || revision === knownRevision || ours.has(revision)) return;
  if (queue.busy) {
    laterRevisions.push([revision, newer]);
    return;
  }
  newer();
}

function withoutToken(next) {
  if (next?.state === 'taken') {
    return { state: 'taken', by: { name: String(next.by?.name ?? ''), user: String(next.by?.user ?? '') } };
  }
  return { state: next?.state === 'yours' ? 'yours' : next?.state === 'free' ? 'free' : 'unknown' };
}

function takeSeat(next) {
  seat = withoutToken(next);
  holder = next?.state === 'yours' && typeof next.token === 'string' && !savingStopped;
  seatToken = holder ? next.token : null;
}

// The page will not upload again: it says why and offers the person's copy and a reload.
function stopSaving(text) {
  savingStopped = text;
  holder = false;
  seatToken = null;
  queue.stop();
  updateStatus({ type: 'not_stored' });
  setNotice({ kind: 'stopped', text, actions: ['mycopy', 'reload'] });
}

// ---- editor ----

async function loadEditor() {
  let bytes = null;
  if (knownRevision) {
    const gen = viewGen;
    // A file on a share is read when it is first asked for: ask again while that is under way.
    const result = await untilReadable(
      gen,
      () => fetchContent(knownRevision),
      () => setNotice({ role: 'status', text: FETCHING_TEXT }),
    );
    if (removed || !result) return;
    if (result.waited) {
      notice = null;
      render();
    }
    if (!result.ok) {
      if (result.status === 404) checkStillAllowed();
      if (readingShare(result.status, result.data)) {
        setNotice({ text: 'The share did not answer in time, so this file is not open yet.', actions: ['reopen', 'reload'] });
        return;
      }
      const refused = openRefusedText(result.status, result.data);
      if (refused) {
        setNotice({ text: refused, actions: ['reopen'] });
        return;
      }
      setNotice({ text: `The file could not be downloaded. ${messageFor(result.error)}`, actions: ['reload'] });
      return;
    }
    // An empty file (a new blank document in a bucket or SharePoint library) starts the editor
    // empty, as a document never saved does.
    bytes = result.bytes?.length ? result.bytes : null;
  }
  initialBytes = bytes;
  startEditor();
}

async function fetchContent(revision) {
  let response;
  try {
    response = await fetch(editorContentUrl(revision), { credentials: 'same-origin' });
  } catch {
    return { ok: false, status: 0, error: 'network' };
  }
  if (response.status === 204) return { ok: true, bytes: null };
  if (!response.ok) {
    const data = await response.json().catch(() => null);
    const error = typeof data?.error === 'string' ? data.error : 'unknown';
    if (response.status === 401 && error === 'not_signed_in') goToSignIn();
    return { ok: false, status: response.status, error, data };
  }
  try {
    return { ok: true, bytes: new Uint8Array(await response.arrayBuffer()) };
  } catch {
    return { ok: false, status: 0, error: 'network' };
  }
}

function startEditor() {
  const element = h('iframe', {
    title: `${editorName()} editor`,
    allow: 'clipboard-read; clipboard-write',
  });
  // The bridge listens before the editor can say it is ready. A version from History is only
  // shown: the editor's saves and unsaved changes never reach this page.
  const connectFrame = versionRevision ? connectViewOnly : connectEditor;
  bridge = connectFrame(element, BRIDGES[doc.editor], {
    ready: onReady,
    save: onEditorSave,
    dirty: onDirty,
    failed: ({ error, notAnswering }) => {
      if (removed) return;
      // Not answering in time passes: a later save that goes through settles it. A stop or a
      // save failure stays on the screen with its actions.
      if (notAnswering) setNotice(noticeAfter(notice, { kind: 'not_answering', text: error }));
      else editorFailed(error ? `The editor reported a problem: ${error}` : 'The editor reported a problem.');
    },
  });
  readyTimer = setTimeout(() => editorFailed('The editor did not start within 60 seconds.'), READY_TIMEOUT);
  element.src = editorUrl(doc.editor, me.name);
  frame = element;
  editorArea.replaceChildren(element);
}

function onReady() {
  if (editorReady || removed) return;
  editorReady = true;
  clearTimeout(readyTimer);
  clearNotReady();
  if (liveMode) {
    startLive();
    return;
  }
  // A document that was never saved has no bytes: the editor starts empty on its own.
  bridge.start(doc.name, initialBytes);
  initialBytes = null;
  updateStatus({ type: 'opened', canSave: editing() });
  render();
}

// ---- live session (G5) ----

// The editor is ready: the page carries its live session from now on (live-host.js).
function startLive() {
  liveCanEdit = can(doc.access, 'edit');
  liveSession = connectLive(frame, BRIDGES[doc.editor], docId, {
    canEdit: liveCanEdit,
    memory: liveMemory,
    state: (state) => {
      liveState = state;
      liveTrack = trackUnsaved(liveTrack, { type: 'state', waiting: state.waiting });
      // The editor answered: an offer to reload it is over.
      liveBanner = pickBanner(liveBanner, { topic: 'not_answering', clear: true });
      // Joined again: what was said about reconnecting is over.
      if (state.phase === 'live') showLive({ topic: 'connection', clear: true });
      else render();
    },
    opened: () => {
      // A new connection: a pause from before it is the room's to repeat (it does to a joiner).
      livePaused = false;
      showLive({ topic: 'paused', clear: true });
    },
    look: liveLook,
    removed: (reason) => stopRemoved(reason),
    stopped: (why) => {
      liveSession?.close();
      liveSession = null;
      liveStopped = true;
      showLive(liveNotice('stop', why, liveContext()));
    },
    reloadEditor: reloadLiveEditor,
    offerReload: () => showLive(liveNotice('stop', 'not_answering', liveContext())),
    reset: (kind) => showLive(liveNotice('reset', kind, liveContext())),
    access: (yes) => {
      liveCanEdit = yes;
      render();
    },
    entry: (seq) => {
      liveTrack = trackUnsaved(liveTrack, { type: 'head', seq });
    },
    changed: () => {
      liveTrack = trackUnsaved(liveTrack, { type: 'sent' });
      showDownload();
      render();
    },
    saving: (on) => {
      liveSaving = on;
      render();
    },
    notice: (notice) => {
      if (notice.kind === 'paused') livePaused = true;
      if (notice.kind === 'resumed') livePaused = false;
      showLive(liveNotice('editor', notice, liveContext()));
    },
    peek: onLivePeek,
  });
}

// A server message the page reads itself (live-host.js PEEKED); the final ones come as stops.
function onLivePeek(message) {
  switch (message.type) {
    case 'people':
      livePeople = Array.isArray(message.people) ? message.people : [];
      showPeople(livePeople);
      // Whether this tab is the only one that could save may have changed during a pause.
      if (livePaused && liveBanner?.topic === 'paused') liveBanner = liveNotice('server', { type: 'changes_paused' }, liveContext());
      break;
    case 'changes_paused':
      livePaused = true;
      break;
    case 'changes_resumed':
      livePaused = false;
      break;
    case 'saved':
      if (typeof message.revision === 'string' && message.revision.length <= 128) {
        knownRevision = message.revision;
        liveSavedSince = true;
        // Only changes this stored version can hold stop counting as unsaved (trackUnsaved).
        liveTrack = trackUnsaved(liveTrack, { type: 'saved', through: message.through });
        showDownload();
      }
      break;
    default:
      break;
  }
  showLive(liveNotice('server', message, liveContext()));
}

// What the live wording needs to know about this page and the room.
function liveContext() {
  return {
    nameOf: (participant) => livePeople.find((person) => person?.participant === participant)?.name ?? null,
    onlyEditor: onlyEditor(livePeople, liveCanEdit),
    canManage: can(doc?.access, 'manage_access'),
    editorName: EDITORS[doc?.editor]?.name ?? null,
  };
}

// The live session's banner after `next` (one banner; a stop stays until the page reloads).
function showLive(next) {
  if (removed) return;
  liveBanner = pickBanner(liveBanner, next);
  render();
}

// The editor stopped answering: a fresh editor joins as a new client.
function reloadLiveEditor() {
  if (removed) return;
  liveBanner = pickBanner(liveBanner, { topic: 'not_answering', clear: true });
  liveSession?.close();
  liveSession = null;
  bridge?.close();
  editorReady = false;
  startEditor();
  // The banner and its button are gone: focus goes to the new editor, not to the page's end.
  frame?.focus();
}

function onDirty({ dirty }) {
  if (removed) return;
  editorDirty = dirty;
  updateStatus({ type: 'dirty', dirty });
  // The editor is answering; and whether there is a copy to offer may have changed.
  if (!clearNotReady()) render();
}

function editorFailed(text) {
  clearTimeout(readyTimer);
  if (removed) return;
  setNotice({ kind: 'editor', text, actions: ['download'] });
}

function onEditorSave({ name, bytes }) {
  if (removed) return;
  if (downloadNext) {
    downloadNext = false;
    clearTimeout(downloadNextTimer);
    editorDirty = false;
    mine = bytes;
    downloadBytes(bytes, doc.name);
    return;
  }
  if (classifySave(EDITORS[doc.editor]?.extension, name) === 'export') {
    // An export leaves the document as it was: its own `dirty` messages still count.
    downloadBytes(bytes, name || 'export');
    return;
  }
  // The editor counts its document saved once it hands the bytes over.
  editorDirty = false;
  if (savingStopped) {
    // The stopped queue keeps it as the newest copy and uploads nothing.
    queue.offer(bytes);
    repeatBanner();
    return;
  }
  if (!canSave()) {
    mine = bytes;
    repeatBanner();
    return;
  }
  queue.offer(bytes);
}

// ---- saving ----

// Uploads `bytes` with the seat token, based on the revision this page last knew.
async function upload(bytes) {
  const token = seatToken;
  if (!token || removed) return { ok: false, status: 403 };
  const base = knownRevision ? `?base=${encodeURIComponent(knownRevision)}` : '';
  let response;
  try {
    response = await fetch(`/api/docs/${seg(docId)}/content${base}`, {
      method: 'PUT',
      credentials: 'same-origin',
      headers: { 'X-ShareCraft-Seat': token, 'Content-Type': 'application/octet-stream' },
      body: bytes,
    });
  } catch {
    return { ok: false, status: 0 };
  }
  const data = await response.json().catch(() => null);
  const error = typeof data?.error === 'string' ? data.error : null;
  if (response.status === 401 && error === 'not_signed_in') goToSignIn();
  if (response.ok && typeof data?.revision === 'string') {
    if (!removed) {
      ours.add(data.revision);
      knownRevision = data.revision;
      showDownload();
    }
    return { ok: true };
  }
  // The seat was given to this page again (a rejoin) while the upload was under way: the old
  // token was refused, the new one may not be.
  const staleSeat = response.status === 403 && seatToken !== null && seatToken !== token;
  return { ok: false, status: response.ok ? 0 : response.status, error, staleSeat };
}

function onQueue(event) {
  if (removed) return;
  if (event.type === 'saving') {
    if (!savingStopped) updateStatus({ type: 'saving' });
    if (notice?.kind === 'save' || notice?.kind === 'not_ready') setNotice(null);
  } else if (event.type === 'stored') {
    if (!savingStopped) updateStatus({ type: 'stored' });
    // The editor hears that its save is stored (an editor that needs telling); a save that
    // went through also settles an earlier save problem or an editor that did not answer.
    bridge?.stored(event.bytes);
    if (notice?.kind === 'save' || notice?.kind === 'not_answering') setNotice(null);
  } else if (event.type === 'not_stored') {
    if (event.result.staleSeat && canSave()) {
      // Sent again with the new token: the refused save, or the newer one already waiting.
      if (queue.failure) queue.retry();
    } else if (!savingStopped) {
      const failure = saveFailure(event.result, queue.failure !== null);
      if (failure.stop) {
        // The file moved on: this page load does not save again.
        stopSaving(failure.text);
      } else {
        updateStatus({ type: 'not_stored' });
        setNotice({ kind: 'save', text: failure.text, actions: failure.actions });
      }
    }
  }
  // Revisions announced during the upload can be judged now.
  const later = laterRevisions;
  laterRevisions = [];
  for (const [revision, newer] of later) judgeRevision(revision, newer);
}

// The bytes the editor saved and the server does not have, downloaded under the document's
// name. With none kept, the editor is asked to save, and that save is the copy.
function downloadMyCopy() {
  const bytes = queue.kept ?? mine;
  if (bytes) {
    downloadBytes(bytes, doc.name);
    return;
  }
  downloadNext = Boolean(bridge?.requestSave());
  clearTimeout(downloadNextTimer);
  // An editor that posts no save does not leave a later real save diverted to a download.
  if (downloadNext) downloadNextTimer = setTimeout(() => (downloadNext = false), COPY_TIMEOUT);
  else notReady();
}

// The editor could not be asked to save: its interface is not there yet.
// It goes once the editor next reports in, a save starts, or after a few seconds, so that it
// never stays over the banner about the seat.
function notReady() {
  setNotice(noticeAfter(notice, { kind: 'not_ready', text: NOT_READY }));
  clearTimeout(notReadyTimer);
  notReadyTimer = setTimeout(clearNotReady, NOT_READY_FOR);
}

// Takes a "not ready yet" notice away; returns whether there was one.
function clearNotReady() {
  clearTimeout(notReadyTimer);
  if (notice?.kind !== 'not_ready') return false;
  setNotice(null);
  return true;
}

function downloadBytes(bytes, name) {
  const url = URL.createObjectURL(new Blob([bytes], { type: 'application/octet-stream' }));
  const link = h('a', { href: url, download: name, hidden: true });
  document.body.append(link);
  link.click();
  link.remove();
  objectUrls.add(url);
  setTimeout(() => {
    URL.revokeObjectURL(url);
    objectUrls.delete(url);
  }, 60_000);
}

// ---- status and banner ----

function updateStatus(event) {
  status = nextStatus(status, event);
  frameBox.dataset.state = status.tone;
  chrome.setStatus({ tone: status.tone, text: status.text });
}

// The other people in the file, as avatars in the bar (this person's own tabs left out).
function showPeople(participants) {
  if (!removed) chrome.setPresence(participants, typeof me?.id === 'string' ? me.id : null);
}

function setNotice(next) {
  notice = next;
  render();
}

function render() {
  if (removed) return;
  saveButton.hidden = !(canSave() && editorReady);
  // A page that lost the right to edit with something still to lose says "Not saved".
  if (liveMode) {
    // A live document has no seat and no Save: the status follows the room (Proposal 14).
    const label = chrome.setStatus(liveStatus(liveStatusState()));
    frameBox.dataset.state = label.tone;
    // A live stop is never covered by the page's own notice (shownBanner).
    setBanner(shownBanner(notice, liveBanner, liveState?.waiting ?? 0));
    return;
  }
  if (lostEdit && somethingToLose() && !status.failed) updateStatus({ type: 'not_stored' });
  if (editorReady) updateStatus({ type: 'seat', canSave: editing() });
  // When nothing else needs saying: why this page does not save, with the person's copy when
  // there is one to lose.
  const quiet = seatBanner({
    joined: everJoined,
    holder,
    stopped: savingStopped !== '',
    lostEdit,
    canEdit,
    seat,
    me: typeof me?.id === 'string' ? me.id : '',
    mine: mine !== null || queue.kept !== null,
    unsaved: editorDirty,
  });
  setBanner(notice ?? quiet);
}

function liveStatusState() {
  if (!editorReady) return { phase: 'joining', canEdit: liveCanEdit };
  return {
    phase: liveSession ? (liveState?.phase ?? 'joining') : 'offline',
    waiting: liveState?.waiting ?? 0,
    canEdit: liveCanEdit && liveState?.canEdit !== false,
    paused: livePaused,
    saving: liveSaving,
    unsaved: liveTrack.unsaved,
    stopped: liveStopped,
  };
}

// Says the banner again, so that it is announced again.
function repeatBanner() {
  bannerKey = '';
  bannerText.textContent = '';
  setTimeout(render, 150);
}

// One banner under the bar, at most two actions. A stop is an alert; live information is a
// quiet status. Every text goes in as text (textContent), never as markup.
function setBanner(next) {
  const actions = (next?.actions ?? [])
    .filter((kind) => (kind !== 'download' || knownRevision) && (kind !== 'copy' || typeof next.copy === 'string'))
    .slice(0, 2);
  const alert = next?.role === 'alert';
  const key = next ? `${next.role ?? ''}\n${next.text}\n${actions.join(',')}\n${next.copy ?? ''}` : '';
  if (key === bannerKey) return;
  bannerKey = key;
  clearTimeout(bannerTimer);
  const role = alert ? 'alert' : 'status';
  const write = () => {
    bannerText.textContent = next?.text ?? '';
    bannerActions.replaceChildren(...actions.map((kind) => actionControl(kind, next)));
    banner.classList.toggle('idle', !next);
  };
  banner.classList.toggle('info', next?.role === 'status');
  if (banner.getAttribute('role') === role) {
    write();
    return;
  }
  // A region that becomes live and changes at once is not announced by every screen reader:
  // the role changes first, with the region empty, and the text follows.
  banner.setAttribute('role', role);
  banner.setAttribute('aria-live', alert ? 'assertive' : 'polite');
  bannerText.textContent = '';
  bannerTimer = setTimeout(write, 100);
}

function actionControl(kind, shown) {
  if (kind === 'download') {
    return h('a', { class: 'button plain', href: contentUrl(knownRevision), download: '' }, 'Download');
  }
  if (kind === 'current') return h('a', { class: 'button plain', href: currentPage() }, 'Open current');
  if (kind === 'restore') {
    const button = h('button', { type: 'button', class: 'plain' }, 'Restore');
    button.addEventListener('click', () => restoreShownVersion(button));
    return button;
  }
  const [label, run] = {
    retry: ['Try again', () => queue.retry()],
    mycopy: ['Download my copy', downloadMyCopy],
    reload: ['Reload', () => location.reload()],
    reopen: ['Try again', () => {
      if (removed) return;
      notice = null;
      render();
      loadEditor();
    }],
    reloadEditor: ['Reload editor', reloadLiveEditor],
    copy: ['Copy text', (event) => copyKeptText(shown, event.currentTarget)],
    activity: ['Open Activity', (event) => {
      if (!removed && doc) activityPanel().open({ id: docId, name: doc.name, me, opener: event.currentTarget });
    }],
  }[kind];
  const button = h('button', { type: 'button', class: 'plain' }, label);
  button.addEventListener('click', run);
  return button;
}

// The text a change that was not applied kept, to the clipboard; the button says how it went.
// The banner says how it went, so a screen reader hears it (a changed button label is silent).
async function copyKeptText(shown, button) {
  if (typeof shown?.copy !== 'string') return;
  let result;
  try {
    await navigator.clipboard.writeText(shown.copy);
    result = 'Your text was copied.';
    button.textContent = 'Copied';
  } catch {
    result = "Your text couldn't be copied.";
    button.textContent = "Couldn't copy";
  }
  if (removed || liveBanner !== shown) return;
  liveBanner = { ...shown, text: `${shown.text} ${result}` };
  render();
}
