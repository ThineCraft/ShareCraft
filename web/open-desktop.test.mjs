import test from 'node:test';
import assert from 'node:assert/strict';
import { canOpenInDesktop, desktopAvailable, desktopLink, desktopLive, forgetDesktopAnswer, offerFor, openFromClick, openInDesktop, setNotifier, shouldOfferInstall } from './open-desktop.js';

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

test('link_replaces_lone_surrogates', () => {
  const link = desktopLink({ ...ids, name: 'a\uD800b\uDC00c.txt' });
  assert.doesNotThrow(() => decodeURIComponent(link));
  assert.equal(new URLSearchParams(link.slice('drivecraft:open?'.length)).get('name'), 'a\uFFFDb\uFFFDc.txt');
});

test('can_open_checks_both_ids', () => {
  assert.equal(canOpenInDesktop('lib_1', ids.item), true);
  assert.equal(canOpenInDesktop('lib!', ids.item), false);
  assert.equal(canOpenInDesktop('lib', 'it!em'), false);
  assert.equal(canOpenInDesktop('', ids.item), false);
  assert.equal(canOpenInDesktop(undefined, ids.item), false);
});

test('offer_only_in_document_libraries', () => {
  assert.equal(offerFor({ kind: 'document', library: 'lib_1', item: ids.item }), true);
  assert.equal(offerFor({ kind: undefined, library: 'lib_1', item: ids.item }), true, 'a missing kind counts as document');
  assert.equal(offerFor({ kind: null, library: 'lib_1', item: ids.item }), true);
  for (const kind of ['image', 'template', 'asset', 'list']) {
    assert.equal(offerFor({ kind, library: 'lib_1', item: ids.item }), false, kind);
  }
  assert.equal(offerFor({ kind: 'document', library: 'lib!', item: ids.item }), false);
  assert.equal(offerFor({ kind: 'document', library: 'lib_1', item: '' }), false);
});

test('availability_keeps_only_a_real_answer', async () => {
  let clock = 0;
  forgetDesktopAnswer(() => clock);
  const answers = [() => { throw new TypeError('down'); }, () => ({ ok: true, status: 200, json: async () => ({ enabled: true, installer_url: 'https://x.example' }) })];
  let calls = 0;
  globalThis.fetch = async () => answers[Math.min(calls++, 1)]();
  assert.equal(await desktopAvailable(), false); // failed: counts as unavailable
  clock += 30000;
  assert.equal(await desktopAvailable(), true);  // asked again, answered
  assert.equal(await desktopAvailable(), true);  // kept
  assert.equal(calls >= 2, true);
  const after = calls;
  await desktopAvailable();
  assert.equal(calls, after);
  forgetDesktopAnswer();
  delete globalThis.fetch;
});

test('second_open_while_busy_does_nothing', async () => {
  const sets = [];
  setNotifier(() => {});
  globalThis.location = { origin: 'https://share.example.org', set href(v) { sets.push(v); } };
  globalThis.window = { addEventListener() {}, removeEventListener() {} };
  globalThis.document = { hidden: true, addEventListener() {}, removeEventListener() {} };
  const target = { library: 'lib', item: 'doc1', name: 'f.txt', live: false };
  const first = openInDesktop(target, { wait: 30 });
  await openInDesktop(target, { wait: 30 });
  assert.equal(sets.length, 1);
  await first;
  await openInDesktop(target, { wait: 1 }); // free again
  assert.equal(sets.length, 2);
  await openFromClick({ ...target, item: 'bad!' }); // refused, no throw
  assert.equal(sets.length, 2);
  delete globalThis.location; delete globalThis.window; delete globalThis.document;
});
test('availability_asks_once_and_waits_after_a_failure', async () => {
  let clock = 1000;
  forgetDesktopAnswer(() => clock);
  let calls = 0;
  let fail = true;
  globalThis.fetch = async () => {
    calls += 1;
    if (fail) throw new TypeError('down');
    return { ok: true, status: 200, json: async () => ({ enabled: true, installer_url: 'https://x.example' }) };
  };
  const five = await Promise.all([1, 2, 3, 4, 5].map(() => desktopAvailable()));
  assert.deepEqual(five, [false, false, false, false, false]);
  assert.equal(calls, 1);
  assert.equal(await desktopAvailable(), false);
  assert.equal(calls, 1); // within 30 s: not asked again
  clock += 30000;
  fail = false;
  assert.equal(await desktopAvailable(), true);
  assert.equal(calls, 2);
  forgetDesktopAnswer();
  delete globalThis.fetch;
});
test('gridcraft_kind_opens_without_live_warning', () => {
  assert.equal(desktopLive('gridcraft', true), false);
  assert.equal(desktopLive('gridcraft', false), false);
});

test('wordcraft_opens_without_live_warning', () => {
  assert.equal(desktopLive('wordcraft', true), false);
  assert.equal(desktopLive('wordcraft', false), false);
});

test('pdfcraft_opens_without_live_warning', () => {
  assert.equal(desktopLive('pdfcraft', true), false);
  assert.equal(desktopLive('pdfcraft', false), false);
});

test('solidcraft_still_warns_when_live', () => {
  assert.equal(desktopLive('solidcraft', true), true);
  assert.equal(desktopLive('solidcraft', false), false);
  assert.equal(desktopLive(undefined, true), true);
});
