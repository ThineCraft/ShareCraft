// Which view is open, as the person sees it.

// The identifier of the view All items. The person's copy of it names no original.
const ALL_ITEMS = '00000000-0000-0000-0000-000000000000';

/**
 * An identifier that two records of the same view share. The first change to a shared view makes the
 * person's copy, which is the same view to them. `view` is the screen's `views.current`.
 */
export const viewKey = ({ id, parent, auto }) => (auto ? parent ?? ALL_ITEMS : id);

/**
 * Tells whether the person still sees the view they saw before. Returns a function to call with the
 * `views.current` of every screen. Its answer is a number that changes when another view is open. It
 * stays the same when a view becomes the person's copy or the copy the view, and also when the shared
 * view is deleted and the copy of it becomes a view of their own.
 */
export function followView() {
  let last = null;
  let opened = 0;
  return (view) => {
    const now = { id: view.id, key: viewKey(view) };
    if (last && last.id !== now.id && last.key !== now.key) opened += 1;
    last = now;
    return opened;
  };
}
