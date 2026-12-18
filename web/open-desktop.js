// "Open in desktop": hands a drivecraft:open link to the browser so DriveCraft opens the file,
// and offers the desktop apps when nothing answers.
import { api, confirmDialog, h } from './common.js';
import { showToast } from './toast.js';

export const LINK_LIMIT = 2048;
const ID = /^[A-Za-z0-9_-]{1,100}$/;
const LIVE_TEXT = 'Others are editing this in the browser. Changes you make on the desktop will wait until they finish.';

/** The link DriveCraft's parser accepts. The name is shortened (never the ids) to fit LINK_LIMIT. */
export function desktopLink({ origin, library, item, name }) {
  if (!ID.test(String(library)) || !ID.test(String(item))) throw new Error('not a library or item id');
  const server = new URL(origin).origin;
  const build = (shown) =>
    `drivecraft:open?server=${encodeURIComponent(server)}&library=${encodeURIComponent(library)}&item=${encodeURIComponent(item)}&name=${encodeURIComponent(shown)}`;
  let shown = String(name ?? '');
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

let availability = null;

/** Whether this window offers Open in desktop: a wide, fine-pointer window and the server has it on. */
export function desktopAvailable() {
  const match = (query) => globalThis.matchMedia?.(query).matches === true;
  if (match('(max-width: 760px)') || match('(pointer: coarse)')) return Promise.resolve(false);
  availability ??= api('GET', '/desktop').then((answer) => (answer.ok && answer.data?.enabled === true ? answer.data : null));
  return availability.then((data) => data !== null);
}

async function installerUrl() {
  await desktopAvailable();
  const data = await availability;
  return typeof data?.installer_url === 'string' ? data.installer_url : '';
}

// The install offer: Install, try again, or Cancel. Resolves 'install', 'again' or 'cancel'.
function installDialog() {
  return new Promise((resolve) => {
    const dialog = h('dialog', { 'aria-label': 'Open in desktop' });
    const install = h('button', { type: 'button' }, 'Install the desktop apps');
    const again = h('button', { type: 'button', class: 'plain' }, 'I have them, try again');
    const cancel = h('button', { type: 'button', class: 'plain' }, 'Cancel');
    dialog.append(h('p', {}, 'The ThineCraft desktop apps are not on this PC.'), h('div', { class: 'row end' }, cancel, again, install));
    let answered = false;
    const answer = (value) => {
      if (answered) return;
      answered = true;
      if (dialog.open) dialog.close();
      dialog.remove();
      resolve(value);
    };
    install.addEventListener('click', () => answer('install'));
    again.addEventListener('click', () => answer('again'));
    cancel.addEventListener('click', () => answer('cancel'));
    dialog.addEventListener('close', () => answer('cancel'));
    document.body.append(dialog);
    dialog.showModal();
    install.focus();
  });
}

/** Opens the file in DriveCraft; with nothing happening after `wait` ms, offers the install. */
export async function openInDesktop({ library, item, name, live }, { wait = 3000 } = {}) {
  if (live && !(await confirmDialog(LIVE_TEXT, 'Open in desktop'))) return;
  for (;;) {
    const link = desktopLink({ origin: location.origin, library, item, name });
    let blurred = false;
    const onBlur = () => { blurred = true; };
    window.addEventListener('blur', onBlur);
    document.addEventListener('visibilitychange', onBlur);
    showToast('Opening on this PC…');
    location.href = link;
    await new Promise((done) => setTimeout(done, wait));
    window.removeEventListener('blur', onBlur);
    document.removeEventListener('visibilitychange', onBlur);
    if (!shouldOfferInstall({ blurred, hidden: document.hidden === true })) return;
    const choice = await installDialog();
    if (choice === 'install') {
      const url = await installerUrl();
      if (url) window.open(url, '_blank', 'noopener');
      return;
    }
    if (choice !== 'again') return;
  }
}
