// A gliding highlight on the card grids (sites on the start page, libraries on a site page): one
// soft ring that slides from card to card as the pointer moves or focus tabs along, like the
// cursor of a game menu, instead of each card lighting up on its own. It sits over the grid and
// never takes a click; it is only a picture (aria-hidden). Lively motion only.

import { motionNow } from './flee.js';

/** The grids that have the glide, and the cards in them. */
export const GLIDE_GRIDS = '.site-cards,.library-cards';
export const GLIDE_CARDS = '.site-card,.library-card';

/**
 * Where the ring goes for a card at `card` (a viewport rectangle) on a page scrolled by
 * `scroll` (`{x, y}`): in page coordinates, `pad` pixels around the card.
 */
export function ringBox(card, scroll = { x: 0, y: 0 }, pad = 4) {
  return {
    left: Math.round(card.left + scroll.x - pad),
    top: Math.round(card.top + scroll.y - pad),
    width: Math.round(card.width + pad * 2),
    height: Math.round(card.height + pad * 2),
  };
}

/**
 * How far a card tilts towards the pointer at (`x`, `y`) over it (a viewport rectangle `card`):
 * `{x, y}` in degrees, at most `most` either way. The card leans its near edge down, like a
 * playing card pressed with a finger.
 */
export function tiltFor(x, y, card, most = 4) {
  if (!card.width || !card.height) return { x: 0, y: 0 };
  const across = Math.max(-1, Math.min(1, ((x - card.left) / card.width) * 2 - 1));
  const down = Math.max(-1, Math.min(1, ((y - card.top) / card.height) * 2 - 1));
  const round = (value) => Math.round(value * 10) / 10 || 0;
  return { x: round(-down * most), y: round(across * most) };
}

// ---- on a page ----

const rings = new WeakMap();

// The ring lives on the page, not in the grid, so that the grid's own items stay as they are.
function ringOf(grid) {
  let ring = rings.get(grid);
  if (!ring || !ring.isConnected) {
    ring = document.createElement('div');
    ring.className = 'glide-ring';
    ring.setAttribute('aria-hidden', 'true');
    document.body.append(ring);
    rings.set(grid, ring);
  }
  return ring;
}

function moveTo(card) {
  const grid = card.closest(GLIDE_GRIDS);
  if (!grid || card.closest('.sk-item')) return;
  const ring = ringOf(grid);
  const box = ringBox(card.getBoundingClientRect(), { x: scrollX, y: scrollY });
  const arriving = !ring.classList.contains('shown');
  if (arriving) ring.classList.add('placing');
  for (const [name, value] of Object.entries(box)) ring.style.setProperty(name, `${value}px`);
  if (arriving) {
    // The first card is reached at once; after that the ring glides.
    void ring.offsetWidth;
    ring.classList.remove('placing');
  }
  ring.classList.add('shown');
}

function leave(grid) {
  rings.get(grid)?.classList.remove('shown');
}

if (typeof document !== 'undefined' && typeof globalThis.addEventListener === 'function') {
  document.addEventListener('pointerover', (event) => {
    if (motionNow() !== 'lively' || event.pointerType === 'touch') return;
    const card = event.target.closest?.(GLIDE_CARDS);
    if (card) moveTo(card);
  });
  // The card under the pointer leans towards it (one update per frame).
  let tilting = null;
  let queuedMove = null;
  document.addEventListener('pointermove', (event) => {
    if (motionNow() !== 'lively' || event.pointerType !== 'mouse') return;
    queuedMove = event;
    if (tilting) return;
    tilting = requestAnimationFrame(() => {
      tilting = null;
      const move = queuedMove;
      const card = move?.target.closest?.(GLIDE_CARDS);
      if (!card || card.closest('.sk-item')) return;
      const tilt = tiltFor(move.clientX, move.clientY, card.getBoundingClientRect());
      card.style.setProperty('--tilt-x', `${tilt.x}deg`);
      card.style.setProperty('--tilt-y', `${tilt.y}deg`);
    });
  });
  document.addEventListener('pointerout', (event) => {
    const card = event.target.closest?.(GLIDE_CARDS);
    if (card && !card.contains(event.relatedTarget)) {
      card.style.removeProperty('--tilt-x');
      card.style.removeProperty('--tilt-y');
    }
  });
  document.addEventListener('pointerout', (event) => {
    const grid = event.target.closest?.(GLIDE_GRIDS);
    if (grid && !grid.contains(event.relatedTarget)) leave(grid);
  });
  document.addEventListener('focusin', (event) => {
    if (motionNow() !== 'lively') return;
    const card = event.target.closest?.(GLIDE_CARDS);
    if (card) moveTo(card);
  });
  document.addEventListener('focusout', (event) => {
    const grid = event.target.closest?.(GLIDE_GRIDS);
    if (grid && !grid.contains(event.relatedTarget)) leave(grid);
  });
}
