import test from 'node:test';
import assert from 'node:assert/strict';
import { busiestText, heatGrid, LEVELS, WEEKDAYS } from './sign-in-heatmap.js';

const NAMES = ['Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday', 'Sunday'];

test('heatGrid: 7 by 24, levels by share of the busiest hour, refusals kept apart', () => {
  const grid = heatGrid([
    { dow: 2, hour: 9, sign_ins: 12, failed: 0 },
    { dow: 2, hour: 10, sign_ins: 3, failed: 1 },
    { dow: 7, hour: 3, sign_ins: 0, failed: 9 },
    { dow: 9, hour: 3, sign_ins: 5, failed: 0 },
    { dow: 1, hour: 24, sign_ins: 5, failed: 0 },
  ]);
  assert.equal(grid.cells.length, WEEKDAYS.length);
  assert.ok(grid.cells.every((day) => day.length === 24));
  assert.equal(grid.max, 12);
  assert.equal(grid.cells[1][9].level, LEVELS);
  assert.equal(grid.cells[1][10].level, 1);
  assert.equal(grid.cells[6][3].level, 0);
  assert.equal(grid.cells[6][3].failed, 9);
  assert.equal(grid.cells[0][0].level, 0);
  assert.equal(busiestText(grid, NAMES), 'Busiest: Tuesday 09:00 to 10:00 (12 sign-ins)');
  assert.equal(busiestText(heatGrid([]), NAMES), '');
});