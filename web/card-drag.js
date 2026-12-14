// Dragging a card to another lane. A mouse or pen takes the card by moving a little with the button
// down; a finger by resting on it first, so that it still scrolls the page and the lanes. What is moved
// is a picture of the card. The card itself stays where it is until it is let go over another lane.

import { LONG_PRESS_MS, LONG_PRESS_SLOP } from './sheet.js';

// How far a mouse moves before a press becomes a drag, in pixels.
const MOUSE_SLOP = 5;
// How near an edge the pointer scrolls the lanes and the page, and the most it scrolls in one frame.
const EDGE = 56;
const FASTEST = 16;

/** How far to scroll in one frame with the pointer at `at`, in a box from `start` to `end`. */
export function edgeScroll(at, start, end) {
  const edge = Math.min(EDGE, (end - start) / 3);
  const beyond = Math.min(0, at - start - edge) || Math.max(0, at - end + edge);
  return beyond ? Math.sign(beyond) * Math.ceil(FASTEST * Math.min(1, Math.abs(beyond) / edge)) : 0;
}

/**
 * Lets a person drag the elements in `container` that `card` selects onto those that `lane` selects.
 * `allowed()` says whether they may now, and buttons that match `except` start no drag. Once a card is
 * let go over a lane it is not in, `onDrop(card, lane)` is called with both elements. The cards and lanes
 * may be drawn again at any time, also during a drag, as long as what stays keeps its element.
 */
export function cardDrag(container, { card, lane, except, allowed, onDrop }) {
  // The press that may become a drag, or is one: `{ card, pointer, touch, x, y, startX, startY, timer,
  // ghost, frame, over }`. `ghost` is the picture, and `over` the lane it is above.
  let press = null;
  // Whether the click that ends a drag is still to come.
  let swallow = false;

  function laneBelow({ x, y }) {
    const found = document.elementFromPoint(x, y)?.closest(lane);
    return found && container.contains(found) ? found : null;
  }

  function follow() {
    press.ghost.style.transform = `translate(${press.x - press.startX}px,${press.y - press.startY}px)`;
    const over = laneBelow(press);
    const target = over === press.card.closest(lane) ? null : over;
    if (target === press.over) return;
    press.over?.classList.remove('drop-target');
    target?.classList.add('drop-target');
    press.over = target;
  }

  function step() {
    // Its item may be gone, or out of the lanes' mode.
    if (!press.card.isConnected || !allowed()) {
      stop();
      return;
    }
    const box = container.getBoundingClientRect();
    const across = edgeScroll(press.x, box.left, box.right);
    const down = edgeScroll(press.y, 0, globalThis.innerHeight);
    if (across) container.scrollLeft += across;
    if (down) globalThis.scrollBy?.(0, down);
    follow();
    press.frame = requestAnimationFrame(step);
  }

  function begin() {
    const box = press.card.getBoundingClientRect();
    const ghost = press.card.cloneNode(true);
    ghost.classList.add('card-ghost');
    ghost.setAttribute('aria-hidden', 'true');
    ghost.inert = true;
    ghost.style.left = `${box.left}px`;
    ghost.style.top = `${box.top}px`;
    ghost.style.width = `${box.width}px`;
    document.body.append(ghost);
    press.ghost = ghost;
    press.card.classList.add('dragging');
    press.card.setPointerCapture?.(press.pointer);
    document.addEventListener('keydown', escape, true);
    press.frame = requestAnimationFrame(step);
    follow();
  }

  // Ends the press, and takes away all that a drag did.
  function stop() {
    const ended = press;
    press = null;
    clearTimeout(ended.timer);
    for (const [type, listener] of LISTENERS) document.removeEventListener(type, listener);
    if (!ended.ghost) return ended;
    swallow = true;
    cancelAnimationFrame(ended.frame);
    document.removeEventListener('keydown', escape, true);
    ended.ghost.remove();
    ended.card.classList.remove('dragging');
    ended.over?.classList.remove('drop-target');
    return ended;
  }

  // Heard before the rest of the page, so that Escape ends the drag and nothing else.
  function escape(event) {
    if (event.key !== 'Escape') return;
    event.preventDefault();
    event.stopPropagation();
    stop();
  }

  function moved(event) {
    if (event.pointerId !== press.pointer) return;
    press.x = event.clientX;
    press.y = event.clientY;
    if (press.ghost) {
      if (press.card.isConnected) follow();
      else stop();
      return;
    }
    const far = Math.hypot(press.x - press.startX, press.y - press.startY);
    if (press.touch) {
      if (far > LONG_PRESS_SLOP) stop();
    } else if (far > MOUSE_SLOP) {
      begin();
    }
  }

  function released(event) {
    if (event.pointerId !== press.pointer) return;
    const { ghost, card: dropped, over } = stop();
    if (ghost && over && dropped.isConnected && over.isConnected && allowed()) onDrop(dropped, over);
  }

  function lost(event) {
    if (event.pointerId !== press.pointer) return;
    // A finger's press starts on what it touches, which loses the pointer when the card takes it.
    if (event.type === 'lostpointercapture' && event.target !== press.card && event.target !== document) return;
    stop();
  }

  const LISTENERS = [['pointermove', moved], ['pointerup', released], ['pointercancel', lost], ['lostpointercapture', lost]];

  container.addEventListener('pointerdown', (event) => {
    swallow = false;
    const pressed = event.target.closest(card);
    if (press || !pressed || event.button !== 0 || !allowed() || event.target.closest(except)) return;
    press = {
      card: pressed,
      pointer: event.pointerId,
      touch: event.pointerType === 'touch',
      x: event.clientX,
      y: event.clientY,
      startX: event.clientX,
      startY: event.clientY,
      over: null,
    };
    if (press.touch) press.timer = setTimeout(begin, LONG_PRESS_MS);
    for (const [type, listener] of LISTENERS) document.addEventListener(type, listener);
  });

  // The browser scrolls for a finger unless the page says no to its first move. `pointermove` can't.
  container.addEventListener('touchmove', (event) => {
    if (press?.ghost) event.preventDefault();
  }, { passive: false });
  container.addEventListener('contextmenu', (event) => {
    if (press?.touch) event.preventDefault();
  });
  // The click that ends a drag opens nothing. A key's click has no `detail`.
  container.addEventListener('click', (event) => {
    if (!swallow || event.detail === 0) return;
    swallow = false;
    event.preventDefault();
    event.stopPropagation();
  }, true);
}
