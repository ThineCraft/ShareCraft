import test from 'node:test';
import assert from 'node:assert/strict';
import { createConnection } from './connection.js';
import { createReadAgain } from './list-connection.js';

const settle = () => new Promise((resolve) => setImmediate(resolve));

// A page whose rows are in the given state, with its connection. `refresh` starts reading, as Rust does.
function setup() {
  const link = createConnection({ probe: async () => true, setTimer: () => 0, clearTimer: () => {} });
  let asked = 0;
  const again = createReadAgain({
    link,
    refresh() {
      asked += 1;
      draw('loading');
    },
  });
  const draw = (state, cell = null) => again.draw({ rows: { state, cell } });
  return { link, draw, asked: () => asked };
}

test('rows that could not be read are read again once the connection is back', async () => {
  const { link, draw, asked } = setup();
  draw('ready');
  link.lost();
  draw('failed');
  draw('failed');
  await settle();
  assert.equal(asked(), 0);
  link.reached();
  await settle();
  assert.equal(asked(), 1);
  draw('ready');
  // And the next time too.
  link.lost();
  draw('failed');
  await settle();
  link.reached();
  await settle();
  assert.equal(asked(), 2);
});

test('rows that are there, or on their way because of Retry, are not asked for', async () => {
  const { link, draw, asked } = setup();
  draw('ready');
  link.lost();
  await settle();
  link.reached();
  await settle();
  link.lost();
  draw('failed');
  await settle();
  draw('loading');
  link.reached();
  await settle();
  assert.equal(asked(), 0);
});

test('a refusal is not repeated while the connection is there', async () => {
  const { draw, asked } = setup();
  draw('failed');
  await settle();
  assert.equal(asked(), 0);
});

test('after two reads by itself that failed it stops, until the rows have been there again', async () => {
  const { link, draw, asked } = setup();
  const round = async () => {
    link.lost();
    draw('failed');
    await settle();
    link.reached();
    await settle();
  };
  await round();
  await round();
  assert.equal(asked(), 2);
  await round();
  await round();
  assert.equal(asked(), 2);
  // Refresh is still there. One that fails too changes nothing.
  draw('loading');
  await round();
  assert.equal(asked(), 2);
  draw('loading');
  draw('ready');
  await settle();
  await round();
  await round();
  await round();
  assert.equal(asked(), 4);
});

test('an open cell is left in peace: the rows are read once it closes', async () => {
  const { link, draw, asked } = setup();
  link.lost();
  draw('failed', { row: 'a' });
  await settle();
  link.reached();
  await settle();
  assert.equal(asked(), 0);
  draw('failed');
  await settle();
  assert.equal(asked(), 1);
});

test('waiting goes on when it takes longer than the connection lets it', async () => {
  const waits = [];
  let asked = 0;
  const link = { state: 'unreachable', whenBack: () => new Promise((resolve) => waits.push(resolve)) };
  const again = createReadAgain({ link, refresh: () => { asked += 1; } });
  again.draw({ rows: { state: 'failed', cell: null } });
  await settle();
  waits[0](false);
  await settle();
  assert.equal(asked, 0);
  waits[1](true);
  await settle();
  assert.equal(asked, 1);
});
