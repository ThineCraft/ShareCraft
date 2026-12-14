// Putting the items of a list in another order: by dragging an item's handle with a mouse, a pen or a
// finger, or with the arrow keys, Home and End while the handle has the focus. What the items are,
// and what a new order means, is up to the caller.

// How near an edge of the scrolling box the pointer makes it scroll, and the most it scrolls in one
// frame, in pixels.
const EDGE = 48;
const FASTEST = 14;
const SETTLE_MS = 140;
// What tells that the pointer is no longer the drag's.
const LOST = ['pointercancel', 'lostpointercapture'];

const KEYS = {
  ArrowUp: (at) => Math.max(0, at - 1),
  ArrowDown: (at, last) => Math.min(last, at + 1),
  Home: () => 0,
  End: (at, last) => last,
};

/**
 * Where the item at `from` lands with the pointer at `y`. `boxes` holds the `top` and `bottom` of every
 * item as they lie without the drag. An item moves past another once the pointer is on that one.
 */
export function targetIndex(boxes, y, from) {
  return boxes.filter((box, index) => (index < from ? y > box.bottom : index > from && y > box.top)).length;
}

// The box that scrolls `element`: itself, one around it, or the page.
function scrollerOf(element) {
  for (let at = element; at; at = at.parentElement) {
    if (at.scrollHeight > at.clientHeight && ['auto', 'scroll'].includes(getComputedStyle(at).overflowY)) return at;
  }
  return document.scrollingElement ?? null;
}

const still = () => document.documentElement?.dataset.motion === 'off'
  || Boolean(globalThis.matchMedia?.('(prefers-reduced-motion: reduce)').matches);

/**
 * Lets a person put the children of `container` that match the selector `item` in another order.
 * Within each, `handle` selects the button that is dragged. Its `aria-label` is the item's name, and
 * its style needs `touch-action: none`.
 *
 * `onMove(from, to)` is called once for a finished move, with positions counted from 0, and draws the
 * new order before it returns. `announce(text)` reads a sentence aloud, such as "Status, position 2
 * of 5". The container may be drawn again at any time, also during a drag, as long as an item that
 * stays keeps its element (keyed.js).
 */
export function dragOrder(container, { handle, item, onMove, announce }) {
  // While an item is dragged: `{ dragged, button, pointer, items, from, to, boxes, grab, y, moved,
  // scroller, frame }`. `items`, `from` and `boxes` are as last measured, `grab` is how far below the
  // item's top it was taken, `y` is where the pointer is on the screen, and `moved` whether it moved.
  let drag = null;

  const itemsNow = () => [...container.children].filter((child) => child.matches(item));

  // The handle an event is on, and its item. Not those of a list within an item.
  function taken(event) {
    const button = event.target.closest(handle);
    const owner = button?.closest(item);
    return owner?.parentElement === container ? { button, owner } : null;
  }

  // How far below the top of the container's content the screen's `y` is.
  const within = (y) => y - container.getBoundingClientRect().top + container.scrollTop;

  function measure() {
    drag.items = itemsNow();
    drag.from = drag.items.indexOf(drag.dragged);
    // `offsetTop` is where an item lies without its transform.
    const base = drag.dragged.offsetParent === container ? -container.clientTop : container.offsetTop;
    drag.boxes = drag.items.map((each) => {
      const top = each.offsetTop - base;
      return { top, bottom: top + each.offsetHeight };
    });
  }

  const shift = (each, by) => {
    each.style.transform = by ? `translateY(${by}px)` : '';
  };

  // Lays the dragged item under the pointer, and the others around the place it would take. Returns
  // false when the item, or the whole list, is there no more.
  function place() {
    const now = itemsNow();
    if (!container.isConnected || !now.includes(drag.dragged)) {
      stop();
      return false;
    }
    if (now.length !== drag.items.length || now.some((each, index) => each !== drag.items[index])) measure();
    const { items, boxes, from, dragged } = drag;
    const y = within(drag.y);
    const to = targetIndex(boxes, y, from);
    drag.to = to;
    const own = boxes[from];
    const lowest = boxes.at(-1).bottom - (own.bottom - own.top);
    // What the dragged item leaves free, and what it needs, with the gap beside it.
    const free = to > from ? boxes[from + 1].top - own.top : 0;
    const needed = to < from ? own.bottom - boxes[from - 1].bottom : 0;
    items.forEach((each, index) => {
      if (each === dragged) shift(each, Math.min(lowest, Math.max(boxes[0].top, y - drag.grab)) - own.top);
      else if (index > from && index <= to) shift(each, -free);
      else if (index < from && index >= to) shift(each, needed);
      else shift(each, 0);
    });
    return true;
  }

  // Scrolls towards an edge while the pointer is near it. A press that never moved scrolls nothing.
  function scroll() {
    const { scroller, moved, y } = drag;
    if (!scroller || !moved) return;
    const page = scroller === document.scrollingElement;
    const { top, bottom } = page ? { top: 0, bottom: scroller.clientHeight } : scroller.getBoundingClientRect();
    const edge = Math.min(EDGE, (bottom - top) / 3);
    const beyond = Math.min(0, y - top - edge) || Math.max(0, y - bottom + edge);
    if (beyond) scroller.scrollTop += Math.sign(beyond) * Math.ceil(FASTEST * Math.min(1, Math.abs(beyond) / edge));
  }

  // Runs once a frame during a drag, so that scrolling and a new drawing count without a movement.
  function follow() {
    scroll();
    if (place()) drag.frame = requestAnimationFrame(follow);
  }

  // Ends the drag and takes away all it did to the items.
  function stop() {
    const ended = drag;
    drag = null;
    cancelAnimationFrame(ended.frame);
    document.removeEventListener('keydown', escape, true);
    for (const type of LOST) document.removeEventListener(type, lose);
    container.classList.remove('reordering');
    ended.dragged.classList.remove('dragged');
    for (const each of new Set([...ended.items, ...itemsNow()])) shift(each, 0);
    return ended;
  }

  // Makes `change()`, which puts items elsewhere, and lets them slide there from where they were.
  function slide(change) {
    const before = new Map(itemsNow().map((each) => [each, each.getBoundingClientRect().top]));
    change();
    if (still()) return;
    for (const each of itemsNow()) {
      const by = before.get(each) - each.getBoundingClientRect().top;
      if (Math.abs(by) >= 1) {
        each.animate?.([{ transform: `translateY(${by}px)` }, { transform: 'none' }], { duration: SETTLE_MS, easing: 'ease-out' });
      }
    }
  }

  function move(button, owner, from, to) {
    onMove(from, to);
    const items = itemsNow();
    // While it still slides from the last move, the browser would scroll to where it appears and not
    // to where it will rest.
    for (const running of owner.getAnimations?.() ?? []) running.cancel();
    button.focus();
    // The focus alone leaves an item that is half in view where it is.
    owner.scrollIntoView?.({ block: 'nearest' });
    // Where it is now, also if the move was not accepted.
    announce(`${button.getAttribute('aria-label')}, position ${items.indexOf(owner) + 1} of ${items.length}`);
  }

  // Heard before everything else on the page, so that it ends the drag only and not a dialog too.
  function escape(event) {
    if (event.key !== 'Escape') return;
    if (container.isConnected) {
      event.preventDefault();
      event.stopPropagation();
    }
    slide(stop);
  }

  const follows = (event) => drag?.pointer === event.pointerId;

  function lose(event) {
    if (follows(event)) slide(stop);
  }

  container.addEventListener('pointerdown', (event) => {
    const found = taken(event);
    if (!found || event.button !== 0) return;
    // A press would select text, and on a phone pull down the sheet that holds the list.
    event.preventDefault();
    event.stopPropagation();
    if (drag) return;
    const { button, owner } = found;
    button.focus();
    button.setPointerCapture?.(event.pointerId);
    drag = { dragged: owner, button, pointer: event.pointerId, y: event.clientY, moved: false, scroller: scrollerOf(container) };
    measure();
    drag.to = drag.from;
    drag.grab = within(event.clientY) - drag.boxes[drag.from].top;
    container.classList.add('reordering');
    owner.classList.add('dragged');
    document.addEventListener('keydown', escape, true);
    // When the list leaves the page during the drag, the browser tells only the document.
    for (const type of LOST) document.addEventListener(type, lose);
    drag.frame = requestAnimationFrame(follow);
  });

  container.addEventListener('pointermove', (event) => {
    if (!follows(event)) return;
    drag.moved ||= event.clientY !== drag.y;
    drag.y = event.clientY;
    place();
  });

  container.addEventListener('pointerup', (event) => {
    if (!follows(event)) return;
    drag.y = event.clientY;
    if (!place()) return;
    slide(() => {
      const { button, dragged, from, to } = stop();
      if (to !== from) move(button, dragged, from, to);
    });
  });

  container.addEventListener('keydown', (event) => {
    const found = taken(event);
    if (!found || !KEYS[event.key] || event.ctrlKey || event.metaKey || event.altKey) return;
    event.preventDefault();
    if (drag) return;
    const items = itemsNow();
    const from = items.indexOf(found.owner);
    const to = KEYS[event.key](from, items.length - 1);
    if (to !== from) slide(() => move(found.button, found.owner, from, to));
  });
}
