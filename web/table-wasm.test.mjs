import test from 'node:test';
import assert from 'node:assert/strict';
import { PROTOCOL, loadTable } from './table-wasm.js';

const MARKER = 'sharecraft:table-reload';

// Session storage with the three calls the loader makes.
function fakeStorage() {
  const values = new Map();
  return {
    getItem: (key) => (values.has(key) ? values.get(key) : null),
    setItem: (key, value) => values.set(key, String(value)),
    removeItem: (key) => values.delete(key),
    values,
  };
}

// A page whose package reports the versions in `versions`, one per import, in order.
function harness({ versions = [], failImport = false, failRefetch = false } = {}) {
  const storage = fakeStorage();
  const calls = { imports: 0, refetch: [], reload: 0 };
  const options = {
    importPackage: async () => {
      calls.imports += 1;
      if (failImport) throw new Error('Failed to fetch');
      const version = versions.shift();
      return { name: 'package', protocol: () => version };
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
  const { options, calls, storage } = harness({ versions: [PROTOCOL] });
  storage.setItem(MARKER, '1');
  const table = await loadTable(options);
  assert.equal(table.name, 'package');
  assert.equal(calls.reload, 0);
  assert.equal(storage.getItem(MARKER), null);
});

test('a mismatch refetches without the cache and reloads once', async () => {
  const { options, calls, storage } = harness({ versions: [PROTOCOL + 1] });
  loadTable(options).catch(() => {});
  await settle();
  assert.deepEqual(calls.refetch, [{ cache: 'reload' }]);
  assert.equal(calls.reload, 1);
  assert.equal(storage.getItem(MARKER), '1');
});

test('after the reload, a matching version resolves and clears the marker', async () => {
  const { options, calls, storage } = harness({ versions: [PROTOCOL + 1, PROTOCOL] });
  loadTable(options).catch(() => {});
  await settle();
  // The page has reloaded in the same tab, so the marker is still there.
  const table = await loadTable(options);
  assert.equal(table.name, 'package');
  assert.equal(calls.reload, 1);
  assert.equal(storage.getItem(MARKER), null);
});

test('a second mismatch in the same tab rejects as a mismatch', async () => {
  const { options, calls } = harness({ versions: [PROTOCOL + 1, PROTOCOL + 1] });
  loadTable(options).catch(() => {});
  await settle();
  await assert.rejects(loadTable(options), { kind: 'mismatch' });
  assert.equal(calls.reload, 1);
  assert.equal(calls.refetch.length, 1);
});

test('a failed import rejects as missing', async () => {
  const { options, calls } = harness({ failImport: true });
  await assert.rejects(loadTable(options), { kind: 'missing' });
  assert.equal(calls.imports, 1);
  assert.equal(calls.reload, 0);
});

test('a failed refetch rejects as missing and does not reload', async () => {
  const { options, calls } = harness({ versions: [PROTOCOL + 1], failRefetch: true });
  await assert.rejects(loadTable(options), { kind: 'missing' });
  assert.equal(calls.reload, 0);
});
