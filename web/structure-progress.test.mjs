import test from 'node:test';
import assert from 'node:assert/strict';
import { flaggedChipText, progressText, structureStatusText } from './structure-progress.js';

test('progress_text', () => {
  assert.equal(
    progressText([{ column: 'c', name: 'Amount', state: 'copying', copied: 340000, total: 1000000 }]),
    'Converting Amount: 340,000 of 1,000,000',
  );
  assert.equal(
    progressText([
      { column: 'c', name: 'Amount', state: 'copying', copied: 0, total: 10 },
      { column: 'd', name: 'Due', state: 'indexing', copied: 10, total: 10 },
    ]),
    'Converting Amount: 0 of 10. Preparing the new column Due.',
  );
  assert.equal(progressText([{ column: 'c', name: 'Amount', state: 'switching', copied: 5, total: 5 }]), 'Switching Amount to its new kind.');
  assert.equal(progressText([{ column: 'c', name: null, state: 'dropping', copied: 5, total: 5 }]), 'Tidying up a column.');
  assert.equal(progressText([{ column: 'c', name: 'Amount', state: 'failed', copied: 5, total: 9 }]), 'Converting Amount stopped. An administrator can try again from the type.');
  assert.equal(progressText([]), '');
  assert.equal(progressText(undefined), '');
});

test('a copy with nothing to copy shows no progress', () => {
  assert.equal(progressText([{ column: 'c', name: 'PO number', state: 'copying', copied: 0, total: 0 }]), '');
  assert.equal(
    progressText([
      { column: 'c', name: 'PO number', state: 'copying', copied: 0, total: 0 },
      { column: 'd', name: 'Due', state: 'indexing', copied: 10, total: 10 },
    ]),
    'Preparing the new column Due.',
  );
  assert.equal(structureStatusText({ pending: false, migrations: [{ name: 'A', state: 'copying', copied: 0, total: 0 }] }), '');
});

test('the structure notice falls back to the plain text', () => {
  assert.equal(structureStatusText({ pending: true, migrations: [] }), 'Updating structure');
  assert.equal(structureStatusText({ pending: false, migrations: [] }), '');
  assert.equal(
    structureStatusText({ pending: false, migrations: [{ name: 'Amount', state: 'copying', copied: 1, total: 2 }] }),
    'Converting Amount: 1 of 2',
  );
});

test('the chip counts the items that need correcting', () => {
  assert.equal(flaggedChipText(0), '');
  assert.equal(flaggedChipText(12), 'Needs correcting (12)');
  assert.equal(flaggedChipText(1200), 'Needs correcting (1,200)');
});
