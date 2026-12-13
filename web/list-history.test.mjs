import test from 'node:test';
import assert from 'node:assert/strict';
import { h } from './common.js';
import { createBin, createHistory, listErrorMessage } from './list-history.js';
import { standInPage } from './page-stand-in.test.mjs';

const settle = () => new Promise((resolve) => setImmediate(resolve));
const ok = (data) => ({ ok: true, status: 200, data });
const refused = (status, error, data = {}) => ({ ok: false, status, error, data });

// The parts of a view, on a page, with requests that wait in `requests`.
function page(...names) {
  const { body } = standInPage();
  const elements = Object.fromEntries(names.map((name) => [name, h(name === 'more' ? 'button' : 'div')]));
  body.append(...Object.values(elements));
  const requests = [];
  const told = [];
  return {
    body, elements, requests, told,
    request: (method, path, sent) => new Promise((resolve) => requests.push({ method, path, sent, resolve })),
    async answer(result) {
      requests.shift().resolve(result);
      await settle();
    },
    button: (text, within = body) => within.querySelectorAll('button').find((each) => each.textContent === text && !each.closest('[hidden]')),
  };
}

const version = (name, changed = ['title']) => ({ version: name, at: '2026-12-01T10:00:00Z', by: { name: 'Ann' }, changed });

function historyPage(more = {}) {
  const at = page('list', 'error', 'more');
  const history = createHistory({
    request: at.request,
    listId: () => 'L',
    canEdit: () => true,
    nameOf: (id) => ({ title: 'Title' })[id] ?? null,
    current: () => ({ id: 'a', version: 'v2' }),
    restored: async (data) => at.told.push(['restored', data]),
    conflict: (data) => at.told.push(['conflict', data]),
    say: (text) => at.told.push(['say', text]),
    ...at.elements,
    ...more,
  });
  return { ...at, history };
}

test('history lists the versions, and goes on from the oldest', async () => {
  const { history, requests, answer, elements, button } = historyPage();
  history.open();
  assert.equal(requests[0].path, '/lists/L/items/a/history?limit=50');
  await answer(ok({ versions: [version('v2'), version('v1', ['gone'])], more: true }));
  const rows = elements.list.children;
  assert.match(rows[0].textContent, /Ann · Title/);
  assert.match(rows[1].textContent, /Ann · Structure/);
  // The current version can't be restored.
  assert.equal(button('Restore', rows[0]), undefined);
  assert.ok(button('Restore', rows[1]));
  assert.equal(elements.more.hidden, false);
  elements.more.press();
  assert.equal(requests[0].path, '/lists/L/items/a/history?limit=50&before=v1');
  await answer(ok({ versions: [version('v0', [])], more: false }));
  assert.equal(elements.list.children.length, 3);
  assert.equal(elements.more.hidden, true);
});

test('an answer that comes after a newer request is dropped', async () => {
  const { history, requests, elements } = historyPage();
  history.open();
  history.reload();
  requests[1].resolve(ok({ versions: [version('v2')], more: false }));
  await settle();
  requests[0].resolve(ok({ versions: [version('v2'), version('v1')], more: false }));
  await settle();
  assert.equal(elements.list.children.length, 1);
});

test('restoring names the current version, and says what came of it once the page has followed', async () => {
  const { history, requests, answer, button, told } = historyPage();
  history.open();
  await answer(ok({ versions: [version('v1')], more: false }));
  button('Restore').press();
  await settle();
  assert.deepEqual([requests[0].path, requests[0].sent], ['/lists/L/items/a/restore', { from: 'v1', version: 'v2' }]);
  await answer(ok({ unchanged: true }));
  assert.deepEqual(told, [['restored', { unchanged: true }], ['say', 'Already the same as this version']]);
  button('Restore').press();
  await settle();
  await answer(refused(409, 'item_changed', { item: {} }));
  assert.deepEqual(told.at(-1), ['conflict', { item: {} }]);
});

test('nothing is restored when the person keeps their changes', async () => {
  const { history, requests, answer, button } = historyPage({ mayRestore: async () => false });
  history.open();
  await answer(ok({ versions: [version('v1')], more: false }));
  button('Restore').press();
  await settle();
  assert.equal(requests.length, 0);
});

test('what the person agreed to comes back with the answer', async () => {
  const agreement = { asked: true };
  const taken = [];
  const { history, answer, button } = historyPage({
    mayRestore: async () => agreement,
    restored: async (_, agreed) => taken.push(agreed),
    conflict: (_, agreed) => taken.push(agreed),
  });
  history.open();
  await answer(ok({ versions: [version('v1')], more: false }));
  for (const result of [ok({}), refused(409, 'item_changed')]) {
    button('Restore').press();
    await settle();
    await answer(result);
  }
  assert.equal(taken.length, 2);
  assert.ok(taken.every((each) => each === agreement));
});

const gone = (item, stage, more = {}) => ({ item, stage, title: `Item ${item}`, deleted_at: '2026-12-01T10:00:00Z', deleted_by: { name: 'Ann' }, ...more });

function binPage(can = {}) {
  const at = page('list', 'error', 'empty', 'more');
  const bin = createBin({
    request: at.request,
    listId: () => 'L',
    can: () => ({ delete: true, manage: true, ...can }),
    changed: async () => at.told.push('changed'),
    say: (text) => at.told.push(text),
    ...at.elements,
  });
  return { ...at, bin };
}

test('the bin shows both stages to who manages the list, each with its buttons', async () => {
  const { bin, requests, answer, elements, button } = binPage();
  bin.open();
  assert.deepEqual(requests.map((each) => each.path), ['/lists/L/bin?stage=1', '/lists/L/bin?stage=2']);
  await answer(ok({ entries: [gone('a', 1)], more: false }));
  await answer(ok({ entries: [gone('b', 2, { damaged: true })], more: false }));
  const [first, second] = elements.list.children;
  assert.match(first.textContent, /Item a.*Stage 1 · deleted .* by Ann/);
  assert.match(second.textContent, /\(damaged\)/);
  assert.ok(button('Move to second stage', first));
  assert.equal(button('Purge', first), undefined);
  assert.ok(button('Purge', second));
  assert.equal(elements.empty.hidden, true);
});

test('others see the first stage, with buttons only if they may delete', async () => {
  const { bin, requests, answer, elements, button } = binPage({ delete: false, manage: false });
  bin.open();
  assert.equal(requests.length, 1);
  await answer(ok({ entries: [gone('a', 1)], more: false }));
  assert.equal(button('Restore', elements.list), undefined);
  assert.equal(button('Move to second stage', elements.list), undefined);
});

test('restoring from the bin reads the bin and the items again', async () => {
  const { bin, requests, answer, button, told } = binPage({ manage: false });
  bin.open();
  await answer(ok({ entries: [gone('a', 1)], more: false }));
  button('Restore').press();
  assert.equal(requests[0].path, '/lists/L/bin/a/restore');
  await answer(ok({}));
  await answer(ok({ entries: [], more: false }));
  assert.deepEqual(told, ['changed', 'The item was restored.']);
});

test('purging asks first', async () => {
  const { bin, body, requests, answer, button } = binPage();
  bin.open();
  await answer(ok({ entries: [], more: false }));
  await answer(ok({ entries: [gone('b', 2)], more: false }));
  button('Purge').press();
  button('Cancel').press();
  await settle();
  assert.equal(requests.length, 0);
  button('Purge').press();
  button('Purge item', body.querySelector('dialog')).press();
  await settle();
  assert.equal(requests[0].path, '/lists/L/bin/b/purge');
});

test('refusals that a list gives have their own sentences', () => {
  assert.equal(listErrorMessage(refused(422, 'invalid_value', { reason: 'Too long.' })), 'Too long.');
  assert.match(listErrorMessage(refused(409, 'structure_pending')), /being updated/);
  assert.match(listErrorMessage(refused(500, 'type_broken')), /content type/);
});
