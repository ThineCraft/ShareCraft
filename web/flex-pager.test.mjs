import test from 'node:test';
import assert from 'node:assert/strict';
import { h } from './common.js';
import { create, pageNumbers } from './flex-pager.js';
import { standInPage } from './page-stand-in.test.mjs';

test('page numbers show the first, the last and the pages round the current one, with gaps as null', () => {
  assert.deepEqual(pageNumbers(2, 25), [1, 2, 3, null, 25]);
  assert.deepEqual(pageNumbers(1, 1), [1]);
  assert.deepEqual(pageNumbers(13, 25), [1, null, 12, 13, 14, null, 25]);
  assert.deepEqual(pageNumbers(25, 25), [1, null, 24, 25]);
  assert.deepEqual(pageNumbers(1, 2), [1, 2]);
});

function setup(first = {}) {
  const { body } = standInPage();
  const root = h('div');
  body.append(root);
  const sent = [];
  const pager = create({ root, send: (event) => sent.push(event), format: { number: (count) => `#${count}` } });
  const draw = (rows = {}, page_size = 50, mode = 'table') => pager.draw({
    views: { current: { page_size, mode } },
    rows: { state: 'ready', total: 1204, page: 1, pages: 25, lanes: null, chips: null, ...rows },
  });
  draw(first);
  const button = (label) => root.querySelector(`[aria-label="${label}"]`);
  return { root, sent, draw, button, select: root.querySelector('select') };
}

test('it shows the total and the current page, and each button goes to its page', () => {
  const { root, sent, button, draw } = setup();
  assert.match(root.textContent, /Total items: #1204/);
  assert.equal(button('Page 1').getAttribute('aria-current'), 'page');
  button('Page 25').press();
  button('Next page').press();
  draw({ page: 2 });
  button('Previous page').press();
  assert.deepEqual(sent, [25, 2, 1].map((page) => ({ event: 'go_to_page', page })));
});

test('Previous and Next keep the focus when they become unavailable, and then do nothing', () => {
  const { sent, button, draw } = setup();
  draw({ page: 2 });
  button('Previous page').press();
  draw({ page: 1 });
  assert.equal(document.activeElement, button('Previous page'));
  assert.equal(button('Previous page').getAttribute('aria-disabled'), 'true');
  assert.equal(button('Next page').getAttribute('aria-disabled'), 'false');
  button('Previous page').press();
  assert.equal(sent.length, 1);
});

test('the page size is that of the view and can be 25, 50, 100 or 200', () => {
  const { sent, select, draw } = setup();
  assert.deepEqual(select.children.map((option) => option.textContent), ['25', '50', '100', '200']);
  assert.equal(select.value, '50');
  select.value = '100';
  select.fire('change');
  assert.deepEqual(sent, [{ event: 'set_page_size', size: 100 }]);
  draw({}, 200);
  assert.equal(select.value, '200');
});

test('lanes have no pages, and chips have the same pager as the table', () => {
  const { root, draw } = setup();
  draw({ lanes: { lanes: [] } }, 50, 'kanban');
  assert.equal(root.querySelector('nav').hidden, true);
  draw({ chips: { chips: [] } }, 50, 'chips');
  assert.equal(root.querySelector('nav').hidden, false);
});

test('no total is shown until one is known', () => {
  const { root, draw } = setup({ total: 0, state: 'loading' });
  assert.doesNotMatch(root.textContent, /Total items/);
  draw({ total: 0, state: 'failed' });
  assert.doesNotMatch(root.textContent, /Total items/);
  draw({ total: 0, state: 'ready' });
  assert.match(root.textContent, /Total items: #0/);
  // Reading it again changes nothing that is known.
  draw({ total: 0, state: 'loading' });
  assert.match(root.textContent, /Total items: #0/);
});
