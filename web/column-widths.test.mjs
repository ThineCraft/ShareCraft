import test from 'node:test';
import assert from 'node:assert/strict';
import { createCellEditor } from './cell-editor.js';
import { choiceBadge } from './choice-badge.js';
import { h } from './common.js';
import { WIDTH_LIMITS, contentWidths, createColumnWidths, widthAfterKey, widthDrag } from './column-widths.js';
import { standInPage } from './page-stand-in.test.mjs';

test('the arrow keys move a column width by 10 px within its limits', () => {
  assert.equal(widthAfterKey(100, 'ArrowRight'), 110);
  assert.equal(widthAfterKey(100, 'ArrowLeft'), 90);
  assert.equal(widthAfterKey(WIDTH_LIMITS.min, 'ArrowLeft'), WIDTH_LIMITS.min);
  assert.equal(widthAfterKey(WIDTH_LIMITS.max, 'ArrowRight'), WIDTH_LIMITS.max);
  assert.equal(widthAfterKey(100, 'ArrowUp'), null);
});

test('a drag follows the pointer, and stays under it after going past a limit and back', () => {
  const drag = widthDrag(100, 500);
  assert.equal(drag.width, 100);
  assert.equal(drag.changed, false);
  assert.equal(drag.move(520), 120);
  assert.equal(drag.changed, true);
  assert.equal(drag.move(300), 60);
  assert.equal(drag.move(470), 70);
  assert.equal(drag.move(2000), 800);
  assert.equal(drag.move(500), 100);
  assert.equal(drag.changed, false);
});

// A table of the columns `name` (a stored width of 200) and `city` (none), whose content is
// `natural` wide.
function setup(natural = { number: 40, name: 130, city: 500 }) {
  const { body } = standInPage();
  const cols = h('colgroup', {}, ...['number', 'name', 'city', 'space'].map((key) => h('col', { 'data-key': key })));
  const table = h('table', {}, cols);
  body.append(table);
  const sent = [];
  let measured = 0;
  const widths = createColumnWidths({
    table,
    cols,
    send: (event) => sent.push(event),
    measure: () => {
      measured += 1;
      return new Map(Object.entries(natural));
    },
  });
  const column = (id, width) => ({ column: { id, name: id }, width });
  const handles = { name: widths.handle('name'), city: widths.handle('city') };
  table.append(handles.name, handles.city);
  const draw = (width = 200, stale = false, view = 'v') => widths.draw(view, [column('name', width), column('city', null)], stale);
  draw();
  const drawn = () => cols.children.map((col) => col.style.width ?? null);
  return { sent, drawn, draw, widths, column, table, ...handles, natural, measured: () => measured };
}

const readout = (handle) => handle.children[0];

test('each column is drawn at its stored width, or at that of its content up to 320 px', () => {
  const { drawn, table, name, city } = setup();
  // The space after the last column has no width of its own and takes what is left.
  assert.deepEqual(drawn(), ['40px', '200px', '320px', null]);
  assert.equal(table.style.width, '560px');
  assert.equal(name.getAttribute('aria-valuenow'), '200');
  assert.equal(city.getAttribute('aria-valuenow'), '320');
  assert.equal(name.getAttribute('aria-label'), 'Resize name');
});

test('an open cell is measured as it is drawn when closed, without its editor and reason', () => {
  const { body } = standInPage();
  const kind = { kind: 'choice', multiple: false, choices: [{ value: 'Stored', colour: null }] };
  const td = h('td', {}, choiceBadge(kind, 'Stored'));
  const table = h('table', {}, h('thead', {}, h('tr', {}, h('th', { 'data-key': 'name' }, 'Name'))), h('tbody', {}, h('tr', {}, td)));
  body.append(table);
  createCellEditor({ send: () => {} }).show(
    { row: 'a', column: 'name', value: 'Stored', reason: 'A long sentence.', saving: false },
    () => ({ td, column: { id: 'name', name: 'Name', kind } }),
  );
  let copy = null;
  body.append = (box) => {
    copy = box.cloneNode();
    body.insertBefore(box, null);
  };
  contentWidths(table);
  assert.equal(copy.querySelector('td').textContent, 'Stored');
  assert.equal(copy.querySelector('.cell-editor'), null);
  assert.equal(copy.querySelector('.choice-badge')?.closest('[hidden]'), null, 'the badge is there to be measured');
  assert.equal(td.querySelector('select').closest('[hidden]'), null, 'the cell itself stays open');
  assert.notEqual(td.querySelector('.choice-badge')?.closest('[hidden]'), null, 'and shows no badge beside its editor');
});

test('the content is measured again only when it changed or a column is new', () => {
  const { draw, measured } = setup();
  draw();
  assert.equal(measured(), 1);
  draw(200, true);
  assert.equal(measured(), 2);
});

test('a width from the content only grows, until the view or its columns change', () => {
  const { draw, drawn, natural, widths, column } = setup({ number: 40, name: 130, city: 150 });
  natural.city = 100;
  natural.number = 30;
  draw(200, true);
  assert.deepEqual(drawn(), ['40px', '200px', '150px', null]);
  natural.city = 180;
  draw(200, true);
  assert.equal(drawn()[2], '180px');
  natural.city = 100;
  draw(200, false, 'w');
  assert.deepEqual(drawn(), ['30px', '200px', '100px', null]);
  natural.city = 90;
  widths.draw('w', [column('city', null), column('name', 200)], false);
  assert.equal(drawn()[2], '90px');
});

test('a plain press on a heading’s edge sends nothing', () => {
  const { name, sent } = setup();
  name.fire('pointerdown', { pointerId: 1, clientX: 500 });
  name.fire('pointerup', { pointerId: 1, clientX: 500 });
  assert.deepEqual(sent, []);
});

test('a drag shows its width, keeps it through a redraw, and sends it once', () => {
  const { name, sent, drawn, draw } = setup();
  name.fire('pointerdown', { pointerId: 1, clientX: 500 });
  name.fire('pointermove', { pointerId: 1, clientX: 540 });
  assert.equal(drawn()[1], '240px');
  assert.equal(readout(name).hidden, false);
  assert.equal(readout(name).textContent, '240 px');
  draw();
  assert.equal(drawn()[1], '240px');
  assert.deepEqual(sent, []);
  name.fire('pointerup', { pointerId: 1, clientX: 540 });
  name.fire('lostpointercapture', { pointerId: 1 });
  assert.deepEqual(sent, [{ event: 'set_width', column: 'name', px: 240 }]);
  assert.equal(readout(name).hidden, true);
});

test('Escape and a cancelled pointer put the width back', () => {
  for (const stop of [
    (handle) => assert.equal(handle.fire('keydown', { key: 'Escape' }).defaultPrevented, true),
    (handle) => handle.fire('pointercancel', { pointerId: 1 }),
  ]) {
    const { name, sent, drawn } = setup();
    name.fire('pointerdown', { pointerId: 1, clientX: 500 });
    name.fire('pointermove', { pointerId: 1, clientX: 540 });
    stop(name);
    assert.equal(drawn()[1], '200px');
    name.fire('pointermove', { pointerId: 1, clientX: 600 });
    name.fire('pointerup', { pointerId: 1, clientX: 600 });
    assert.equal(drawn()[1], '200px');
    assert.deepEqual(sent, []);
  }
});

test('a second pointer does not disturb a drag', () => {
  const { name, sent, drawn } = setup();
  name.fire('pointerdown', { pointerId: 1, clientX: 500 });
  name.fire('pointermove', { pointerId: 2, clientX: 900 });
  name.fire('pointerup', { pointerId: 2, clientX: 900 });
  assert.equal(drawn()[1], '200px');
  name.fire('pointermove', { pointerId: 1, clientX: 510 });
  name.fire('pointerup', { pointerId: 1, clientX: 510 });
  assert.deepEqual(sent, [{ event: 'set_width', column: 'name', px: 210 }]);
});

test('a drag ends when its column goes', () => {
  const { name, city, sent, widths, column } = setup();
  name.fire('pointerdown', { pointerId: 1, clientX: 500 });
  widths.draw('v', [column('city', null)], false);
  city.fire('pointerdown', { pointerId: 3, clientX: 10 });
  city.fire('pointermove', { pointerId: 3, clientX: 0 });
  city.fire('pointerup', { pointerId: 3, clientX: 0 });
  assert.deepEqual(sent, [{ event: 'set_width', column: 'city', px: 310 }]);
});

test('a double click fits the content, narrower or wider, and sends nothing when it fits', () => {
  const { name, sent, natural, draw } = setup();
  name.fire('dblclick');
  assert.deepEqual(sent, [{ event: 'set_width', column: 'name', px: 130 }]);
  draw(130);
  name.fire('dblclick');
  assert.equal(sent.length, 1);
  natural.name = 5000;
  name.fire('dblclick');
  assert.equal(sent[1].px, WIDTH_LIMITS.max);
});

test('the arrow keys start from the stored width, and send nothing at a limit', () => {
  const { name, sent, draw } = setup();
  assert.equal(name.fire('keydown', { key: 'ArrowRight' }).defaultPrevented, true);
  assert.deepEqual(sent, [{ event: 'set_width', column: 'name', px: 210 }]);
  draw(800);
  name.fire('keydown', { key: 'ArrowRight' });
  assert.equal(sent.length, 1);
});
