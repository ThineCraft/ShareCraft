import test from 'node:test';
import assert from 'node:assert/strict';

import {
  adoptViewConflict,
  adoptViewsConflict,
  canDeleteView,
  columnCanSort,
  createLatestRequest,
  failedResult,
  focusControl,
  hasNextPage,
  initialViewId,
  loadQueryPages,
  normaliseViewsAnswer,
  pagerRange,
  queryBody,
  reconcilePinRows,
  viewErrorMessage,
} from './list-views.js';

const tree = {
  root: {
    id: 'type',
    fields: [{ column: { id: 'title', name: 'Title', kind: { kind: 'text' } }, uses: { hidden: false } }],
    groups: [{
      id: 'lines',
      name: 'Lines',
      repeating: true,
      fields: [{ column: { id: 'product', name: 'Product', kind: { kind: 'text' } }, uses: { hidden: true } }],
      groups: [],
    }],
  },
};

test('a saved group-field filter is not resent as an override', () => {
  const saved = {
    id: 'shared-1', name: 'Orders', parent: null, columns: [{ column: 'title', width: null }],
    filters: [{ column: 'product', condition: { op: 'contains', text: 'bolt' } }],
    sort: [], page_size: 50, mode: 'table', kanban: null, pinned: [],
  };
  assert.deepEqual(queryBody({ view: structuredClone(saved), saved, resolved: tree }, 0, 'UTC'), {
    view: 'shared-1',
    offset: 0,
    limit: 50,
    tz: 'UTC',
  });
});

test('view refusals get list-page sentences', () => {
  assert.match(viewErrorMessage({ error: 'views_changed', data: {} }, tree), /Someone else changed the shared views/);
  assert.match(viewErrorMessage({ error: 'view_changed', data: { version: 4 } }, tree), /another tab/);
  assert.match(viewErrorMessage({ error: 'invalid_view', data: { column: 'product' } }, tree), /for Product cannot be used/);
  assert.match(viewErrorMessage({ error: 'invalid_view', data: { column: 'gone' } }, tree), /no longer in this list/);
  assert.match(viewErrorMessage({ error: 'invalid_view', data: {} }, tree, { saving: true }), /view name/);
  assert.match(viewErrorMessage({ error: 'invalid_view', data: {} }, tree), /filters or sort/);
  assert.match(viewErrorMessage({ error: 'type_broken', data: {} }, tree), /content type cannot be read/);
  assert.match(viewErrorMessage({ error: 'structure_pending', data: {} }, tree), /being updated/);
  assert.equal(viewErrorMessage({ error: 'invalid_value', data: { reason: 'A value is required.' } }, tree), 'A value is required.');
  assert.match(viewErrorMessage({ error: 'not_found', data: {} }, tree, { savedView: true }), /no longer exists/);
  assert.equal(viewErrorMessage({ error: 'something_new', data: {} }, tree), 'Something went wrong. Try again.');
});

test('a views_changed answer replaces the shared views and keeps personal ones', () => {
  const views = normaliseViewsAnswer({
    shared: [savedView()],
    personal: [{ view: savedView({ id: 'mine', name: 'Mine', parent: 'shared-1' }), version: 2 }],
    default_view: 'shared-1',
    views_version: 3,
    can_manage: true,
  });
  const next = adoptViewsConflict(views, {
    error: 'views_changed',
    shared: [savedView({ id: 'shared-2', name: 'New' })],
    default_view: null,
    views_version: 5,
  });
  assert.deepEqual(next.shared.map((view) => view.id), ['shared-2']);
  assert.equal(next.default_view, null);
  assert.equal(next.views_version, 5);
  assert.equal(next.can_manage, true);
  assert.equal(next.personal[0].view.parent, null, 'a parent deleted meanwhile is dropped');
  assert.equal(views.views_version, 3, 'the input is not changed');
});

test('a view_changed answer adopts the stored personal version', () => {
  const views = { shared: [], personal: [{ view: savedView({ id: 'mine' }), version: 2 }], views_version: 1 };
  assert.equal(adoptViewConflict(views, 'mine', 7).personal[0].version, 7);
  assert.equal(views.personal[0].version, 2);
});

test('a refused query draws no rows rather than the previous ones', () => {
  const result = failedResult(savedView());
  assert.deepEqual([result.items, result.pinned, result.total, result.hasNext, result.failed], [[], [], 0, false, true]);
  assert.equal(result.view.id, 'shared-1');
});

const savedView = (changes = {}) => ({
  id: 'shared-1',
  name: 'Orders',
  parent: null,
  columns: [{ column: 'title', width: null }],
  filters: [{ column: 'status', condition: { op: 'any_of', values: ['Approved'] } }],
  sort: [{ column: 'title', descending: false }],
  page_size: 50,
  mode: 'table',
  kanban: null,
  pinned: [],
  ...changes,
});

test('a personal view whose shared parent was deleted loses its parent', () => {
  const answer = normaliseViewsAnswer({
    shared: [savedView()],
    personal: [
      { view: savedView({ id: 'mine-1', name: 'Mine', parent: 'missing-shared' }), version: 3 },
      { view: savedView({ id: 'mine-2', name: 'Kept', parent: 'shared-1' }), version: 4 },
    ],
    default_view: 'shared-1',
    views_version: 8,
    can_manage: false,
  });

  assert.equal(answer.personal[0].view.parent, null);
  assert.equal(answer.personal[1].view.parent, 'shared-1');
});

test('last used view wins, then the shared default', () => {
  const answer = normaliseViewsAnswer({
    shared: [savedView(), savedView({ id: 'shared-2', name: 'Other' })],
    personal: [{ view: savedView({ id: 'mine-1', name: 'Mine' }), version: 1 }],
    default_view: 'shared-1',
    views_version: 1,
    can_manage: false,
  });

  assert.equal(initialViewId(answer, 'mine-1'), 'mine-1');
  assert.equal(initialViewId(answer, 'gone'), 'shared-1');
  assert.equal(initialViewId({ ...answer, default_view: 'gone' }, 'gone'), null);
});

test('queryBody compares against the loaded saved view', () => {
  const saved = savedView();

  assert.deepEqual(queryBody({ view: structuredClone(saved), saved }, 25, 'UTC'), {
    view: 'shared-1',
    offset: 25,
    limit: 50,
    tz: 'UTC',
  });
});

test('Next is judged on the server total rather than restored pin rows', () => {
  assert.equal(hasNextPage(0, 50, 50), false);
  assert.equal(hasNextPage(0, 50, 51), true);
  assert.equal(hasNextPage(50, 50, 101), true);
});

test('queryBody sends changed filters', () => {
  const saved = savedView();
  const changed = savedView({
    filters: [{ column: 'status', condition: { op: 'any_of', values: ['Sent'] } }],
  });

  assert.deepEqual(queryBody({ view: changed, saved }, 0, 'UTC'), {
    view: 'shared-1',
    filters: changed.filters,
    offset: 0,
    limit: 50,
    tz: 'UTC',
  });
});

test('queryBody sends changed sort', () => {
  const saved = savedView();
  const changed = savedView({ sort: [{ column: 'title', descending: true }] });

  assert.deepEqual(queryBody({ view: changed, saved }, 0, 'UTC'), {
    view: 'shared-1',
    sort: changed.sort,
    offset: 0,
    limit: 50,
    tz: 'UTC',
  });
});

test('kanban queries the full result set in 200-row windows', async () => {
  const calls = [];
  const rows = Array.from({ length: 225 }, (_, index) => ({ id: `item-${index + 1}` }));
  const request = async (body) => {
    calls.push(body);
    return {
      ok: true,
      data: {
        items: rows.slice(body.offset, body.offset + body.limit),
        pinned: body.offset === 0 ? [{ id: 'pinned' }] : [],
        total: rows.length,
        dropped: 0,
      },
    };
  };
  const view = savedView({ mode: 'kanban', kanban: { column: 'status', order: [] }, page_size: 25 });

  const result = await loadQueryPages(request, { view, saved: structuredClone(view) }, 0, 'UTC');

  assert.equal(result.ok, true);
  assert.deepEqual(calls.map(({ offset, limit }) => ({ offset, limit })), [
    { offset: 0, limit: 200 },
    { offset: 200, limit: 200 },
  ]);
  assert.equal(result.data.items.length, 225);
  assert.deepEqual(result.data.pinned, [{ id: 'pinned' }]);
});

test('a stale query answer is not drawn', async () => {
  const waiting = [];
  const drawn = [];
  const latest = createLatestRequest();
  const request = (name) => latest.run(
    () => new Promise((resolve) => waiting.push({ name, resolve })),
    (answer) => {
      drawn.push(answer);
      return true;
    },
  );

  const older = request('older');
  const newer = request('newer');
  waiting.find(({ name }) => name === 'newer').resolve('newer rows');
  assert.equal(await newer, true);
  waiting.find(({ name }) => name === 'older').resolve('older rows');
  assert.equal(await older, false);
  assert.deepEqual(drawn, ['newer rows']);
});

test('an unpinned saved pin appears only on page 0', () => {
  const savedPin = { id: 'pinned-1', values: { title: 'Pinned' } };
  const firstPage = reconcilePinRows({
    items: [{ id: 'item-1' }],
    pinned: [savedPin],
    total: 1,
    dropped: 0,
  }, [], ['pinned-1'], 0);
  const laterPage = reconcilePinRows({
    items: [{ id: 'item-51' }],
    pinned: [savedPin],
    total: 51,
    dropped: 0,
  }, [], ['pinned-1'], 50);

  assert.deepEqual(firstPage.items.map(({ id }) => id), ['pinned-1', 'item-1']);
  assert.equal(firstPage.total, 2);
  assert.equal(firstPage.offset, 0);
  assert.deepEqual(pagerRange(firstPage.items.length, firstPage.total, firstPage.offset), { first: 1, last: 2 });
  assert.deepEqual(laterPage.items.map(({ id }) => id), ['item-51']);
  assert.equal(laterPage.total, 52);
  assert.equal(laterPage.offset, 51);
  assert.deepEqual(pagerRange(laterPage.items.length, laterPage.total, laterPage.offset), { first: 52, last: 52 });
});

test('only personal views and manageable shared views can be deleted', () => {
  assert.equal(canDeleteView('personal', false), true);
  assert.equal(canDeleteView('shared', true), true);
  assert.equal(canDeleteView('shared', false), false);
  assert.equal(canDeleteView(null, true), false);
});

test('focusControl restores the matching control or its fallback', () => {
  const focused = [];
  const controls = [
    { dataset: { focusKind: 'sort', focusId: 'title' }, focus: () => focused.push('title') },
    { dataset: { focusKind: 'sort', focusId: 'status' }, focus: () => focused.push('status') },
  ];
  const root = { querySelectorAll: () => controls };
  const fallback = { focus: () => focused.push('fallback') };

  assert.equal(focusControl(root, 'sort', 'status', fallback), true);
  assert.equal(focusControl(root, 'pin', 'missing', fallback), false);
  assert.deepEqual(focused, ['status', 'fallback']);
});

test('multi-choice and multi-person columns do not offer sorting', () => {
  assert.equal(columnCanSort({ kind: { kind: 'choice', multiple: true } }), false);
  assert.equal(columnCanSort({ kind: { kind: 'person', multiple: true } }), false);
  assert.equal(columnCanSort({ kind: { kind: 'choice', multiple: false } }), true);
  assert.equal(columnCanSort({ kind: { kind: 'lookup', list: 'list-1', shown: 'title' } }), true);
});
