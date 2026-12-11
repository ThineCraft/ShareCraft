import test from 'node:test';
import assert from 'node:assert/strict';
import { dateTimeInput, dateTimeValue, formatValue, parseInput, shownText } from './list-values.js';

const column = (kind) => ({ id: 'column-1', name: 'Value', kind });

test('currency formats with its code and decimals', () => {
  const money = column({ kind: 'currency', code: 'USD', decimals: 2 });

  assert.equal(formatValue(money, '1234.5', 'en-US', 'UTC'), 'USD\u00a01,234.50');
});

test('bad currency metadata falls back to the plain number and code', () => {
  const money = column({ kind: 'currency', code: 'US', decimals: 2 });
  assert.equal(formatValue(money, '12.50', 'en-US', 'UTC'), '12.50 US');
});

test('shownText reads person and lookup display objects', () => {
  assert.equal(shownText({ id: 'a', name: 'Ann' }), 'Ann');
  assert.equal(shownText({ id: 'b', shown: 'Desk' }), 'Desk');
  assert.equal(shownText([{ name: 'Ann' }, { shown: 'Desk' }]), 'Ann, Desk');
});

test('parseInput refuses 2026-02-30', () => {
  const date = column({ kind: 'date', time: false });

  assert.deepEqual(parseInput(date, '2026-02-30'), { ok: false, reason: 'Enter a real date as YYYY-MM-DD.' });
});

test('date-and-time uses the given time zone', () => {
  const dateTime = column({ kind: 'date', time: true });

  assert.equal(formatValue(dateTime, '2026-01-15T12:30:00Z', 'en-US', 'America/New_York'), 'Jan 15, 2026, 7:30 AM');
});

test('wall_clock_in_zone_round_trips', () => {
  const stored = '2026-01-15T12:30:45Z';

  const wallClock = dateTimeInput(stored, 'America/New_York');

  assert.equal(wallClock, '2026-01-15T07:30:45');
  assert.equal(dateTimeValue(wallClock, 'America/New_York'), stored);
});

test('london_vs_new_york', () => {
  const stored = '2026-01-15T12:30:45Z';

  assert.equal(dateTimeInput(stored, 'Europe/London'), '2026-01-15T12:30:45');
  assert.equal(dateTimeInput(stored, 'America/New_York'), '2026-01-15T07:30:45');
  assert.equal(dateTimeValue('2026-01-15T12:30:45', 'Europe/London'), '2026-01-15T12:30:45Z');
  assert.equal(dateTimeValue('2026-01-15T12:30:45', 'America/New_York'), '2026-01-15T17:30:45Z');
});

test('dst_gap_and_overlap_are_handled_deterministically', () => {
  assert.equal(dateTimeValue('2026-03-08T02:30:00', 'America/New_York'), '2026-03-08T07:30:00Z');
  assert.equal(dateTimeValue('2026-11-01T01:30:00', 'America/New_York'), '2026-11-01T05:30:00Z');
});

test('choice outside the list is refused', () => {
  const choice = column({
    kind: 'choice',
    choices: [{ value: 'Draft', colour: null }, { value: 'Sent', colour: '#224488' }],
    multiple: false,
  });

  assert.deepEqual(parseInput(choice, 'Paid'), { ok: false, reason: 'Choose a value from the list.' });
});

test('formatValue covers the non-date kinds', () => {
  assert.equal(formatValue(column({ kind: 'text', multiline: false, max_length: 255 }), 'Chair', 'en-US', 'UTC'), 'Chair');
  assert.equal(formatValue(column({ kind: 'number', decimals: 1, min: null, max: null }), 12.5, 'en-US', 'UTC'), '12.5');
  assert.equal(formatValue(column({ kind: 'yes_no', default: false }), true, 'en-US', 'UTC'), 'Yes');
  assert.equal(formatValue(column({ kind: 'choice', choices: [], multiple: true }), ['One', 'Two'], 'en-US', 'UTC'), 'One, Two');
  assert.equal(formatValue(column({ kind: 'person', multiple: true, groups: false }), [{ id: 'a', name: 'Ann' }, { id: 'b', name: 'Bo' }], 'en-US', 'UTC'), 'Ann, Bo');
  assert.equal(formatValue(column({ kind: 'lookup', list: 'list', shown: 'title' }), { id: 'i', list: 'list', shown: 'Chair' }, 'en-US', 'UTC'), 'Chair');
  assert.equal(formatValue(column({ kind: 'text', multiline: false, max_length: 255 }), null, 'en-US', 'UTC'), '');
});

test('parseInput validates configured scalar kinds', () => {
  assert.deepEqual(parseInput(column({ kind: 'text', multiline: false, max_length: 5 }), 'Chair'), { ok: true, value: 'Chair' });
  assert.equal(parseInput(column({ kind: 'text', multiline: false, max_length: 4 }), 'Chair').ok, false);
  assert.deepEqual(parseInput(column({ kind: 'number', decimals: 2, min: '1', max: '10' }), '3.25'), { ok: true, value: '3.25' });
  assert.deepEqual(parseInput(column({ kind: 'currency', code: 'USD', decimals: 2 }), '001.20'), { ok: true, value: '1.20' });
  assert.equal(parseInput(column({ kind: 'currency', code: 'USD', decimals: 2 }), '1.234').ok, false);
  assert.deepEqual(parseInput(column({ kind: 'yes_no', default: false }), 'yes'), { ok: true, value: true });
  assert.deepEqual(parseInput(column({ kind: 'date', time: false }), ''), { ok: true, value: null });
});

test('parseInput keeps 9007199254740993 exact', () => {
  const number = column({ kind: 'number', decimals: null, min: '9007199254740993', max: null });

  assert.deepEqual(parseInput(number, '9007199254740993'), { ok: true, value: '9007199254740993' });
  assert.deepEqual(
    parseInput(number, '9007199254740992'),
    { ok: false, reason: 'Enter 9007199254740993 or more.' },
  );
});

test('parseInput turns +5 and 007 into 5 and 7', () => {
  const number = column({ kind: 'number', decimals: null, min: null, max: null });

  assert.deepEqual(parseInput(number, '+5'), { ok: true, value: '5' });
  assert.deepEqual(parseInput(number, '007'), { ok: true, value: '7' });
});

test('emoji count as one character', () => {
  const text = column({ kind: 'text', multiline: false, max_length: 1 });

  assert.deepEqual(parseInput(text, '🪑'), { ok: true, value: '🪑' });
});
