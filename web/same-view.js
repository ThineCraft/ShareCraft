// Which view is open, as the person sees it.

// The identifier of the view All items. The person's copy of it names no original.
const ALL_ITEMS = '00000000-0000-0000-0000-000000000000';

/**
 * An identifier that two records of the same view share. The first change to a shared view makes the
 * person's copy, which is the same view to them. `view` is the screen's `views.current`.
 */
export const viewKey = ({ id, parent, auto }) => (auto ? parent ?? ALL_ITEMS : id);
