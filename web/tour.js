// A short guided tour, the first time a person opens a kind of page: the page dims, a bright
// window glides from one control to the next, and a bubble beside it says in one sentence what
// that control is for (Next, Back, Skip; Escape skips; the arrow keys step). Steps whose control
// is not on the page, or not shown, are left out, so a viewer who cannot upload is not shown
// New. Each tour runs once per browser; "Show the tour again" in the palette runs it again.
//
// The window and the bubble are positioned through CSSOM (style.setProperty), which the page's
// Content-Security-Policy allows.

import { motionNow } from './flee.js';
import { addPaletteActions } from './palette.js';

const DONE_PREFIX = 'sharecraft-tour-';

/** The tours, by page. Each step names its control by selector and says what it is for. */
export const TOURS = Object.freeze({
  library: [
    { target: '#new-button', title: 'Add things', text: 'New makes folders and documents, and uploads files from your computer.' },
    { target: '#file-rows tr[data-id], #items [data-id]', title: 'Your files', text: 'Click a name to open it. Drop files anywhere on this page to upload them here.' },
    { target: '#file-rows tr[data-id] .menu-button.dots', title: 'One menu per file', text: 'Share, move, rename or delete a file from its own menu.' },
    { target: '#more-button', title: 'More', text: 'Library settings, the activity and the recycle bin are under More.' },
    { target: '.topbar .palette-button', title: 'Jump anywhere', text: 'Press Ctrl K and type a few letters to go to any site, library or file.' },
  ],
  site: [
    { target: '.library-card', title: 'Libraries', text: 'Each library holds files. Open one to see what is inside.' },
    { target: '[data-chrome]:not(.sk-band)', title: 'Navigation', text: 'The site’s own links. Its owners choose what goes here.' },
    { target: '#manage-button', title: 'Manage site', text: 'Owners change the look, the people and the settings here.' },
  ],
});

/** The tour a page has, from its path (null for none). */
export function tourFor(pathname) {
  if (pathname === '/library.html') return 'library';
  if (pathname === '/site.html') return 'site';
  return null;
}

/** "Step 2 of 5". */
export function stepText(index, count) {
  return `Step ${index + 1} of ${count}`;
}

/**
 * Where the bubble goes for a window at `box` in a viewport `view` (`{width, height}`), for a
 * bubble `bubble` (`{width, height}`) wide: below the window if it fits, else above, else
 * beside; never off the screen (12 px from the edges).
 */
export function bubbleSpot(box, bubble, view, gap = 12) {
  const clampX = (x) => Math.max(12, Math.min(view.width - bubble.width - 12, x));
  const clampY = (y) => Math.max(12, Math.min(view.height - bubble.height - 12, y));
  const left = clampX(box.left);
  if (box.top + box.height + gap + bubble.height <= view.height - 12) return { left, top: box.top + box.height + gap, side: 'below' };
  if (box.top - gap - bubble.height >= 12) return { left, top: box.top - gap - bubble.height, side: 'above' };
  if (box.left + box.width + gap + bubble.width <= view.width - 12) return { left: box.left + box.width + gap, top: clampY(box.top), side: 'right' };
  return { left: clampX(box.left - gap - bubble.width), top: clampY(box.top), side: 'left' };
}

// ---- on a page ----

function shownTarget(selector) {
  for (const element of document.querySelectorAll(selector)) {
    const box = element.getBoundingClientRect();
    if (box.width > 0 && box.height > 0 && !element.closest('[hidden]')) return element;
  }
  return null;
}

/** Whether the tour `name` has been seen in this browser. */
export function tourSeen(name) {
  try {
    return globalThis.localStorage.getItem(DONE_PREFIX + name) === '1';
  } catch {
    return true;
  }
}

function markSeen(name) {
  try {
    globalThis.localStorage.setItem(DONE_PREFIX + name, '1');
  } catch {
    // not kept: it shows again next time
  }
}

let running = null;

/** Runs the tour `name` now (if its page has at least two of its controls). */
export function runTour(name) {
  if (running || typeof document === 'undefined') return;
  const steps = (TOURS[name] ?? []).map((step) => ({ ...step, element: shownTarget(step.target) })).filter((step) => step.element);
  if (steps.length < 2) return;
  markSeen(name);
  const before = document.activeElement;
  const shade = document.createElement('div');
  shade.className = 'tour-window';
  shade.setAttribute('aria-hidden', 'true');
  const bubble = document.createElement('div');
  bubble.className = 'tour-bubble';
  bubble.setAttribute('role', 'dialog');
  bubble.setAttribute('aria-modal', 'false');
  bubble.setAttribute('aria-labelledby', 'tour-title');
  bubble.setAttribute('aria-describedby', 'tour-text');
  const count = document.createElement('p');
  count.className = 'tour-count';
  const title = document.createElement('h2');
  title.id = 'tour-title';
  title.tabIndex = -1;
  const text = document.createElement('p');
  text.id = 'tour-text';
  const buttons = document.createElement('div');
  buttons.className = 'tour-buttons';
  const skip = Object.assign(document.createElement('button'), { type: 'button', className: 'plain', textContent: 'Skip' });
  const back = Object.assign(document.createElement('button'), { type: 'button', className: 'plain', textContent: 'Back' });
  const next = Object.assign(document.createElement('button'), { type: 'button', textContent: 'Next' });
  buttons.append(skip, back, next);
  bubble.append(count, title, text, buttons);
  document.body.append(shade, bubble);
  if (motionNow() === 'off') shade.classList.add('still');

  let at = 0;
  const place = () => {
    const step = steps[at];
    step.element.scrollIntoView({ block: 'nearest', inline: 'nearest' });
    const box = step.element.getBoundingClientRect();
    const pad = 6;
    const window = { left: box.left - pad, top: box.top - pad, width: box.width + pad * 2, height: box.height + pad * 2 };
    for (const [name, value] of Object.entries(window)) shade.style.setProperty(name, `${Math.round(value)}px`);
    const spot = bubbleSpot(window, { width: bubble.offsetWidth || 320, height: bubble.offsetHeight || 160 }, { width: innerWidth, height: innerHeight });
    bubble.style.setProperty('left', `${Math.round(spot.left)}px`);
    bubble.style.setProperty('top', `${Math.round(spot.top)}px`);
    bubble.dataset.side = spot.side;
  };
  const show = () => {
    const step = steps[at];
    count.textContent = stepText(at, steps.length);
    title.textContent = step.title;
    text.textContent = step.text;
    back.hidden = at === 0;
    next.textContent = at === steps.length - 1 ? 'Done' : 'Next';
    place();
    title.focus({ preventScroll: true });
  };
  const end = () => {
    removeEventListener('resize', place);
    removeEventListener('keydown', keys, true);
    shade.remove();
    bubble.remove();
    running = null;
    if (before?.isConnected) before.focus?.({ preventScroll: true });
  };
  const step = (by) => {
    const to = at + by;
    if (to >= steps.length) return end();
    if (to < 0) return undefined;
    at = to;
    show();
    return undefined;
  };
  const keys = (event) => {
    if (event.key === 'Escape') {
      event.preventDefault();
      end();
    } else if (event.key === 'ArrowRight' && !event.target.closest?.('input,textarea')) {
      event.preventDefault();
      step(1);
    } else if (event.key === 'ArrowLeft' && !event.target.closest?.('input,textarea')) {
      event.preventDefault();
      step(-1);
    }
  };
  next.addEventListener('click', () => step(1));
  back.addEventListener('click', () => step(-1));
  skip.addEventListener('click', end);
  addEventListener('resize', place);
  addEventListener('keydown', keys, true);
  running = { end };
  show();
}

/** Starts the page's tour once, after the page has drawn, if it has not been seen. */
export function offerTour(name, delay = 1200) {
  if (!name || tourSeen(name) || typeof document === 'undefined') return;
  setTimeout(() => {
    if (!document.querySelector('dialog[open]')) runTour(name);
  }, delay);
}

/** The page's tour: offered once, and in the palette as "Show the tour of this page" for ever. */
export function setupTour(pathname = location.pathname) {
  const name = tourFor(pathname);
  if (!name) return;
  addPaletteActions(() => [{ key: 'tour', label: 'Show the tour of this page', keywords: 'help tour guide learn how', run: () => runTour(name) }]);
  offerTour(name);
}