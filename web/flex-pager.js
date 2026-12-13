// The line above the items: how many there are, how many a page shows, and the pages. The table and
// the chips share it. Lanes hold every item, so there it shows only the total.

import { h } from './common.js';
import { keyed } from './keyed.js';

const PAGE_SIZES = [25, 50, 100, 200];

/**
 * The pager's entries for `page` of `pages`: the first and last pages and those next to the current
 * one, with `null` where pages are left out.
 */
export function pageNumbers(page, pages) {
  const wanted = new Set([1, pages]);
  for (let number = page - 1; number <= page + 1; number += 1) {
    if (number >= 1 && number <= pages) wanted.add(number);
  }
  const sorted = [...wanted].sort((a, b) => a - b);
  const entries = [];
  sorted.forEach((number, index) => {
    if (index > 0 && number - sorted[index - 1] > 1) entries.push(null);
    entries.push(number);
  });
  return entries;
}

/** Draws the line in `root`. `format.number(count)` writes a count. Returns `{ draw(screen) }`. */
export function create({ root, send, format }) {
  const pageButton = (attributes, text) => h('button', { type: 'button', class: 'plain', ...attributes }, text);
  const summary = h('p', { class: 'meta' });
  const size = h('select', {}, ...PAGE_SIZES.map((count) => h('option', { value: count }, String(count))));
  const sizes = h('label', {}, 'Items per page', size);
  const previous = pageButton({ 'aria-label': 'Previous page' }, 'Previous');
  const numbers = h('span', { class: 'page-numbers' });
  const next = pageButton({ 'aria-label': 'Next page' }, 'Next');
  const pages = h('nav', { class: 'page-nav', 'aria-label': 'Item pages' }, previous, numbers, next);
  root.replaceChildren(h('div', { class: 'flex-pager' }, summary, sizes, pages));

  size.addEventListener('change', () => send({ event: 'set_page_size', size: Number(size.value) }));
  pages.addEventListener('click', (event) => {
    const button = event.target.closest?.('button[data-page]');
    if (!button || button.getAttribute('aria-disabled') === 'true') return;
    send({ event: 'go_to_page', page: Number(button.dataset.page) });
  });

  function drawNumber(element, { number, current }) {
    if (number === null) return;
    element.dataset.page = String(number);
    element.setAttribute('aria-label', `Page ${number}`);
    if (current) element.setAttribute('aria-current', 'page');
    else element.removeAttribute('aria-current');
  }

  // Whether the items were read once. Until then Rust gives 0.
  let known = false;

  return {
    draw({ views, rows }) {
      known ||= rows.state === 'ready' || rows.total > 0;
      summary.textContent = known ? `Total items: ${format.number(rows.total)}` : '';
      sizes.hidden = views.current.mode === 'kanban';
      pages.hidden = sizes.hidden;
      size.value = String(views.current.page_size);
      previous.dataset.page = String(rows.page - 1);
      next.dataset.page = String(rows.page + 1);
      // A disabled button would lose the focus of the person who pressed it.
      previous.setAttribute('aria-disabled', String(rows.page <= 1));
      next.setAttribute('aria-disabled', String(rows.page >= rows.pages));
      keyed(
        numbers,
        pageNumbers(rows.page, rows.pages).map((number, index) => ({
          key: number === null ? `gap${index}` : `page${number}`,
          number,
          current: number === rows.page,
        })),
        ({ number }) => (number === null
          ? h('span', { 'aria-hidden': 'true' }, '…')
          : pageButton({}, String(number))),
        drawNumber,
      );
    },
  };
}
