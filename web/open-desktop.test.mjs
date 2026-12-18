import test from 'node:test';
import assert from 'node:assert/strict';
import { desktopLink, shouldOfferInstall } from './open-desktop.js';

const ids = { origin: 'https://share.example.org', library: 'lib_1-A', item: '0a1b2c3d-0000-4000-8000-000000000001' };

test('link_encodes_values', () => {
  const link = desktopLink({ ...ids, name: 'a&b #1.xlsx' });
  assert.equal(link, `drivecraft:open?server=${encodeURIComponent(ids.origin)}&library=lib_1-A&item=${ids.item}&name=a%26b%20%231.xlsx`);
  const query = new URLSearchParams(link.slice('drivecraft:open?'.length));
  assert.equal(query.get('name'), 'a&b #1.xlsx');
});

test('link_uses_origin_only', () => {
  const link = desktopLink({ ...ids, origin: 'https://share.example.org:8443/path?x=1#h', name: 'f.txt' });
  const query = new URLSearchParams(link.slice('drivecraft:open?'.length));
  assert.equal(query.get('server'), 'https://share.example.org:8443');
});

test('link_keys_are_the_four_lowercase_ones_once', () => {
  const query = new URLSearchParams(desktopLink({ ...ids, name: 'f.txt' }).slice('drivecraft:open?'.length));
  assert.deepEqual([...query.keys()], ['server', 'library', 'item', 'name']);
});

test('link_is_capped_at_2048_by_shortening_the_name', () => {
  const name = 'é&'.repeat(900) + '.xlsx';
  const link = desktopLink({ ...ids, name });
  assert.ok(link.length <= 2048, String(link.length));
  const query = new URLSearchParams(link.slice('drivecraft:open?'.length));
  assert.equal(query.get('library'), ids.library);
  assert.equal(query.get('item'), ids.item);
  assert.ok(query.get('name').endsWith('.xlsx'));
  assert.ok(query.get('name').length > 10);
});

test('link_rejects_ids_the_parser_would_refuse', () => {
  assert.throws(() => desktopLink({ ...ids, library: 'a b', name: 'f' }));
  assert.throws(() => desktopLink({ ...ids, item: 'x/y', name: 'f' }));
  assert.throws(() => desktopLink({ ...ids, item: 'a'.repeat(101), name: 'f' }));
  assert.throws(() => desktopLink({ ...ids, library: '', name: 'f' }));
  assert.doesNotThrow(() => desktopLink({ ...ids, library: 'a'.repeat(100), name: 'f' }));
});

test('offer_only_without_blur', () => {
  assert.equal(shouldOfferInstall({ blurred: false, hidden: false }), true);
  assert.equal(shouldOfferInstall({ blurred: true, hidden: false }), false);
  assert.equal(shouldOfferInstall({ blurred: false, hidden: true }), false);
  assert.equal(shouldOfferInstall({ blurred: true, hidden: true }), false);
});
