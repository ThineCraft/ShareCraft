// Game-like changes of view ("flee"): what a person clicks stays put and lights up while the rest
// of the page scatters away from it, then the new view comes in, its cards and rows arriving one
// after another. A link to another page waits for the scatter (about a quarter of a second)
// before it is followed; a change inside the page (skeleton.js `softly`) scatters, swaps and
// brings the parts that stay back from where they went.
//
// How lively this is follows the Motion choice in the account menu (appearance.js keeps it on
// <html data-motion>): Lively scatters and arrives, Calm only fades, Off does neither. With no
// choice made it is Lively, or Off when the device asks for reduced motion.
//
// Everything is drawn with the Web Animations API (no style attributes, which the page's
// Content-Security-Policy refuses). Nothing waits on an animation for long: each step gives up
// after a short time, so a page whose drawing is paused (a background tab) still moves on.

/** What a page can be animated as: 'lively', 'calm' or 'off'. */
export const MOTIONS = Object.freeze(['lively', 'calm', 'off']);

/** How a pick is found: the card, row or tile a click landed in, else the link or button. */
export const PICKABLE = '.site-card,.library-card,.stat-tile,.result-row,tbody tr,li.card,a[href],button,[role=button],[role=menuitem]';

/** The things that arrive one after another when a view comes in. */
export const ARRIVING = '.site-card,.library-card,.stat-tile,.files tbody tr,.card-grid>*,.people-list>li,.activity-row,.photo-tile';

/** A pick is only taken for a change of view started this soon after the click (ms). */
export const PICK_FRESH = 1500;

/** The motion in force: a stored choice wins, else Lively unless the device asks for less. */
export function motionOf(stored, reduced) {
  if (MOTIONS.includes(stored)) return stored;
  return reduced ? 'off' : 'lively';
}

/**
 * The way one thing at `item` (a rectangle) flees from the pick at `pick`: straight away from
 * the pick's centre, `reach` pixels, and later the further it is (`delay` in ms, at most 120),
 * so the scatter ripples outwards. A thing centred on the pick drops straight down.
 */
export function fleeStep(pick, item, reach = 40) {
  const cx = (r) => r.left + r.width / 2;
  const cy = (r) => r.top + r.height / 2;
  const dx = cx(item) - cx(pick);
  const dy = cy(item) - cy(pick);
  const distance = Math.hypot(dx, dy);
  if (distance < 1) return { x: 0, y: Math.round(reach / 2), delay: 0 };
  return {
    x: Math.round((dx / distance) * reach),
    y: Math.round((dy / distance) * reach),
    delay: Math.min(120, Math.round(distance / 12)),
  };
}

/** The delay (ms) before the `index`-th arrival: 30 ms apart, never more than 300 ms in all. */
export function arriveDelay(index) {
  return Math.min(300, Math.max(0, index) * 30);
}

/**
 * Whether a click on `link` should scatter the page before it is followed: a plain left click on
 * a link to another page of this site (not an API call or a download, not a new tab, not a jump
 * within this page) that nothing else has taken. `here` is the page's own URL.
 */
export function leavesForPage(event, link, here) {
  if (!link || event.defaultPrevented || event.button !== 0) return false;
  if (event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return false;
  if (link.target || link.hasAttribute('download') || link.hasAttribute('data-no-flee')) return false;
  let url;
  try {
    url = new URL(link.href, here.href);
  } catch {
    return false;
  }
  if (url.origin !== here.origin || !/^https?:$/.test(url.protocol)) return false;
  if (url.pathname.startsWith('/api/')) return false;
  if (url.pathname === here.pathname && url.search === here.search) return false;
  return true;
}

/** How deep each page sits: the start page, a site, what is in a site, a file. */
export const PAGE_DEPTH = Object.freeze({
  '/': 0,
  '/index.html': 0,
  '/site.html': 1,
  '/library.html': 2,
  '/explorer.html': 2,
  '/bin.html': 2,
  '/access.html': 2,
  '/site-settings.html': 2,
  '/site-look.html': 2,
  '/library-settings.html': 3,
  '/file.html': 3,
  '/doc.html': 3,
});

/**
 * Which way a change of page goes, for the new page to come in from that side: 'deeper' (from
 * the right), 'up' (from the left) or 'across' (rising). A breadcrumb or the wordmark always
 * goes up; otherwise the pages' depths decide, and pages of no known depth go across.
 */
export function directionOf(fromPath, toPath, { up = false } = {}) {
  if (up) return 'up';
  const from = PAGE_DEPTH[fromPath];
  const to = PAGE_DEPTH[toPath];
  if (from === undefined || to === undefined || from === to) return 'across';
  return to > from ? 'deeper' : 'up';
}

const DIRECTION_KEY = 'sharecraft-direction';

// ---- on a page ----

const browser = typeof document !== 'undefined' && typeof window !== 'undefined';

/** The motion this page shows now (appearance.js sets <html data-motion>). */
export function motionNow() {
  if (!browser) return 'off';
  const set = document.documentElement.dataset.motion;
  if (MOTIONS.includes(set)) return set;
  return motionOf(null, globalThis.matchMedia?.('(prefers-reduced-motion: reduce)').matches);
}

let pick = null;
/** The last scatter, until it is brought back: `{picked, glow, moved}`. */
let scattered = null;
let pickedAt = 0;

/** The pick of the last click, while it is fresh and still on the page. */
export function freshPick() {
  if (!pick || !pick.isConnected || Date.now() - pickedAt > PICK_FRESH) return null;
  return pick;
}

const visible = (element) => {
  const box = element.getBoundingClientRect();
  if (box.width === 0 || box.height === 0) return false;
  return box.bottom > 0 && box.right > 0 && box.top < innerHeight && box.left < innerWidth;
};

const SKIP = new Set(['SCRIPT', 'STYLE', 'TEMPLATE', 'LINK', 'META']);

/**
 * The things that flee from `picked`: its siblings, its parent's siblings and so on up to the
 * body, those on screen only. Nothing that holds the pick moves, so the pick stays exactly where
 * it was clicked. Dialogs, menus and toasts are left alone.
 */
function fleeing(picked) {
  const found = [];
  for (let node = picked; node && node !== document.body && node.parentElement; node = node.parentElement) {
    for (const sibling of node.parentElement.children) {
      if (sibling === node || SKIP.has(sibling.tagName)) continue;
      if (sibling.matches('dialog,.toast,.toasts,.menu,[popover],.conn-banner')) continue;
      if (visible(sibling)) found.push(sibling);
      if (found.length >= 150) return found;
    }
  }
  return found;
}

/** Waits for `animations` to finish, or `most` ms, whichever comes first. */
function settled(animations, most) {
  return Promise.race([
    Promise.allSettled(animations.map((animation) => animation.finished)),
    new Promise((resolve) => setTimeout(resolve, most)),
  ]);
}

const EASE_AWAY = 'cubic-bezier(.55,0,.8,.2)';
const EASE_BACK = 'cubic-bezier(.2,.8,.3,1)';

/**
 * Scatters the page from `picked` (or the fresh pick) and lights the pick up. Answers, once the
 * scatter is done, `bringBack()`, which brings whatever is still on the page back from where it
 * went (for a change inside the page; a page left behind needs nothing).
 */
export async function leave(picked = freshPick()) {
  const motion = motionNow();
  if (!browser || !picked || motion === 'off' || typeof Element.prototype.animate !== 'function') return () => {};
  const from = picked.getBoundingClientRect();
  const lively = motion === 'lively';
  const moved = fleeing(picked).map((element) => {
    const step = lively ? fleeStep(from, element.getBoundingClientRect()) : { x: 0, y: 0, delay: 0 };
    const keyframes = lively
      ? [{ opacity: 1, transform: 'none' }, { opacity: 0, transform: `translate(${step.x}px, ${step.y}px) scale(.96)` }]
      : [{ opacity: 1 }, { opacity: 0 }];
    const animation = element.animate(keyframes, { duration: lively ? 220 : 140, delay: step.delay, easing: EASE_AWAY, fill: 'forwards' });
    return { element, step, animation };
  });
  picked.classList.add('picked');
  const glow = lively ? picked.animate([{ transform: 'none' }, { transform: 'scale(1.03)' }, { transform: 'scale(1.015)' }], { duration: 260, easing: EASE_BACK, fill: 'forwards' }) : null;
  scattered = { picked, glow, moved };
  await settled(moved.map((m) => m.animation), lively ? 380 : 220);
  return () => {
    scattered = null;
    picked.classList.remove('picked');
    glow?.cancel();
    const back = moved.filter((m) => m.element.isConnected);
    for (const m of moved) m.animation.cancel();
    back.forEach((m, index) => {
      if (!visible(m.element)) return;
      const keyframes = lively
        ? [{ opacity: 0, transform: `translate(${m.step.x}px, ${m.step.y}px) scale(.96)` }, { opacity: 1, transform: 'none' }]
        : [{ opacity: 0 }, { opacity: 1 }];
      m.element.animate(keyframes, { duration: lively ? 280 : 160, delay: lively ? arriveDelay(index) / 3 : 0, easing: EASE_BACK, fill: 'backwards' });
    });
  };
}

/** Brings `elements` in one after another (the new options arriving). */
export function arrive(elements) {
  const motion = motionNow();
  if (!browser || motion === 'off' || typeof Element.prototype.animate !== 'function') return;
  const lively = motion === 'lively';
  let index = 0;
  for (const element of elements) {
    if (element.closest('.sk-item,[aria-busy=true]') || !visible(element)) continue;
    const keyframes = lively
      ? [{ opacity: 0, transform: 'translateY(10px) scale(.98)' }, { opacity: 1, transform: 'none' }]
      : [{ opacity: 0 }, { opacity: 1 }];
    element.animate(keyframes, { duration: lively ? 300 : 160, delay: lively ? arriveDelay(index) : 0, easing: EASE_BACK, fill: 'backwards' });
    index += 1;
    if (index >= 24) break;
  }
}

/**
 * The path a flying thing takes from rom to 	o (rectangles): how far its centre moves and
 * how much it shrinks to end the size of the target, at most a fifth and at least a twentieth.
 */
export function flightPath(from, to) {
  const x = to.left + to.width / 2 - (from.left + from.width / 2);
  const y = to.top + to.height / 2 - (from.top + from.height / 2);
  const scale = Math.min(0.2, Math.max(0.05, to.width / Math.max(1, from.width)));
  return { x: Math.round(x), y: Math.round(y), scale: Math.round(scale * 100) / 100 };
}

/**
 * Sends a copy of each of elements (the first eight) flying into 	arget, which gives a
 * little bounce as they land: a deleted file into the recycle bin, a restored one back to its
 * library. The copies are plain boxes with the element's name; the elements themselves do not
 * move. Answers when the flight is over (at most about 0.8 s).
 */
export async function flyTo(elements, target, nameOf = (element) => element.querySelector('a')?.textContent ?? element.textContent) {
  if (!browser || !target || motionNow() !== 'lively' || typeof Element.prototype.animate !== 'function') return;
  const to = target.getBoundingClientRect();
  if (to.width === 0) return;
  const flights = [...elements].filter(Boolean).slice(0, 8).map((element, index) => {
    const from = element.getBoundingClientRect();
    const ghost = document.createElement('div');
    ghost.className = 'fly-ghost';
    ghost.setAttribute('aria-hidden', 'true');
    ghost.textContent = (nameOf(element) ?? '').trim().slice(0, 60);
    ghost.style.setProperty('left', `${from.left}px`);
    ghost.style.setProperty('top', `${from.top}px`);
    ghost.style.setProperty('width', `${from.width}px`);
    ghost.style.setProperty('height', `${from.height}px`);
    document.body.append(ghost);
    const path = flightPath(from, to);
    const animation = ghost.animate(
      [
        { transform: 'none', opacity: 1 },
        { transform: `translate(${Math.round(path.x * 0.3)}px, ${Math.round(path.y * 0.3) - 40}px) scale(.6)`, opacity: 0.9, offset: 0.45 },
        { transform: `translate(${path.x}px, ${path.y}px) scale(${path.scale})`, opacity: 0.2 },
      ],
      { duration: 560, delay: index * 50, easing: 'cubic-bezier(.45,0,.55,1)', fill: 'forwards' },
    );
    return animation.finished.catch(() => {}).finally(() => ghost.remove());
  });
  await Promise.race([Promise.all(flights), new Promise((resolve) => setTimeout(resolve, 1200))]);
  document.querySelectorAll('.fly-ghost').forEach((ghost) => ghost.remove());
  target.animate([{ transform: 'none' }, { transform: 'scale(1.18)' }, { transform: 'scale(.95)' }, { transform: 'none' }], { duration: 420, easing: 'ease-out' });
}

// For a short while after a view comes in, cards and rows the page draws arrive one by one.
let watchUntil = 0;
let queued = [];
let frame = 0;

/** Watches the page for arriving cards and rows for the next `ms` milliseconds. */
export function watchArrivals(ms = 2500) {
  watchUntil = Date.now() + ms;
}

function noticeAdded(records) {
  if (Date.now() > watchUntil) return;
  for (const record of records) {
    for (const node of record.addedNodes) {
      if (node.nodeType !== 1) continue;
      if (node.matches(ARRIVING)) queued.push(node);
      else if (node.querySelectorAll) queued.push(...node.querySelectorAll(ARRIVING));
    }
  }
  if (queued.length && !frame) {
    frame = requestAnimationFrame(() => {
      frame = 0;
      const batch = queued;
      queued = [];
      arrive(batch);
    });
  }
}

let leaving = false;

function install() {
  // The pick: where a click lands, taken before anything else handles it.
  addEventListener(
    'pointerdown',
    (event) => {
      if (event.button !== 0) return;
      const found = event.target.closest?.(PICKABLE);
      if (!found || found.closest('dialog,.menu,[popover]')) return;
      pick = found;
      pickedAt = Date.now();
    },
    true,
  );
  addEventListener(
    'keydown',
    (event) => {
      if (event.key !== 'Enter' && event.key !== ' ') return;
      const found = document.activeElement?.closest?.(PICKABLE);
      if (!found) return;
      pick = found;
      pickedAt = Date.now();
    },
    true,
  );
  // A link to another page: scatter first, then go. Listening on the window, after the page's own
  // handlers on the document, so a link the page handles itself is left to it.
  addEventListener('click', (event) => {
    const link = event.target.closest?.('a[href]');
    if (leaving || motionNow() === 'off' || !leavesForPage(event, link, location)) return;
    if (link.closest('dialog,.menu,[popover]')) return;
    event.preventDefault();
    leaving = true;
    const target = link.href;
    const picked = link.closest('.site-card,.library-card,.stat-tile,tbody tr,li.card') ?? link;
    try {
      const up = Boolean(link.closest('.crumbs,.wordmark,[rel=up]'));
      sessionStorage.setItem(DIRECTION_KEY, directionOf(location.pathname, new URL(target).pathname, { up }));
    } catch {
      // no direction: the new page rises in
    }
    const go = () => location.assign(target);
    leave(picked).then(go, go);
    // The page stays (the navigation was refused, or answered with a download): bring it back.
    setTimeout(restoreAll, 6000);
  });
  // Back to a page kept in the browser's memory: it shows as it was before it scattered.
  addEventListener('pageshow', (event) => {
    if (event.persisted) restoreAll();
    watchArrivals();
  });
  // Motion Off also drops the crossfade between pages.
  addEventListener('pageswap', (event) => {
    if (motionNow() === 'off') event.viewTransition?.skipTransition();
  });
  addEventListener('pagereveal', (event) => {
    if (motionNow() === 'off') event.viewTransition?.skipTransition();
  });
  new MutationObserver(noticeAdded).observe(document.documentElement, { childList: true, subtree: true });
  watchArrivals();
}

function restoreAll() {
  leaving = false;
  if (!scattered) return;
  const { picked, glow, moved } = scattered;
  scattered = null;
  picked.classList.remove('picked');
  glow?.cancel();
  for (const m of moved) m.animation.cancel();
}

if (browser && typeof MutationObserver !== 'undefined' && !globalThis.__sharecraftFlee) {
  globalThis.__sharecraftFlee = true;
  install();
}
