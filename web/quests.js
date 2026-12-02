// Skills: eight small things a newcomer learns by doing them once (open a library, open a file,
// upload, make a link, jump with Ctrl K, look at the shortcuts, make it yours, visit a bin). Each
// is ticked off the moment it is done, anywhere in ShareCraft, with a short celebration; the
// start page shows the list with its progress ring until the person has them all or puts it
// away, and the account menu says how far they are. Kept per browser (localStorage), like the
// appearance: nothing is sent to the server.

import { showToast } from './toast.js';
import { motionNow } from './flee.js';

const KEY = 'sharecraft-skills';
const HIDDEN_KEY = 'sharecraft-skills-hidden';

/** The skills, in the order the start page lists them. `href` is where to try one, if anywhere. */
export const SKILLS = Object.freeze([
  { key: 'library', title: 'Open a library', hint: 'Libraries hold a site’s files. Open one from a site.' },
  { key: 'file', title: 'Open a file', hint: 'Click any file to read it in ShareCraft.' },
  { key: 'upload', title: 'Upload a file', hint: 'Drop files anywhere on a library page.' },
  { key: 'link', title: 'Make a sharing link', hint: 'Share, then Make a link, on any file or folder you manage.' },
  { key: 'palette', title: 'Jump anywhere with Ctrl K', hint: 'Press Ctrl K (⌘K on a Mac) and type a few letters.' },
  { key: 'keys', title: 'Look at the keyboard shortcuts', hint: 'Press ? on any page.' },
  { key: 'look', title: 'Make it yours', hint: 'Pick Light, Dark or a Motion in your account menu.' },
  { key: 'bin', title: 'Visit a recycle bin', hint: 'Deleted things wait there; each site has one.' },
]);

/** The skill a page teaches by being opened, from its path (null for none). */
export function skillForPage(pathname) {
  if (pathname === '/library.html') return 'library';
  if (pathname === '/file.html' || pathname === '/doc.html') return 'file';
  if (pathname === '/bin.html') return 'bin';
  return null;
}

/** The learned skills of `stored` (`{key: when}`), known keys only. */
export function learned(stored) {
  if (!stored || typeof stored !== 'object') return {};
  const out = {};
  for (const { key } of SKILLS) if (Number.isFinite(stored[key])) out[key] = stored[key];
  return out;
}

/** How far a person is: `{done, total, percent, all}`. */
export function progress(stored) {
  const done = Object.keys(learned(stored)).length;
  const total = SKILLS.length;
  return { done, total, percent: Math.round((done / total) * 100), all: done === total };
}

/** The words of the celebration for learning `key` with `stored` as it is now (after). */
export function celebrationText(key, stored) {
  const skill = SKILLS.find((s) => s.key === key);
  const { done, total, all } = progress(stored);
  if (all) return `Skill learned: ${skill.title}. That is all ${total}. You know your way around ShareCraft.`;
  return `Skill learned: ${skill.title}. ${done} of ${total}.`;
}

// ---- on a page ----

function read() {
  try {
    return learned(JSON.parse(globalThis.localStorage.getItem(KEY) ?? '{}'));
  } catch {
    return {};
  }
}

/** The skills learned in this browser. */
export function skillsNow() {
  return read();
}

/** Whether the start page's list has been put away. */
export function skillsHidden() {
  try {
    return globalThis.localStorage.getItem(HIDDEN_KEY) === '1';
  } catch {
    return false;
  }
}

/** Puts the start page's list away (or brings it back). */
export function hideSkills(hidden = true) {
  try {
    if (hidden) globalThis.localStorage.setItem(HIDDEN_KEY, '1');
    else globalThis.localStorage.removeItem(HIDDEN_KEY);
  } catch {
    // not kept
  }
}

/**
 * Ticks `key` off, once: keeps it, celebrates (a toast and, with lively motion, a burst of
 * sparks), and tells the page (`sharecraft-skill` event). Answers whether it was new.
 */
export function learn(key) {
  if (!SKILLS.some((s) => s.key === key) || typeof globalThis.localStorage === 'undefined') return false;
  const stored = read();
  if (stored[key]) return false;
  stored[key] = Date.now();
  try {
    globalThis.localStorage.setItem(KEY, JSON.stringify(stored));
  } catch {
    return false;
  }
  showToast(celebrationText(key, stored), { kind: 'ok' });
  sparks();
  globalThis.dispatchEvent?.(new CustomEvent('sharecraft-skill', { detail: { key, progress: progress(stored) } }));
  return true;
}

/**
 * A small burst of sparks, for lively motion only: from the middle of `anchor` if given, else
 * where the toasts come in.
 */
export function sparks(anchor = null) {
  if (typeof document === 'undefined' || motionNow() !== 'lively' || typeof Element.prototype.animate !== 'function') return;
  const burst = document.createElement('div');
  burst.className = 'sparks';
  burst.setAttribute('aria-hidden', 'true');
  const box = anchor?.getBoundingClientRect?.();
  if (box && box.width > 0) {
    burst.style.setProperty('left', `${Math.round(box.left + box.width / 2)}px`);
    burst.style.setProperty('top', `${Math.round(box.top + box.height / 2)}px`);
    burst.style.setProperty('bottom', 'auto');
  }
  document.body.append(burst);
  const count = 14;
  const done = [];
  for (let i = 0; i < count; i += 1) {
    const spark = document.createElement('i');
    burst.append(spark);
    const angle = (Math.PI * 2 * i) / count - Math.PI / 2;
    const reach = 40 + (i % 3) * 18;
    done.push(
      spark.animate(
        [
          { transform: 'translate(0, 0) scale(1)', opacity: 1 },
          { transform: `translate(${Math.round(Math.cos(angle) * reach)}px, ${Math.round(Math.sin(angle) * reach)}px) scale(.3)`, opacity: 0 },
        ],
        { duration: 650 + (i % 4) * 60, easing: 'cubic-bezier(.2,.8,.3,1)', fill: 'forwards' },
      ).finished,
    );
  }
  Promise.race([Promise.allSettled(done), new Promise((resolve) => setTimeout(resolve, 1500))]).then(() => burst.remove());
}

if (typeof document !== 'undefined' && typeof location !== 'undefined') {
  const skill = skillForPage(location.pathname);
  // Modules that import nothing (shortcuts.js) say a skill was learned with an event.
  globalThis.addEventListener?.('sharecraft-learn', (event) => learn(event.detail));
  // After the page has drawn, so the celebration does not fight the page coming in.
  if (skill) setTimeout(() => learn(skill), 900);
}
