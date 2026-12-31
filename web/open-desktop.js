// "Open in desktop": hands a drivecraft:open link to the browser so DriveCraft opens the file,
// and offers the desktop apps when nothing answers.
import { api, confirmDialog, h } from './common.js';
import { showToast } from './toast.js';

export const LINK_LIMIT = 2048;
const ID = /^[A-Za-z0-9_-]{1,100}$/;
const DEFAULT_INSTALLER = 'https://github.com/ThineCraft/DriveCraft/releases/latest';
const CANT_OPEN = "This file can't be opened on the desktop.";
const LIVE_TEXT = 'Others are editing this in the browser. Changes you make on the desktop will wait until they finish.';

/** Whether both ids are ones DriveCraft's parser accepts. */
export function canOpenInDesktop(library, item) {
  return ID.test(String(library ?? '')) && ID.test(String(item ?? ''));
}

/**
 * Whether a file is offered Open in desktop: its library is a document library (a missing
 * kind counts as one) and both ids are ones DriveCraft accepts. Images, templates and assets
 * are not opened on the desktop.
 */
export function offerFor({ kind, library, item }) {
  return (kind ?? 'document') === 'document' && canOpenInDesktop(library, item);
}

/** The link DriveCraft's parser accepts. The name is shortened (never the ids) to fit LINK_LIMIT. */
export function desktopLink({ origin, library, item, name }) {
  if (!canOpenInDesktop(library, item)) throw new Error('not a library or item id');
  const server = new URL(origin).origin;
  const build = (shown) =>
    `drivecraft:open?server=${encodeURIComponent(server)}&library=${encodeURIComponent(library)}&item=${encodeURIComponent(item)}&name=${encodeURIComponent(shown)}`;
  // A lone surrogate cannot be encoded; replace it with U+FFFD.
  let shown = String(name ?? '').replace(/[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/g, '\uFFFD');
  let link = build(shown);
  if (link.length <= LINK_LIMIT) return link;
  // Keep the last extension; cut the base from the end, a whole character at a time.
  const dot = shown.lastIndexOf('.');
  const ext = dot > 0 ? shown.slice(dot) : '';
  let base = [...(dot > 0 ? shown.slice(0, dot) : shown)];
  while (base.length > 0) {
    base.pop();
    shown = base.join('') + ext;
    link = build(shown);
    if (link.length <= LINK_LIMIT) return link;
  }
  return build('');
}

/** True only if the page neither lost focus nor was hidden while the link was handled. */
export function shouldOfferInstall({ blurred, hidden }) {
  return !blurred && !hidden;
}

const RETRY_AFTER = 30000; // after a failed ask, wait this long before asking again
let answer = null;  // the server's /api/desktop answer, kept once it has come (never a failure)
let pending = null; // the one ask in flight, shared by every caller
let failedAt = -Infinity;
let now = () => Date.now();

/** Forgets what was kept (tests), and sets the clock they use. */
export function forgetDesktopAnswer(clock = () => Date.now()) {
  answer = null;
  pending = null;
  failedAt = -Infinity;
  now = clock;
}

function desktopInfo() {
  if (answer) return Promise.resolve(answer);
  if (pending) return pending;
  if (now() - failedAt < RETRY_AFTER) return Promise.resolve(null);
  pending = api('GET', '/desktop')
    .then((got) => {
      pending = null;
      if (!got.ok || typeof got.data?.enabled !== 'boolean') {
        failedAt = now(); // not kept as an answer
        return null;
      }
      answer = got.data;
      return answer;
    })
    .catch(() => {
      // A request that threw: not kept as an answer, and not asked again for a while.
      pending = null;
      failedAt = now();
      return null;
    });
  return pending;
}
/** Whether this window offers Open in desktop: a wide, fine-pointer window and the server has it on. A failed ask counts as no this time. */
export async function desktopAvailable() {
  const match = (query) => globalThis.matchMedia?.(query).matches === true;
  if (match('(max-width: 760px)') || match('(pointer: coarse)')) return false;
  return (await desktopInfo())?.enabled === true;
}

async function installerUrl() {
  const url = (await desktopInfo())?.installer_url;
  try {
    if (typeof url === 'string' && new URL(url).protocol === 'https:') return url;
  } catch {
    // fall through to the default address
  }
  return DEFAULT_INSTALLER;
}
// The install offer: Install, try again, or Cancel. Resolves 'install', 'again' or 'cancel'.
function installDialog(url) {
  return new Promise((resolve) => {
    const dialog = h('dialog', { 'aria-label': 'Open in desktop', 'aria-describedby': 'open-desktop-text' });
    const install = h('button', { type: 'button' }, 'Install the desktop apps');
    const again = h('button', { type: 'button', class: 'plain' }, 'I have them, try again');
    const cancel = h('button', { type: 'button', class: 'plain' }, 'Cancel');
    dialog.append(h('p', { id: 'open-desktop-text' }, 'The ThineCraft desktop apps are not on this PC.'), h('div', { class: 'row end' }, cancel, again, install));
    let answered = false;
    const answer = (value) => {
      if (answered) return;
      answered = true;
      if (dialog.open) dialog.close();
      dialog.remove();
      resolve(value);
    };
    install.addEventListener('click', () => {
      window.open(url, '_blank', 'noopener'); // in the click itself, so the browser allows it
      answer('install');
    });
    again.addEventListener('click', () => answer('again'));
    cancel.addEventListener('click', () => answer('cancel'));
    dialog.addEventListener('close', () => answer('cancel'));
    document.body.append(dialog);
    dialog.showModal();
    install.focus();
  });
}

let busy = false;
let tell = showToast;

/** Replaces the toast function (tests). */
export function setNotifier(fn) {
  tell = fn;
}

/**
 * Whether Open in desktop warns that others are editing (D431): `live` is the room's state.
 * GridCraft and WordCraft documents are left out: the desktop editors join the same
 * live room (GridCraft from ThineCraft desktop 0.3.0 onward, WordCraft from later versions).
 * PdfCraft is not left out: desktop PdfCraft does not join live rooms yet.
 * The page cannot know the installed version, so an older one gets no warning and its save is
 * held until the others finish.
 */
export function desktopLive(editor, live) {
  return !['gridcraft', 'wordcraft'].includes(editor) && live === true;
}

/** Opens the file in DriveCraft; with nothing happening after `wait` ms, offers the install. One at a time. */
export async function openInDesktop({ library, item, name, live }, { wait = 3000 } = {}) {
  if (busy) return;
  busy = true;
  try {
    if (live && !(await confirmDialog(LIVE_TEXT, 'Open in desktop'))) return;
    for (;;) {
      const link = desktopLink({ origin: location.origin, library, item, name });
      let blurred = false;
      const onBlur = () => { blurred = true; };
      window.addEventListener('blur', onBlur);
      document.addEventListener('visibilitychange', onBlur);
      try {
        tell('Opening on this PC…');
        location.href = link;
        await new Promise((done) => setTimeout(done, wait));
      } finally {
        window.removeEventListener('blur', onBlur);
        document.removeEventListener('visibilitychange', onBlur);
      }
      if (!shouldOfferInstall({ blurred, hidden: document.hidden === true })) return;
      const url = await installerUrl(); // read before the dialog shows
      const choice = await installDialog(url);
      if (choice !== 'again') return;
    }
  } finally {
    busy = false;
  }
}

/** The click handler of both entries: nothing that throws reaches the page. */
export async function openFromClick(target) {
  try {
    if (!canOpenInDesktop(target.library, target.item)) throw new Error('ids');
    await openInDesktop(target);
  } catch {
    tell(CANT_OPEN);
  }
}