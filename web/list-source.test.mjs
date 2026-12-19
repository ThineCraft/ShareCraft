import test from 'node:test';
import assert from 'node:assert/strict';
import { KEEPALIVE_LIMIT, listSource, packageRefetch, routeOf } from './list-source.js';

const LIST = '0a1b2c3d-0000-4000-8000-000000000001';
const ITEM = '0a1b2c3d-0000-4000-8000-000000000002';
const COLUMN = '0a1b2c3d-0000-4000-8000-000000000003';
const VIEW = '0a1b2c3d-0000-4000-8000-000000000004';

// A stand-in for common.js's api: it records each call and answers with `answer`.
function fakeApi(answer = { status: 200, ok: true, data: { done: true } }) {
  const calls = [];
  const api = async (method, path, body) => {
    calls.push({ method, path, body });
    return { ok: answer.ok, status: answer.status, data: answer.data, error: null };
  };
  return { api, calls };
}

// A stand-in for fetch that records each call and answers with `response` or throws `error`.
function fakeFetch({ status = 200, json = { done: true }, error = null } = {}) {
  const calls = [];
  const fetch = async (url, init) => {
    calls.push({ url, init });
    if (error) throw error;
    return {
      status,
      ok: status >= 200 && status < 300,
      json: async () => {
        if (json === 'not json') throw new SyntaxError('Unexpected token');
        return json;
      },
    };
  };
  return { fetch, calls };
}

test('every request maps to its method and address', () => {
  const cases = [
    [{ request: 'load_views' }, 'GET', `/lists/${LIST}/views`],
    [{ request: 'get_row', id: ITEM }, 'GET', `/lists/${LIST}/items/${ITEM}`],
    [{ request: 'save_row', id: null, body: {} }, 'POST', `/lists/${LIST}/items`],
    [{ request: 'save_row', id: ITEM, body: {} }, 'PUT', `/lists/${LIST}/items/${ITEM}`],
    [{ request: 'patch_row', id: ITEM, body: {} }, 'PATCH', `/lists/${LIST}/items/${ITEM}`],
    [
      { request: 'delete_row', id: ITEM, version: 'v 2' },
      'DELETE',
      `/lists/${LIST}/items/${ITEM}?version=v%202`,
    ],
    [{ request: 'save_own_view', id: VIEW, view: {}, version: null }, 'PUT', `/lists/${LIST}/views/personal/${VIEW}`],
    [{ request: 'delete_own_view', id: VIEW }, 'DELETE', `/lists/${LIST}/views/personal/${VIEW}`],
    [
      { request: 'save_shared_view', id: VIEW, view: {}, views_version: 3, base: null },
      'PUT',
      `/lists/${LIST}/views/shared/${VIEW}`,
    ],
    [
      { request: 'delete_shared_view', id: VIEW, views_version: 3 },
      'DELETE',
      `/lists/${LIST}/views/shared/${VIEW}?views_version=3`,
    ],
    [{ request: 'set_default_view', view: null, views_version: 3 }, 'PUT', `/lists/${LIST}/default-view`],
  ];
  for (const [request, method, path] of cases) {
    const route = routeOf(request, LIST, 'UTC');
    assert.equal(route.method, method, request.request);
    assert.equal(route.path, path, request.request);
  }
});

test('each request that stores something sends exactly what its route reads', () => {
  const view = { id: VIEW, name: 'Open orders' };
  const values = { [COLUMN]: 'x' };
  const cases = [
    [{ request: 'save_row', id: null, body: { values, groups: {} } }, { values, groups: {} }],
    [
      { request: 'save_row', id: ITEM, body: { values, groups: {}, version: 'v2' } },
      { values, groups: {}, version: 'v2' },
    ],
    [{ request: 'patch_row', id: ITEM, body: { values, version: 'v2' } }, { values, version: 'v2' }],
    [{ request: 'save_own_view', id: VIEW, view, version: 4 }, { view, version: 4 }],
    [{ request: 'save_own_view', id: VIEW, view, version: null }, { view, version: null }],
    [
      { request: 'save_shared_view', id: VIEW, view, views_version: 3, base: 'f00d' },
      { view, views_version: 3, base: 'f00d' },
    ],
    [{ request: 'set_default_view', view: VIEW, views_version: 3 }, { view: VIEW, views_version: 3 }],
    [{ request: 'set_default_view', view: null, views_version: 3 }, { view: null, views_version: 3 }],
    [{ request: 'delete_row', id: ITEM, version: 'v2' }, undefined],
    [{ request: 'delete_own_view', id: VIEW }, undefined],
    [{ request: 'delete_shared_view', id: VIEW, views_version: 3 }, undefined],
  ];
  for (const [request, body] of cases) {
    assert.deepEqual(routeOf(request, LIST, 'UTC').body, body, request.request);
  }
});

test('a query carries the viewer time zone in its body', () => {
  const route = routeOf(
    { request: 'run_query', body: { filters: [], sort: [], pinned: [], offset: 0, limit: 50 } },
    LIST,
    'Europe/Paris',
  );
  assert.equal(route.method, 'POST');
  assert.equal(route.path, `/lists/${LIST}/query`);
  assert.equal(route.body.tz, 'Europe/Paris');
  assert.equal(route.body.limit, 50);
});

test('an unknown request has no route', () => {
  assert.equal(routeOf({ request: 'nothing_here' }, LIST, 'UTC'), null);
});

test('a request that is not sent with keepalive uses api', async () => {
  const { api, calls } = fakeApi({ status: 201, ok: true, data: { id: ITEM } });
  const { fetch, calls: fetches } = fakeFetch();
  const answer = await listSource({ listId: LIST, timeZone: 'UTC', api, fetch }).send({
    request: 'save_row',
    id: null,
    body: { values: {} },
  });
  assert.deepEqual(answer, { status: 201, body: { id: ITEM } });
  assert.deepEqual(calls, [{ method: 'POST', path: `/lists/${LIST}/items`, body: { values: {} } }]);
  assert.equal(fetches.length, 0);
});

test('a small keepalive request uses fetch with keepalive', async () => {
  const { api, calls } = fakeApi();
  const { fetch, calls: fetches } = fakeFetch({ status: 200, json: { ok: 1 } });
  const answer = await listSource({ listId: LIST, timeZone: 'UTC', api, fetch }).send(
    { request: 'patch_row', id: ITEM, body: { values: { [COLUMN]: 'x' } } },
    { keepalive: true },
  );
  assert.deepEqual(answer, { status: 200, body: { ok: 1 } });
  assert.equal(calls.length, 0);
  assert.equal(fetches.length, 1);
  assert.equal(fetches[0].url, `/api/lists/${LIST}/items/${ITEM}`);
  assert.equal(fetches[0].init.method, 'PATCH');
  assert.equal(fetches[0].init.keepalive, true);
  assert.equal(fetches[0].init.body, JSON.stringify({ values: { [COLUMN]: 'x' } }));
});

test('a keepalive body of under 60,000 UTF-8 bytes is sent with fetch, one above it by api', async () => {
  assert.equal(KEEPALIVE_LIMIT, 60_000);
  const { api, calls } = fakeApi();
  const { fetch, calls: fetches } = fakeFetch();
  const list = listSource({ listId: LIST, timeZone: 'UTC', api, fetch });
  // Two bytes per character: 25,000 of them are about 50,000 bytes.
  await list.send({ request: 'save_row', id: ITEM, body: { text: 'é'.repeat(25_000) } }, { keepalive: true });
  assert.equal(fetches.length, 1);
  assert.equal(calls.length, 0);
  // 70,000 bytes of ASCII is over the limit.
  await list.send({ request: 'save_row', id: ITEM, body: { text: 'a'.repeat(70_000) } }, { keepalive: true });
  assert.equal(fetches.length, 1);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].method, 'PUT');
});

test('a keepalive request that cannot reach the server is answered with status 0 and no body', async () => {
  const { fetch } = fakeFetch({ error: new TypeError('Failed to fetch') });
  const answer = await listSource({ listId: LIST, timeZone: 'UTC', api: fakeApi().api, fetch }).send(
    { request: 'get_row', id: ITEM },
    { keepalive: true },
  );
  assert.deepEqual(answer, { status: 0, body: null });
});

test('an answer that is not JSON keeps its status', async () => {
  const { fetch } = fakeFetch({ status: 502, json: 'not json' });
  const answer = await listSource({ listId: LIST, timeZone: 'UTC', api: fakeApi().api, fetch }).send(
    { request: 'get_row', id: ITEM },
    { keepalive: true },
  );
  assert.deepEqual(answer, { status: 502, body: null });
});

test('a no-content answer has status 204 and no body', async () => {
  const { fetch } = fakeFetch({ status: 204 });
  const answer = await listSource({ listId: LIST, timeZone: 'UTC', api: fakeApi().api, fetch }).send(
    { request: 'delete_own_view', id: VIEW },
    { keepalive: true },
  );
  assert.deepEqual(answer, { status: 204, body: null });
});

test('a request that the api cannot answer is answered with status 0', async () => {
  const api = async () => {
    throw new Error('unexpected');
  };
  const answer = await listSource({ listId: LIST, timeZone: 'UTC', api, fetch: fakeFetch().fetch }).send({
    request: 'load_views',
  });
  assert.deepEqual(answer, { status: 0, body: null });
});

test('an unknown request is answered with status 0 and sends nothing', async () => {
  const { api, calls } = fakeApi();
  const answer = await listSource({ listId: LIST, timeZone: 'UTC', api, fetch: fakeFetch().fetch }).send({
    request: 'nothing_here',
  });
  assert.deepEqual(answer, { status: 0, body: null });
  assert.equal(calls.length, 0);
});

test('people and lookup search the field with the query text encoded', async () => {
  const { api, calls } = fakeApi({ status: 200, ok: true, data: [{ id: ITEM }] });
  const list = listSource({ listId: LIST, timeZone: 'UTC', api, fetch: fakeFetch().fetch });
  assert.deepEqual(await list.people(COLUMN, 'Bo & Al'), { status: 200, body: [{ id: ITEM }] });
  await list.lookup(COLUMN, 'a b');
  assert.deepEqual(calls.map((call) => call.path), [
    `/lists/${LIST}/people?q=Bo%20%26%20Al&column=${COLUMN}`,
    `/lists/${LIST}/lookup/${COLUMN}?q=a%20b`,
  ]);
});

test('items of another list are asked for by their identifiers, as pins of an empty query', async () => {
  const { api, calls } = fakeApi();
  await listSource({ listId: LIST, timeZone: 'UTC', api, fetch: fakeFetch().fetch }).items(VIEW, [ITEM]);
  assert.deepEqual(calls, [{
    method: 'POST',
    path: `/lists/${VIEW}/query`,
    body: { filters: [], sort: [], pinned: [ITEM], offset: 0, limit: 1, tz: 'UTC' },
  }]);
});

test('the package refetch passes its options and rejects an error status', async () => {
  const { fetch, calls } = fakeFetch();
  await packageRefetch({ fetch })({ cache: 'reload' });
  assert.equal(calls.length, 2);
  assert.deepEqual(calls.map((call) => call.init), [{ cache: 'reload' }, { cache: 'reload' }]);

  const failing = packageRefetch({
    fetch: async (url) => ({ ok: url.endsWith('.js'), status: url.endsWith('.js') ? 200 : 502 }),
  });
  await assert.rejects(failing({ cache: 'reload' }), /502/);
});

test('a query asks for the flagged items only when the page says so', async () => {
  const body = { request: 'run_query', body: { filters: [], offset: 0, limit: 10 } };
  assert.equal(routeOf(body, LIST, 'UTC').body.flagged, undefined);
  assert.equal(routeOf(body, LIST, 'UTC', true).body.flagged, true);
  const { api, calls } = fakeApi();
  let flagged = false;
  const source = listSource({ listId: LIST, timeZone: 'UTC', api, fetch: async () => ({}), flagged: () => flagged });
  await source.send(body);
  flagged = true;
  await source.send(body);
  assert.equal(calls[0].body.flagged, undefined);
  assert.equal(calls[1].body.flagged, true);
});