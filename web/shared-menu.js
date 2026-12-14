// One menu for many buttons, such as "Move to" on every card: it is filled when it opens, and lies over
// the page at the button, outside the box that scrolls the buttons and would cut it off. What it does
// beyond that is menu.js: the keys, the closing, and the sheet on a phone.

import { h } from './common.js';
import { buttonKey, setupMenu } from './menu.js';
import { phoneShellNow } from './sheet.js';

// How far the menu stays from its button, and from the sides of the window, in pixels.
const GAP = 4;
const MARGIN = 8;

/**
 * Makes the menu `id` for the buttons in `root` that `selector` matches. `fill(button)` gives
 * `{ label, entries }`: what the menu is called and its entries as `{ content, run() }`, with `content`
 * a text or an element. The focus is on the button again when `run` is called.
 *
 * Returns `{ element, offer(button), settle() }`. `element` goes into the page once; `offer` tells
 * screen readers that a new button opens a menu; `settle` is called when the buttons were drawn again,
 * and closes the menu if its button is gone.
 */
export function createSharedMenu({ root, id, selector, fill }) {
  // menu.js needs a button of the menu's own. The real ones open it in its place.
  const own = h('button', { type: 'button', hidden: true });
  const list = h('ul', { class: 'menu shared-menu', id });
  const element = h('div', { class: 'shared-menu-place' }, own, list);
  const control = setupMenu(own, list);
  let opener = null;

  const isOpen = () => !list.hidden;

  // Measured while the menu is shown, and before an entry takes the focus, so that nothing scrolls to
  // where the menu was last.
  function place(button) {
    list.style.left = '';
    list.style.top = '';
    if (phoneShellNow()) return;
    list.hidden = false;
    const at = button.getBoundingClientRect();
    const from = element.getBoundingClientRect();
    const { offsetWidth: width, offsetHeight: height } = list;
    const left = Math.max(MARGIN, Math.min(at.left, globalThis.innerWidth - MARGIN - width));
    const fitsBelow = at.bottom + GAP + height <= globalThis.innerHeight;
    const top = fitsBelow || at.top - GAP - height < 0 ? at.bottom + GAP : at.top - GAP - height;
    list.style.left = `${left - from.left}px`;
    list.style.top = `${top - from.top}px`;
  }

  function open(button, where) {
    const { label, entries } = fill(button);
    list.setAttribute('aria-label', label);
    list.replaceChildren(...entries.map(({ content, run }) => {
      const entry = h('button', { type: 'button', role: 'menuitem' }, content);
      entry.addEventListener('click', run);
      return h('li', { role: 'none' }, entry);
    }));
    opener = button;
    place(button);
    control.open(where, button);
  }

  root.addEventListener('click', (event) => {
    const button = event.target.closest?.(selector);
    if (!button) return;
    const again = isOpen() && opener === button;
    if (isOpen()) control.close(again);
    if (!again) open(button, 'first');
  });
  root.addEventListener('keydown', (event) => {
    const button = event.target.closest?.(selector);
    const where = button && buttonKey(event.key);
    if (!where) return;
    event.preventDefault();
    if (isOpen()) control.close(false);
    open(button, where);
  });

  return {
    element,
    offer(button) {
      button.setAttribute('aria-haspopup', 'menu');
      button.setAttribute('aria-expanded', 'false');
      button.setAttribute('aria-controls', id);
    },
    settle() {
      if (isOpen() && (!opener.isConnected || opener.closest('[hidden]'))) control.close(false);
    },
  };
}
