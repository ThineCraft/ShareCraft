// The kanban view: a lane for each choice of a field and one for the items without, with a card for each
// item. A card is moved by dragging it (card-drag.js) or with its "Move to" menu. Rust decides where a
// card is, so a move that is refused puts it back by being drawn again.

import { cardDrag } from './card-drag.js';
import { h } from './common.js';
import { drawCommands, label, valueContent } from './item-parts.js';
import { drawnFrom, keyed } from './keyed.js';
import { createSharedMenu } from './shared-menu.js';

// How many of the view's columns a card shows below its title.
const CARD_VALUES = 3;
// How often a lane shows more by itself, to show a card that was moved into it.
const MOST_STEPS = 4;

const mark = (colour) => {
  const element = h('span', { class: 'choice-mark', 'aria-hidden': 'true' });
  if (colour) element.style.backgroundColor = colour;
  return element;
};

/**
 * Makes the lanes. `titleColumn` is the identifier of the column an item's title comes from.
 *
 * Returns `{ element, draw(rows, openRow) }`. `rows` is the screen's part about the items, and `openRow`
 * the item that is open in the panel. With `rows.lanes` null, there are no lanes.
 */
export function createLanes({ send, format, titleColumn }) {
  const board = h('div', { class: 'lanes' });
  const element = h('div', { hidden: true }, board);
  const isNew = drawnFrom();
  let shown = { movable: false, lanes: [] };
  // The element of every card on screen. A card that moves to another lane takes its own along.
  const cards = new Map();

  // A lane's key, which says the lane without value from one whose value is empty.
  const keyOf = (value) => JSON.stringify(value);
  const laneOf = (row) => shown.lanes.find((lane) => lane.cards.some((card) => card.id === row));
  const buttonOf = (row, command) => cards.get(row)?.querySelector(`button[data-command=${command}]`);

  // Moves a card, and puts the focus on its button for `command`. If its new lane doesn't show it yet,
  // the lane shows more, but only so far: then the focus stays where the card was, on the next card
  // there or on the previous one, or on the lane's heading when there is none.
  function move(row, lane, command) {
    const { value: from, cards: old } = laneOf(row);
    const at = old.findIndex(({ id }) => id === row);
    send({ event: 'drop_card', row, lane });
    const target = () => shown.lanes.find(({ value }) => value === lane);
    for (let step = 0; step < MOST_STEPS && !cards.has(row) && target()?.cards.length < target()?.total; step += 1) {
      send({ event: 'more_cards', lane });
    }
    const next = [old[at], ...old.slice(at + 1), ...old.slice(0, at).reverse()].find(({ id }) => cards.has(id));
    if (next) buttonOf(next.id, command).focus();
    else [...board.children].find((section) => section.dataset.key === keyOf(from))?.firstElementChild.focus();
  }

  const menu = createSharedMenu({
    root: board,
    id: 'move-menu',
    selector: 'button[data-command=move]',
    fill(button) {
      const { row } = button.dataset;
      const from = laneOf(row);
      const { title } = from.cards.find(({ id }) => id === row);
      return {
        label: `Move “${title}” to`,
        entries: shown.lanes.filter((lane) => lane !== from).map((lane) => ({
          content: h('span', { class: 'lane-name' }, mark(lane.colour), h('span', {}, lane.label)),
          run: () => move(row, lane.value, 'move'),
        })),
      };
    },
  });
  element.append(menu.element);

  cardDrag(board, {
    card: '.item-card',
    lane: '.lane',
    except: 'button:not(.card-open)',
    allowed: () => shown.movable,
    onDrop: (card, lane) => move(card.dataset.row, JSON.parse(lane.dataset.key), 'open'),
  });

  board.addEventListener('click', (event) => {
    const more = event.target.closest('.lane-more');
    if (!more) return;
    const { key } = more.closest('.lane').dataset;
    const lane = () => shown.lanes.find(({ value }) => keyOf(value) === key);
    const before = lane().cards.length;
    send({ event: 'more_cards', lane: lane().value });
    buttonOf(lane()?.cards[before]?.id, 'open')?.focus();
  });

  // Drawing.

  function makeLane() {
    return h('section', { class: 'lane' },
      h('h3', { tabindex: '-1' }, h('span', { class: 'lane-name' }), h('span', { class: 'mark' })),
      h('ul', { class: 'lane-cards' }),
      h('button', { type: 'button', class: 'plain lane-more' }));
  }

  function drawLane(section, lane, columns, openRow) {
    const [heading, list, more] = section.children;
    const [name, count] = heading.children;
    if (isNew(section, [lane.label, lane.colour])) {
      name.replaceChildren(mark(lane.colour), h('span', {}, lane.label));
      list.setAttribute('aria-label', lane.label);
    }
    const total = format.number(lane.total);
    if (count.textContent !== total) count.textContent = total;
    keyed(list, lane.cards.map((row) => ({ key: row.id, row })), makeCard, (card, { row }) => drawCard(card, row, columns, openRow));
    const left = lane.total - lane.cards.length;
    more.hidden = left <= 0;
    const text = `Show more (${format.number(left)})`;
    if (more.textContent !== text) more.textContent = text;
  }

  function makeCard({ row }) {
    const known = cards.get(row.id);
    if (known) return known;
    const card = h('li', { class: 'item-card', 'data-row': row.id },
      h('button', { type: 'button', class: 'card-open', 'data-command': 'open', 'data-row': row.id }),
      h('dl', { class: 'card-values' }),
      h('div', { class: 'card-buttons' }, h('span', {}), h('div', { class: 'row-buttons' })));
    cards.set(row.id, card);
    return card;
  }

  function drawCard(card, row, columns, openRow) {
    const [open, values, buttons] = card.children;
    const [moving, commands] = buttons.children;
    const isOpen = row.id === openRow;
    card.classList.toggle('pinned', row.commands.includes('unpin'));
    card.classList.toggle('open-row', isOpen);
    if (isOpen) open.setAttribute('aria-current', 'true');
    else open.removeAttribute('aria-current');
    if (open.textContent !== row.title) open.textContent = row.title;
    const cells = columns.map((column) => ({ key: column.id, column, value: row.values[column.id] ?? null }));
    keyed(values, cells, () => h('div', {}, h('dt', {}), h('dd', {})), (pair, { column, value }) => {
      if (!isNew(pair, [column.name, value])) return;
      const [name, content] = pair.children;
      name.textContent = column.name;
      content.replaceChildren(...valueContent(column, value, format));
      if (content.textContent === '') content.textContent = '—';
    });
    if (isNew(commands, [row.commands, row.title])) drawCommands(commands, row);
    keyed(moving, shown.movable ? [{ key: 'move' }] : [], () => {
      const button = h('button', { type: 'button', class: 'plain small', 'data-command': 'move', 'data-row': row.id }, 'Move to');
      menu.offer(button);
      return button;
    }, (button) => label(button, `Move to another lane: ${row.title}`));
  }

  return {
    element,
    draw({ lanes, columns }, openRow) {
      element.hidden = !lanes;
      shown = lanes ?? { movable: false, lanes: [] };
      board.classList.toggle('movable', shown.movable);
      const besides = columns.map(({ column }) => column).filter(({ id }) => id !== titleColumn).slice(0, CARD_VALUES);
      keyed(
        board,
        shown.lanes.map((lane) => ({ key: keyOf(lane.value), lane })),
        makeLane,
        (section, { lane }) => drawLane(section, lane, besides, openRow),
      );
      for (const [row, card] of cards) if (!card.isConnected) cards.delete(row);
      menu.settle();
    },
  };
}
