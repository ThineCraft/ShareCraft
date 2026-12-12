// Drawing a list again without making it anew: each child element belongs to a key and is kept, with
// its focus and what is typed in it, for as long as that key is there.

/** The child of `parent` drawn for `key`, if there is one. */
export function childFor(parent, key) {
  return parent && [...parent.children].find((child) => child.dataset.key === key);
}

/**
 * Makes the children of `parent` the elements for `items`, in order. Each item has a `key` of its
 * own. A new element comes from `make(item)`, and every one is brought up to date by
 * `update(element, item)`.
 */
export function keyed(parent, items, make, update) {
  const kept = new Map([...parent.children].map((child) => [child.dataset.key, child]));
  const elements = items.map((item) => {
    let element = kept.get(item.key);
    if (element) kept.delete(item.key);
    else {
      element = make(item);
      element.dataset.key = item.key;
    }
    update(element, item);
    return element;
  });
  for (const stale of kept.values()) stale.remove();
  elements.forEach((element, index) => {
    if (parent.children[index] === element) return;
    if (element.contains(document.activeElement)) {
      // Moving an element takes the focus out of it, so the ones before it move instead.
      while (parent.children[index] !== element) parent.append(parent.children[index]);
    } else {
      parent.insertBefore(element, parent.children[index] ?? null);
    }
  });
}
