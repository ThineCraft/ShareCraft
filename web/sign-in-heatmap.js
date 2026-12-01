// When people sign in: a week-by-hour heatmap of the last 30 days (GET
// /api/admin/sign-in-hours), shown above the Activity log's Sign-ins view. Each cell is one
// hour of one weekday, darker for more sign-ins, in the organisation's time zone. Refused
// sign-ins are counted apart, so an attack at 3 a.m. stands out. The geometry is pure, tested.

/** Weekdays as the server numbers them (ISO: 1 Monday … 7 Sunday), in the order shown. */
export const WEEKDAYS = Object.freeze([1, 2, 3, 4, 5, 6, 7]);

/** How many shades a cell can take (0 is empty). */
export const LEVELS = 4;

/**
 * The grid of `rows` (`[{ dow, hour, sign_ins, failed }]`): `cells[dowIndex][hour]` each
 * `{ dow, hour, sign_ins, failed, level }`, `level` 0 for none, else 1 to LEVELS by its share
 * of the busiest hour. `max` is that busiest hour's count.
 */
export function heatGrid(rows) {
  const cells = WEEKDAYS.map((dow) => Array.from({ length: 24 }, (_, hour) => ({ dow, hour, sign_ins: 0, failed: 0, level: 0 })));
  for (const row of Array.isArray(rows) ? rows : []) {
    const day = WEEKDAYS.indexOf(Number(row.dow));
    const hour = Number(row.hour);
    if (day < 0 || !(hour >= 0 && hour < 24)) continue;
    cells[day][hour].sign_ins += Number(row.sign_ins) || 0;
    cells[day][hour].failed += Number(row.failed) || 0;
  }
  const max = Math.max(0, ...cells.flat().map((cell) => cell.sign_ins));
  for (const cell of cells.flat()) cell.level = cell.sign_ins === 0 || max === 0 ? 0 : Math.max(1, Math.ceil((cell.sign_ins / max) * LEVELS));
  return { cells, max };
}

/** The busiest hour of the grid in words: "Busiest: Tuesday 09:00 to 10:00 (12 sign-ins)", or ''. */
export function busiestText(grid, dayNames) {
  let best = null;
  for (const cell of grid.cells.flat()) if (cell.sign_ins > 0 && (!best || cell.sign_ins > best.sign_ins)) best = cell;
  if (!best) return '';
  const pad = (n) => String(n).padStart(2, '0');
  return `Busiest: ${dayNames[WEEKDAYS.indexOf(best.dow)]} ${pad(best.hour)}:00 to ${pad((best.hour + 1) % 24)}:00 (${best.sign_ins} sign-in${best.sign_ins === 1 ? '' : 's'})`;
}

// ---- drawing (needs a page) ----

/**
 * Draws the heatmap of `data` (the route's answer: `{ time_zone, days, hours }`) into
 * `container`: a table, so it reads as a grid to everyone; each cell's shade says how busy the
 * hour is and its text (hidden, and in the hover title) says how many. A refused sign-in marks
 * its cell with a dot.
 */
export function drawHeatmap(container, data, { dayNames, shortNames, h }) {
  const grid = heatGrid(data?.hours);
  const pad = (n) => String(n).padStart(2, '0');
  const head = h('tr', {}, h('th', { scope: 'col' }, h('span', { class: 'visually-hidden' }, 'Day')),
    ...Array.from({ length: 24 }, (_, hour) => h('th', { scope: 'col', class: hour % 6 === 0 ? 'heat-hour' : 'heat-hour quiet' }, hour % 6 === 0 ? pad(hour) : h('span', { class: 'visually-hidden' }, pad(hour)))));
  const rows = grid.cells.map((day, index) => h('tr', {},
    h('th', { scope: 'row' }, h('span', { 'aria-hidden': 'true' }, shortNames[index]), h('span', { class: 'visually-hidden' }, dayNames[index])),
    ...day.map((cell) => {
      const words = `${dayNames[index]} ${pad(cell.hour)}:00: ${cell.sign_ins} sign-in${cell.sign_ins === 1 ? '' : 's'}${cell.failed ? `, ${cell.failed} refused` : ''}`;
      return h('td', { class: `heat l${cell.level}${cell.failed ? ' refused' : ''}`, title: words }, h('span', { class: 'visually-hidden' }, words));
    })));
  const table = h('table', { class: 'heatmap' }, h('caption', { class: 'visually-hidden' }, `Sign-ins by weekday and hour, last ${data?.days ?? 30} days`), h('thead', {}, head), h('tbody', {}, ...rows));
  const legend = h('p', { class: 'heat-legend meta' },
    h('span', {}, 'Fewer'), ...Array.from({ length: LEVELS + 1 }, (_, level) => h('span', { class: `heat l${level}`, 'aria-hidden': 'true' })), h('span', {}, 'More'),
    h('span', { class: 'heat refused legend-refused', 'aria-hidden': 'true' }), h('span', {}, 'Refused sign-ins'));
  container.replaceChildren(
    h('p', { class: 'meta' }, `${busiestText(grid, dayNames) ? `${busiestText(grid, dayNames)}.` : 'No sign-ins yet.'} Times are in ${data?.time_zone ?? 'UTC'}.`),
    h('div', { class: 'scroll' }, table),
    legend,
  );
}