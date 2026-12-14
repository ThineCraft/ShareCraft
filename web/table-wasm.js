// Loads the list page's WebAssembly package and recovers from a stale copy. The page's script and
// the package's WebAssembly can come from different builds when the browser has kept an old copy,
// so a mismatch, or an import that fails, is retried once: both are refetched without the cache
// and the page reloads. The marker in session storage makes that happen at most once per tab
// until a load succeeds. Storage that cannot be read or written never causes a reload.

/** The version of the messages this script speaks. It must equal the package's `protocol()`. */
export const PROTOCOL = 1;

/** The session-storage key that says this tab has reloaded to recover from a stale copy. */
const MARKER = 'sharecraft:table-reload';

const MESSAGES = {
  missing: 'This list couldn’t be opened because part of the page didn’t load.',
  mismatch: 'ShareCraft was just updated. Reload this page in a little while.',
};

/**
 * This tab's session storage, for `loadTable`. Where the browser blocks storage, reading the property
 * `sessionStorage` itself throws, so it is read in each method, whose callers expect that.
 */
export const tabStorage = {
  getItem: (key) => globalThis.sessionStorage.getItem(key),
  setItem: (key, value) => globalThis.sessionStorage.setItem(key, value),
  removeItem: (key) => globalThis.sessionStorage.removeItem(key),
};

/**
 * Resolves to the package once its version matches this script's.
 *
 * `importPackage` imports and initialises the package. `refetch` fetches the script and the
 * WebAssembly again, called with `{ cache: 'reload' }`. Its caller must make it reject when a
 * response is not ok, since a fetch resolves on a 502 too. `reload` reloads the page. `storage` is
 * session storage. After a reload the load stays pending: the page is going away.
 *
 * Rejects with `{ kind: 'missing' }` when the package cannot be imported, or cannot be refetched,
 * or fails again in the same tab. Rejects with `{ kind: 'mismatch' }` when the versions differ and
 * the tab has already reloaded, or the marker cannot be kept.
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
  let table = null;
  let matches = false;
  try {
    table = await importPackage();
    matches = table.protocol() === PROTOCOL;
  } catch {
    // An import that throws is recovered like a mismatch, unless it fails again in this tab.
  }
  if (matches) {
    forget(storage);
    return table;
  }
  const kind = table === null ? 'missing' : 'mismatch';
  if (alreadyReloaded(storage) || !markReloading(storage)) throw failure(kind);
  try {
    await refetch({ cache: 'reload' });
  } catch {
    forget(storage);
    throw failure('missing');
  }
  reload();
  return new Promise(() => {});
}

// True when this tab has reloaded and no load has succeeded since. Unreadable storage counts as
// having reloaded, so the page does not reload where it cannot record that it did.
function alreadyReloaded(storage) {
  try {
    return storage.getItem(MARKER) !== null;
  } catch {
    return true;
  }
}

// Records that this tab is reloading. Returns false unless the record reads back, so a storage
// that drops writes cannot make the page reload again and again.
function markReloading(storage) {
  try {
    storage.setItem(MARKER, '1');
    return storage.getItem(MARKER) === '1';
  } catch {
    return false;
  }
}

// Clears the marker after a success or a failed refetch. If storage refuses, the marker stays, and
// the next mismatch in this tab is reported rather than reloaded.
function forget(storage) {
  try {
    storage.removeItem(MARKER);
  } catch {
    // Nothing more to do: see above.
  }
}

function failure(kind) {
  return Object.assign(new Error(MESSAGES[kind]), { kind });
}
