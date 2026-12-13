import test from 'node:test';
import assert from 'node:assert/strict';
import { PROTOCOL, loadTable, tabStorage } from './table-wasm.js';

const MARKER = 'sharecraft:table-reload';

// Session storage. `broken` names methods that throw; `drops` makes writes do nothing.
function fakeStorage({ broken = [], drops = false } = {}) {
  const values = new Map();
  const guard = (name, fn) => (...args) => {
    if (broken.includes(name)) throw new Error('storage is unavailable');
    return fn(...args);
  };
  return {
    getItem: guard('getItem', (key) => (values.has(key) ? values.get(key) : null)),
    setItem: guard('setItem', (key, value) => {
      if (!drops) values.set(key, String(value));
    }),
    removeItem: guard('removeItem', (key) => {
      if (!drops) values.delete(key);
    }),
    values,
  };
}

test('a browser that blocks storage loads the package', async (t) => {
  const before = Object.getOwnPropertyDescriptor(globalThis, 'sessionStorage');
  // Where storage is blocked, reading the property itself throws.
  Object.defineProperty(globalThis, 'sessionStorage', { configurable: true, get() { throw new Error('blocked'); } });
  t.after(() => (before ? Object.defineProperty(globalThis, 'sessionStorage', before) : delete globalThis.sessionStorage));
  const { options } = harness({ imports: [PROTOCOL], storage: tabStorage });
  assert.equal((await loadTable(options)).name, 'package');
  const stale = harness({ imports: [PROTOCOL + 1], storage: tabStorage });
  await assert.rejects(loadTable(stale.options), { kind: 'mismatch' });
  assert.equal(stale.calls.reload, 0);
});

// A page whose package imports go through `imports`, in order: a version number, or 'throw'
// for an import that fails.
function harness({ imports = [], storage = fakeStorage(), failRefetch = false } = {}) {
  const calls = { imports: 0, refetch: [], reload: 0 };
  const options = {
    importPackage: async () => {
      calls.imports += 1;
      const next = imports.shift();
      if (next === 'throw') throw new Error('Failed to fetch');
      return { name: 'package', protocol: () => next };
    },
    refetch: async (init) => {
      calls.refetch.push(init);
      if (failRefetch) throw new Error('Failed to fetch');
    },
    reload: () => {
      calls.reload += 1;
    },
    storage,
  };
  return { options, calls, storage };
}

// Lets the loader run as far as it goes without a result: the reload never finishes the load.
const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

test('the protocol version is 1', () => {
  assert.equal(PROTOCOL, 1);
});

test('a matching version resolves to the package and clears the reload marker', async () => {
  const { options, calls, storage } = harness({ imports: [PROTOCOL] });
  storage.setItem(MARKER, '1');
  const table = await loadTable(options);
  assert.equal(table.name, 'package');
  assert.equal(calls.reload, 0);
  assert.equal(storage.getItem(MARKER), null);
});

test('a matching version still resolves when storage cannot clear the marker', async () => {
  const storage = fakeStorage({ broken: ['removeItem'] });
  storage.setItem(MARKER, '1');
  const table = await loadTable(harness({ imports: [PROTOCOL], storage }).options);
  assert.equal(table.name, 'package');
});

test('a mismatch refetches without the cache and reloads once', async () => {
  const { options, calls, storage } = harness({ imports: [PROTOCOL + 1] });
  loadTable(options).catch(() => {});
  await settle();
  assert.deepEqual(calls.refetch, [{ cache: 'reload' }]);
  assert.equal(calls.reload, 1);
  assert.equal(storage.getItem(MARKER), '1');
});

test('after the reload, a matching version resolves and clears the marker', async () => {
  const { options, calls, storage } = harness({ imports: [PROTOCOL + 1, PROTOCOL] });
  loadTable(options).catch(() => {});
  await settle();
  // The page has reloaded in the same tab, so the marker is still there.
  const table = await loadTable(options);
  assert.equal(table.name, 'package');
  assert.equal(calls.reload, 1);
  assert.equal(storage.getItem(MARKER), null);
});

test('a second mismatch in the same tab rejects as a mismatch', async () => {
  const { options, calls } = harness({ imports: [PROTOCOL + 1, PROTOCOL + 1] });
  loadTable(options).catch(() => {});
  await settle();
  await assert.rejects(loadTable(options), {
    kind: 'mismatch',
    message: 'ShareCraft was just updated. Reload this page in a little while.',
  });
  assert.equal(calls.reload, 1);
  assert.equal(calls.refetch.length, 1);
});

test('a failed import refetches and reloads once, like a mismatch', async () => {
  const { options, calls, storage } = harness({ imports: ['throw'] });
  loadTable(options).catch(() => {});
  await settle();
  assert.deepEqual(calls.refetch, [{ cache: 'reload' }]);
  assert.equal(calls.reload, 1);
  assert.equal(storage.getItem(MARKER), '1');
});

test('a second failed import in the same tab rejects as missing', async () => {
  const { options, calls } = harness({ imports: ['throw', 'throw'] });
  loadTable(options).catch(() => {});
  await settle();
  await assert.rejects(loadTable(options), {
    kind: 'missing',
    message: 'This list couldn’t be opened because part of the page didn’t load.',
  });
  assert.equal(calls.reload, 1);
  assert.equal(calls.refetch.length, 1);
});

test('a mismatch and then a failed import rejects as missing, without a second reload', async () => {
  const { options, calls, storage } = harness({ imports: [PROTOCOL + 1, 'throw'] });
  loadTable(options).catch(() => {});
  await settle();
  assert.equal(calls.reload, 1);
  await assert.rejects(loadTable(options), { kind: 'missing' });
  assert.equal(calls.imports, 2);
  assert.equal(calls.reload, 1);
  assert.equal(calls.refetch.length, 1);
  assert.equal(storage.getItem(MARKER), '1');
});

test('a failed import and then a mismatch rejects as a mismatch, without a second reload', async () => {
  const { options, calls, storage } = harness({ imports: ['throw', PROTOCOL + 1] });
  loadTable(options).catch(() => {});
  await settle();
  assert.equal(calls.reload, 1);
  await assert.rejects(loadTable(options), { kind: 'mismatch' });
  assert.equal(calls.imports, 2);
  assert.equal(calls.reload, 1);
  assert.equal(calls.refetch.length, 1);
  assert.equal(storage.getItem(MARKER), '1');
});

test('a failed refetch clears the marker, rejects as missing and does not reload', async () => {
  const { options, calls, storage } = harness({ imports: [PROTOCOL + 1], failRefetch: true });
  await assert.rejects(loadTable(options), { kind: 'missing' });
  assert.equal(calls.reload, 0);
  assert.equal(storage.getItem(MARKER), null);
});

test('a mismatch rejects as a mismatch when storage throws, and never reloads', async () => {
  const storage = fakeStorage({ broken: ['getItem', 'setItem', 'removeItem'] });
  const { options, calls } = harness({ imports: [PROTOCOL + 1], storage });
  await assert.rejects(loadTable(options), { kind: 'mismatch' });
  assert.equal(calls.refetch.length, 0);
  assert.equal(calls.reload, 0);
});

test('a mismatch rejects as a mismatch when storage drops writes, and never reloads', async () => {
  const storage = fakeStorage({ drops: true });
  const { options, calls } = harness({ imports: [PROTOCOL + 1], storage });
  await assert.rejects(loadTable(options), { kind: 'mismatch' });
  assert.equal(calls.refetch.length, 0);
  assert.equal(calls.reload, 0);
});

test('a failed import rejects as missing when storage cannot be read, and never reloads', async () => {
  const storage = fakeStorage({ broken: ['getItem'] });
  const { options, calls } = harness({ imports: ['throw'], storage });
  await assert.rejects(loadTable(options), { kind: 'missing' });
  assert.equal(calls.refetch.length, 0);
  assert.equal(calls.reload, 0);
});
