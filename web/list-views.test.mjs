import test from 'node:test';
import assert from 'node:assert/strict';

import {
  columnCanSort,
  initialViewId,
  normaliseViewsAnswer,
  queryBody,
} from './list-views.js';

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

test('multi-choice and multi-person columns do not offer sorting', () => {
  assert.equal(columnCanSort({ kind: { kind: 'choice', multiple: true } }), false);
  assert.equal(columnCanSort({ kind: { kind: 'person', multiple: true } }), false);
  assert.equal(columnCanSort({ kind: { kind: 'choice', multiple: false } }), true);
  assert.equal(columnCanSort({ kind: { kind: 'lookup', list: 'list-1', shown: 'title' } }), true);
});
