import test from 'node:test';
import assert from 'node:assert/strict';
import {
  choiceProblem,
  choiceRenames,
  kindChangeConfirmText,
  progressLines,
  saveColumnChange,
  usageText,
} from './types-ui.js';
import { addGroup, emptyType, setGroupRepeating } from './type-model.js';

const amount = {
  id: 'col-amount',
  name: 'Amount',
  kind: { kind: 'choice', choices: [{ value: 'Low', colour: null }, { value: 'High', colour: '#b42318' }], multiple: false },
};
const details = { name: 'Amount', description: '', group: '' };

// A request double that answers by route and remembers what it was asked.
function fakeRequest(answers) {
  const calls = [];
  const request = async (method, path, body) => {
    calls.push({ method, path, body });
    return answers[`${method} ${path}`] ?? { ok: false, error: 'not_found', data: null };
  };
  return { request, calls };
}

test('choice_renames_are_recorded', () => {
  const original = ['Low', 'Medium', 'High'];
  const rows = [
    { from: 'High', value: 'High' }, // moved up: nothing recorded
    { from: 'Low', value: 'Small' }, // renamed
    { from: null, value: 'Huge' }, // added now
    // Medium was removed
  ];
  assert.deepEqual(choiceRenames(original, rows), { Low: 'Small', Medium: null });
  assert.deepEqual(choiceRenames(original, original.map((value) => ({ from: value, value }))), {});
  // Two choices swapping names are two renames.
  assert.deepEqual(choiceRenames(['A', 'B'], [{ from: 'A', value: 'B' }, { from: 'B', value: 'A' }]), { A: 'B', B: 'A' });

  // A new row typed with a removed choice's value is that choice again: not removed.
  assert.deepEqual(choiceRenames(['A', 'B'], [{ from: 'A', value: 'A' }, { from: null, value: 'B' }]), {});

  assert.equal(choiceProblem([]), 'Give at least one choice.');
  assert.equal(choiceProblem([{ value: '' }]), 'A choice cannot be empty.');
  assert.match(choiceProblem([{ value: 'A' }, { value: 'A' }]), /appears twice/);
  assert.equal(choiceProblem([{ value: 'A' }, { value: 'B' }]), '');
});

test('in_place_edit_sends_patch_without_confirm', async () => {
  const confirm = async () => assert.fail('an in-place edit must not ask');
  // Only the name changes: no check at all.
  let fake = fakeRequest({ 'PATCH /columns/col-amount': { ok: true, data: { id: 'col-amount' } } });
  let result = await saveColumnChange({ request: fake.request, column: amount, details: { ...details, name: 'Size' }, kind: amount.kind, confirm });
  assert.equal(result.ok, true);
  assert.equal(result.replaced, false);
  assert.deepEqual(fake.calls.map((call) => `${call.method} ${call.path}`), ['PATCH /columns/col-amount']);
  assert.deepEqual(fake.calls[0].body, { ...details, name: 'Size' });

  // A new colour is checked, found to be in place, and patched without a question.
  const recoloured = { ...amount.kind, choices: [{ value: 'Low', colour: '#067647' }, amount.kind.choices[1]] };
  fake = fakeRequest({
    'POST /columns/col-amount/check': { ok: true, data: { in_place: true, types: 0, lists: 0, items: 0, unconvertible: 0, counted: true, sample: [] } },
    'PATCH /columns/col-amount': { ok: true, data: { id: 'col-amount' } },
  });
  result = await saveColumnChange({ request: fake.request, column: amount, details, kind: recoloured, confirm });
  assert.equal(result.ok, true);
  assert.deepEqual(fake.calls.map((call) => call.method), ['POST', 'PATCH']);
  assert.deepEqual(fake.calls[1].body.kind, recoloured);
  assert.equal('choice_renames' in fake.calls[1].body, false);
});

test('kind_change_confirms_with_counts', async () => {
  const check = { in_place: false, types: 3, lists: 7, items: 120, unconvertible: 4, counted: true, sample: [] };
  assert.equal(
    kindChangeConfirmText('Amount', check),
    'This makes a new column that replaces Amount in 3 types (7 lists, 120 items). 4 values will not convert and will be flagged.',
  );
  assert.match(kindChangeConfirmText('Amount', { ...check, types: 1, lists: 1, items: 1, unconvertible: 1 }), /in 1 type \(1 list, 1 item\)\. 1 value will not convert/);
  assert.match(kindChangeConfirmText('Amount', { ...check, unconvertible: 0 }), /Every value will convert\.$/);
  assert.match(kindChangeConfirmText('Amount', { ...check, counted: false }), /At least 4 values.*not counted/);

  const asked = [];
  const confirm = async (text) => { asked.push(text); return true; };
  const kind = { kind: 'text', multiline: false, max_length: 255 };
  const renames = { Low: 'Small', High: null };
  const fake = fakeRequest({
    'POST /columns/col-amount/check': { ok: true, data: check },
    'PATCH /columns/col-amount': { ok: true, data: { column: { id: 'new' }, replaced: 'col-amount', job: 'job-1', jobs: ['job-1'] } },
  });
  const result = await saveColumnChange({ request: fake.request, column: amount, details, kind, renames, confirm });
  assert.equal(asked.length, 1);
  assert.equal(result.ok, true);
  assert.equal(result.replaced, true);
  assert.deepEqual(fake.calls[0].body, { kind, choice_renames: renames });
  assert.deepEqual(fake.calls[1].body, { ...details, kind, choice_renames: renames });

  // Declining the question saves nothing.
  const declined = fakeRequest({ 'POST /columns/col-amount/check': { ok: true, data: check } });
  const refusal = await saveColumnChange({ request: declined.request, column: amount, details, kind, confirm: async () => false });
  assert.deepEqual(refusal, { ok: false, cancelled: true });
  assert.deepEqual(declined.calls.map((call) => call.method), ['POST']);

  // A kind with no conversion is the server's refusal, passed on.
  const none = fakeRequest({ 'POST /columns/col-amount/check': { ok: false, error: 'no_conversion', data: null } });
  const failed = await saveColumnChange({ request: none.request, column: amount, details, kind, confirm });
  assert.equal(failed.ok, false);
  assert.equal(failed.error, 'no_conversion');
});

test('progress_lines', () => {
  assert.equal(usageText({ lists: 3, items: 10 }), 'Used by 3 lists');
  assert.equal(usageText({ lists: 1, items: 1 }), 'Used by 1 list');
  assert.equal(usageText(null), '');

  const progress = {
    job: 'job-1',
    type_version: 4,
    done: 4,
    of: 8,
    lists: [
      { id: 'l1', name: 'Orders', state: 'done', copied: 10, total: 10, error: null },
      { id: 'l2', name: 'Quotes', state: 'running', copied: 50, total: 1200, error: null },
      { id: 'l3', name: 'Returns', state: 'failed', copied: 0, total: 5, error: 'lock timeout' },
      { id: 'l4', name: 'Leads', state: 'waiting', copied: 0, total: 0, error: null },
    ],
  };
  const shown = progressLines(progress);
  assert.equal(shown.header, '4 of 8 lists updated');
  assert.deepEqual(shown.lines.map((line) => line.text), [
    'Orders: updated',
    'Quotes: updating, 50 of 1,200 items',
    'Returns: failed: lock timeout',
    'Leads: waiting',
    '4 more lists you cannot see',
  ]);
  assert.deepEqual(shown.lines.map((line) => line.failed), [false, false, true, false, false]);
  assert.equal(shown.active, true);
  assert.equal(shown.lines[2].name, 'Returns');

  // Nothing to say before an update, or once it finished.
  assert.equal(progressLines({ job: null, done: 0, of: 0, lists: [] }), null);
  assert.equal(progressLines({ ...progress, done: 8 }), null);
  // Only a failed list left: shown, but not active.
  const stuck = progressLines({ ...progress, lists: [progress.lists[2]], of: 1, done: 0 });
  assert.equal(stuck.active, false);
  // Lists the person cannot see may still be running: counted, so polling goes on.
  assert.equal(progressLines({ ...progress, lists: [progress.lists[2]], of: 3, done: 1 }).active, true);
  assert.equal(stuck.header, '0 of 1 list updated');
});

test('a group can be switched between single and repeating', () => {
  const type = addGroup(emptyType('org'), null, 'Lines', false);
  const id = type.groups[0].id;
  assert.equal(setGroupRepeating(type, id, true).groups[0].repeating, true);
  assert.equal(type.groups[0].repeating, false);
  assert.equal(setGroupRepeating(setGroupRepeating(type, id, true), id, false).groups[0].repeating, false);
});
