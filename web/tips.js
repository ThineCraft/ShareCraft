// Keyboard tips: when a person reaches with the mouse, for the second time, for a control that has
// a keyboard shortcut (its aria-keyshortcuts), a toast says once which key does the same, such as
// "Tip: Ctrl+K does that too." Each shortcut is tipped once per browser, at most one tip per page.
// A player learns the hotkeys of a game the same way: when the game notices them clicking.

import { showToast } from './toast.js';

const KEY = 'sharecraft-key-tips';

/** How many mouse uses before the tip. */
export const TIP_AFTER = 2;

const WORDS = {
  Control: 'Ctrl',
  Meta: '⌘',
  Shift: 'Shift',
  Alt: 'Alt',
  ArrowLeft: '←',
  ArrowRight: '→',
  ArrowUp: '↑',
  ArrowDown: '↓',
  Delete: 'Delete',
  Escape: 'Esc',
};

/**
 * The words for the first shortcut of an aria-keyshortcuts value: "Control+K /" is "Ctrl+K",
 * "Meta+K" is "⌘K", "ArrowLeft" is "←". Null for nothing.
 */
export function keyWords(aria) {
  const first = String(aria ?? '').trim().split(/\s+/)[0];
  if (!first) return null;
  const parts = first.split('+').filter(Boolean);
  if (parts.length === 0) return null;
  const named = parts.map((part) => WORDS[part] ?? (part.length === 1 ? part.toUpperCase() : part));
  if (parts[0] === 'Meta') return named.join('');
  return named.join('+');
}

/** The sentence of a tip for `words` (the keys) and what the control is called. */
export function tipText(words, name) {
  const what = String(name ?? '').trim().replace(/\s+/g, ' ').slice(0, 40);
  return what ? `Tip: ${words} does that too (${what}).` : `Tip: ${words} does that too.`;
}

/**
 * The next state after a mouse use of `shortcut` in `state` (`{shortcut: uses | 'tipped'}`):
 * `{state, tip}`, where `tip` says whether to show the tip now.
 */
export function afterUse(state, shortcut) {
  const now = { ...(state && typeof state === 'object' ? state : {}) };
  if (now[shortcut] === 'tipped') return { state: now, tip: false };
  const uses = (Number.isInteger(now[shortcut]) ? now[shortcut] : 0) + 1;
  if (uses >= TIP_AFTER) {
    now[shortcut] = 'tipped';
    return { state: now, tip: true };
  }
  now[shortcut] = uses;
  return { state: now, tip: false };
}

// ---- on a page ----

let tippedHere = false;

function read() {
  try {
    return JSON.parse(globalThis.localStorage.getItem(KEY) ?? '{}');
  } catch {
    return {};
  }
}

if (typeof document !== 'undefined' && typeof globalThis.addEventListener === 'function') {
  globalThis.addEventListener(
    'click',
    (event) => {
      // A real mouse or touch press only (a key press that clicks has detail 0).
      if (event.detail === 0 || tippedHere) return;
      const control = event.target.closest?.('[aria-keyshortcuts]');
      const shortcut = control?.getAttribute('aria-keyshortcuts');
      const words = keyWords(shortcut);
      if (!words) return;
      const { state, tip } = afterUse(read(), shortcut);
      try {
        globalThis.localStorage.setItem(KEY, JSON.stringify(state));
      } catch {
        return;
      }
      if (!tip) return;
      tippedHere = true;
      const name = control.getAttribute('aria-label') || control.getAttribute('title') || control.textContent;
      // After the control has done its work, so the tip is not lost behind what it opened.
      setTimeout(() => showToast(tipText(words, name)), 600);
    },
    true,
  );
}
