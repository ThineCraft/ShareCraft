// The frame of the list page's dialogs: a box in the middle of the page, or on a phone a sheet at the
// bottom that can be pulled down to close.

import { h } from './common.js';
import { dragToClose, phoneShellNow } from './sheet.js';

/** A dialog titled `title` that holds `contents`. `openDialog` shows it. */
export function dialogShell(title, ...contents) {
  return h('dialog', { class: 'list-view-dialog', 'aria-label': title },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'sheet-head' }, h('h2', {}, title)),
    ...contents);
}

/**
 * Shows `dialog` over the page and takes it away once it is closed. Then `cancelWork()` stops what
 * the dialog still waits for, and `afterClose()` goes on. `opener` is the button that opened it.
 */
export function openDialog(dialog, opener, cancelWork = null, afterClose = null) {
  document.body.append(dialog);
  const phone = phoneShellNow();
  dialog.classList.toggle('shell-sheet', phone);
  dialog.showModal();
  const stopDrag = phone ? dragToClose(dialog, () => dialog.close(), { handle: dialog.querySelector('.sheet-handle') }) : null;
  dialog.addEventListener('close', () => {
    cancelWork?.();
    stopDrag?.();
    dialog.remove();
    afterClose?.();
  }, { once: true });
  opener?.setAttribute('aria-expanded', 'true');
  dialog.addEventListener('close', () => opener?.setAttribute('aria-expanded', 'false'), { once: true });
}
