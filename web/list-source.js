// The list page's addresses. Rust names each request ("run this query", "save this item"); this
// module turns it into a method and an address, and is where the page's parts find
// the list routes. Every request gets exactly one answer, `{ status, body }`: a request that never
// reached the server is answered with status 0 and no body, so the page never waits for it for ever.

import { seg } from './common.js';

/** Bodies of this many bytes or more are not sent with `keepalive`, which browsers limit. */
export const KEEPALIVE_LIMIT = 60_000;

/** The files of the list page's WebAssembly package, relative to the page. */
export const PACKAGE_FILES = ['./pkg/table_client.js', './pkg/table_client_bg.wasm'];

/**
 * The method, the address under `/api` and the body of one request. `null` for a request this
 * module does not know. Queries carry the viewer's time zone, which relative dates need.
 */
export function routeOf(request, listId, timeZone, flagged = false) {
  const list = `/lists/${seg(listId)}`;
  switch (request.request) {
    case 'load_views':
      return { method: 'GET', path: `${list}/views` };
    case 'run_query':
      // "Needs correcting" is a condition of the page asking, never part of a view.
      return { method: 'POST', path: `${list}/query`, body: { ...request.body, tz: timeZone, ...(flagged ? { flagged: true } : {}) } };
    case 'get_row':
      return { method: 'GET', path: `${list}/items/${seg(request.id)}` };
    case 'save_row':
      return request.id === null || request.id === undefined
        ? { method: 'POST', path: `${list}/items`, body: request.body }
        : { method: 'PUT', path: `${list}/items/${seg(request.id)}`, body: request.body };
    case 'patch_row':
      return { method: 'PATCH', path: `${list}/items/${seg(request.id)}`, body: request.body };
    case 'delete_row':
      return {
        method: 'DELETE',
        path: `${list}/items/${seg(request.id)}?version=${seg(request.version)}`,
      };
    case 'save_own_view':
      return {
        method: 'PUT',
        path: `${list}/views/personal/${seg(request.id)}`,
        body: { view: request.view, version: request.version },
      };
    case 'delete_own_view':
      return { method: 'DELETE', path: `${list}/views/personal/${seg(request.id)}` };
    case 'save_shared_view':
      return {
        method: 'PUT',
        path: `${list}/views/shared/${seg(request.id)}`,
        body: { view: request.view, views_version: request.views_version, base: request.base },
      };
    case 'delete_shared_view':
      return {
        method: 'DELETE',
        path: `${list}/views/shared/${seg(request.id)}?views_version=${seg(request.views_version)}`,
      };
    case 'set_default_view':
      return {
        method: 'PUT',
        path: `${list}/default-view`,
        body: { view: request.view, views_version: request.views_version },
      };
    default:
      return null;
  }
}

/**
 * The source of one list's requests. `api` is `common.js`'s `api(method, path, body)`, which never
 * throws. `fetch` sends the `keepalive` requests itself. Both are passed in, so the module needs
 * no page.
 *
 * `send(request, { keepalive })` resolves to `{ status, body }` and never rejects. `people` and
 * `lookup` search the field's choices while the person types; they resolve the same way. So does
 * `items(list, ids)`, which reads at most 50 items of another list: they are the answer's `pinned`.
 * `flagged()` says whether the list's own queries ask for the items that need correcting only.
 */
export function listSource({ listId, timeZone, api, fetch, flagged = () => false }) {
  const call = async (method, path, body) => {
    try {
      const result = await api(method, path, body);
      return { status: result.status, body: result.data ?? null };
    } catch {
      return { status: 0, body: null };
    }
  };

  const sendKept = async (route, text) => {
    try {
      const response = await fetch(`/api${route.path}`, {
        method: route.method,
        credentials: 'same-origin',
        keepalive: true,
        headers: text === undefined ? {} : { 'Content-Type': 'application/json' },
        body: text,
      });
      const body = response.status === 204 ? null : await response.json().catch(() => null);
      return { status: response.status, body };
    } catch {
      return { status: 0, body: null };
    }
  };

  const send = async (request, { keepalive = false } = {}) => {
    const route = routeOf(request, listId, timeZone, flagged());
    if (!route) return { status: 0, body: null };
    const text = route.body === undefined ? undefined : JSON.stringify(route.body);
    if (keepalive && (text === undefined || byteLength(text) < KEEPALIVE_LIMIT)) {
      return sendKept(route, text);
    }
    return call(route.method, route.path, route.body);
  };

  return {
    send,
    people: (column, text) =>
      call('GET', `/lists/${seg(listId)}/people?q=${seg(text)}&column=${seg(column)}`),
    lookup: (column, text) =>
      call('GET', `/lists/${seg(listId)}/lookup/${seg(column)}?q=${seg(text)}`),
    items: (list, ids) =>
      call('POST', `/lists/${seg(list)}/query`, { filters: [], sort: [], pinned: ids, offset: 0, limit: 1, tz: timeZone }),
  };
}

/**
 * A function for the WebAssembly loader's `refetch`: fetches the package's files with the given
 * options (`{ cache: 'reload' }`) and rejects when any answer is an error status, since a fetch
 * resolves on a 502 too.
 */
export function packageRefetch({ fetch, files = PACKAGE_FILES }) {
  return async (init) => {
    const answers = await Promise.all(files.map((file) => fetch(file, init)));
    const failed = answers.find((answer) => !answer.ok);
    if (failed) throw new Error(`The list page could not fetch its package (${failed.status}).`);
  };
}

function byteLength(text) {
  return new TextEncoder().encode(text).length;
}
