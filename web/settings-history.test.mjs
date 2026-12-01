import test from 'node:test';
import assert from 'node:assert/strict';
import { changedLine, lastChanges, SETTING_SECTIONS } from './settings-history.js';

const change = (key, at, name) => ({ kind: 'setting.changed', at, actor: name ? { id: name, name } : null, detail: { key } });
const NOW = Date.parse('2026-12-01T12:00:00Z');

test('lastChanges keeps the newest change of each key, whatever the order', () => {
  const changes = lastChanges([
    change('anyone_links', '2026-11-20T10:00:00Z', 'Bob'),
    change('anyone_links', '2026-11-28T10:00:00Z', 'Ann'),
    change('anyone_links', '2026-11-25T10:00:00Z', 'Cy'),
    { kind: 'brand.changed', at: '2026-11-30T10:00:00Z', detail: { key: 'anyone_links' } },
    change('blocked_file_types', '2026-11-30T11:00:00Z', null),
  ]);
  assert.deepEqual(changes.get('anyone_links'), { who: 'Ann', at: '2026-11-28T10:00:00Z' });
  assert.equal(changes.get('blocked_file_types').who, 'someone');
  assert.equal(changes.size, 2);
});

test('changedLine names the newest change among a heading’s keys, or nothing', () => {
  const changes = lastChanges([change('anyone_links', '2026-11-28T12:00:00Z', 'Ann'), change('anyone_link_max_days', '2026-11-30T12:00:00Z', 'Bob')]);
  assert.equal(changedLine(changes, ['anyone_links', 'anyone_link_max_days'], NOW), 'Last changed by Bob yesterday');
  assert.equal(changedLine(changes, ['default_language'], NOW), '');
});

test('every heading has its own keys', () => {
  const keys = SETTING_SECTIONS.flatMap((section) => section.keys);
  assert.equal(new Set(keys).size, keys.length);
});