import test from 'node:test';
import assert from 'node:assert/strict';
import { countsText, defaultTypeName, saveDialogModel, sampleRows } from './structure-save.js';

const check = (patch = {}) => ({
  type: { id: 't', name: 'Invoices', level: 'org', version: 3, lists: 3, items: 1200, can_update: true, reason: null },
  conversions: [{
    column: 'c1', name: 'Amount', from: 'text', to: 'currency', unconvertible: 4, counted: true,
    sample: [{ item: 'i1', list: 'l1', title: 'Chair', value: 'n/a' }],
  }],
  rules: [],
  no_conversion: [],
  ...patch,
});

test('save_dialog_counts_text', () => {
  assert.equal(countsText(check()), '3 lists and 1,200 items use it. 4 values in Amount will not convert.');
  assert.equal(
    countsText(check({ type: { ...check().type, lists: 1, items: 1 }, conversions: [{ ...check().conversions[0], unconvertible: 1 }] })),
    '1 list and 1 item use it. 1 value in Amount will not convert.',
  );
  // Nothing breaks: only the usage is told.
  assert.equal(countsText(check({ conversions: [] })), '3 lists and 1,200 items use it.');
  // A count that stopped at the limit says so.
  assert.match(
    countsText(check({ conversions: [{ ...check().conversions[0], unconvertible: 9, counted: false }] })),
    /At least 9 values in Amount will not convert\. The rest were not counted\.$/,
  );
  assert.match(
    countsText(check({
      conversions: [],
      rules: [
        { column: 'c2', name: 'Code', rule: 'required', breaking: 2, counted: true, sample: [] },
        { column: 'c3', name: 'Ref', rule: 'unique', breaking: 1, counted: true, sample: [] },
      ],
    })),
    /2 items have no value in Code, which would be required\. 1 item repeats a value in Ref\.$/,
  );
});

test('save_dialog_counts_text_for_groups_made_single', () => {
  const groups = (patch) => [{ group: 'g1', name: 'Details', extra: 2, counted: true, sample: [], ...patch }];
  assert.match(
    countsText(check({ conversions: [], groups: groups({}) })),
    /2 items have more than one entry in Details; only the first stays, and the others are flagged\.$/,
  );
  assert.match(
    countsText(check({ conversions: [], groups: groups({ extra: 1 }) })),
    /1 item has more than one entry in Details; /,
  );
  assert.match(
    countsText(check({ conversions: [], groups: groups({ counted: false }) })),
    /^3 lists and 1,200 items use it\. At least 2 items have more than one entry in Details;.* The rest were not counted\.$/,
  );
  assert.equal(countsText(check({ conversions: [], groups: groups({ extra: 0 }) })), '3 lists and 1,200 items use it.');
  assert.deepEqual(
    sampleRows(check({ conversions: [], groups: groups({ sample: [{ item: 'i2', list: 'l1', title: 'Desk', value: 3 }] }) })),
    [{ list: 'l1', item: 'i2', title: 'Desk', column: 'Details', value: 3 }],
  );
});

test('save_dialog_greys_update_with_reason', () => {
  const open = saveDialogModel(check(), { siteName: 'Sales' });
  assert.equal(open.newType.name, 'Invoices (Sales)');
  assert.equal(open.update.disabled, false);
  assert.equal(open.update.reason, null);
  assert.equal(open.update.label, 'Update the type ‘Invoices’');
  const greyed = saveDialogModel(
    check({ type: { ...check().type, can_update: false, reason: 'Only an administrator can change organisation types.' } }),
    { siteName: 'Sales' },
  );
  assert.equal(greyed.update.disabled, true);
  assert.equal(greyed.update.reason, 'Only an administrator can change organisation types.');
  assert.equal(greyed.newType.disabled, false);
});

test('the default name and the samples', () => {
  assert.equal(defaultTypeName('Invoices', 'Sales'), 'Invoices (Sales)');
  assert.equal(defaultTypeName('Invoices', ''), 'Invoices (copy)');
  const rows = sampleRows(check());
  assert.deepEqual(rows, [{ list: 'l1', item: 'i1', title: 'Chair', column: 'Amount', value: 'n/a' }]);
  assert.equal(sampleRows(check({ conversions: [] })).length, 0);
});
