// Loads the list page's WebAssembly package and handles a version mismatch. The page's script
// and the package's WebAssembly can come from different builds when the browser has kept an old
// copy. The first mismatch in a tab refetches both without the cache and reloads once; another
// mismatch in the same tab is reported, not retried.

/** The version of the messages this script speaks. It must equal the package's `protocol()`. */
export const PROTOCOL = 1;

/** The session-storage key that says this tab has reloaded for a mismatch. */
const MARKER = 'sharecraft:table-reload';

/**
 * Resolves to the package once its version matches this script's.
 *
 * `importPackage` imports and initialises the package. `refetch` fetches the script and the
 * WebAssembly again; it is called with `{ cache: 'reload' }`. `reload` reloads the page. `storage`
 * is session storage. A reload leaves the load pending: the page is going away.
 *
 * @param {{
 *   importPackage: () => Promise<{ protocol: () => number }>,
 *   refetch: (init: { cache: 'reload' }) => Promise<void>,
 *   reload: () => void,
 *   storage: { getItem: (key: string) => string | null, setItem: (key: string, value: string) => void, removeItem: (key: string) => void },
 * }} options
 * @returns {Promise<{ protocol: () => number }>}
 */
export async function loadTable({ importPackage, refetch, reload, storage }) {
  let table;
  try {
    table = await importPackage();
  } catch {
    throw failure('missing');
  }
  if (table.protocol() === PROTOCOL) {
    storage.removeItem(MARKER);
    return table;
  }
  if (storage.getItem(MARKER) !== null) throw failure('mismatch');
  storage.setItem(MARKER, '1');
  try {
    await refetch({ cache: 'reload' });
  } catch {
    throw failure('missing');
  }
  reload();
  return new Promise(() => {});
}

const MESSAGES = {
  missing: 'The list page could not load its package.',
  mismatch: 'The list page does not match its package. Reload the page.',
};

function failure(kind) {
  return Object.assign(new Error(MESSAGES[kind]), { kind });
}
