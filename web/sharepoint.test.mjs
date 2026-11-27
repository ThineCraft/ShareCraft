import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import {
  APPROVE_AGAIN_NOTE,
  CONNECT_SENTENCE,
  SETUP_STEPS,
  SETUP_WARNING,
  checkText,
  connectedText,
  expiryOf,
  graphExplorerRequest,
  libraryRows,
  microsoftErrorText,
  needsGrant,
  secretLine,
  sharePointFileNote,
  sharePointHiddenLines,
  sharePointSummary,
  siteNameOf,
  tenantRows,
  validClientId,
  withdrawQuestion,
} from './sharepoint.js';
import { sourceAccess, sourceName, sourceSummary, unavailableText } from './source-panel.js';

const CLIENT = '11111111-2222-3333-4444-555555555555';
const SITE = 'contoso.sharepoint.com,aaaa,bbbb';

test('the setup help is a numbered list of five steps and a warning about inheritance', () => {
  assert.equal(SETUP_STEPS.length, 5);
  assert.match(SETUP_STEPS[0], /single tenant/);
  assert.match(SETUP_STEPS[1], /Sites\.Selected/);
  assert.match(SETUP_STEPS[2], /admin consent/);
  assert.match(SETUP_STEPS[3], /client secret/);
  assert.match(SETUP_STEPS[4], /request/);
  assert.match(SETUP_WARNING, /inheritance/);
});

test('the connect sentence and the approve-again sentence are the exact copy', () => {
  assert.equal(
    CONNECT_SENTENCE,
    'Everyone you give access to this library in ShareCraft can read its files, whatever SharePoint allows them. Folders with their own SharePoint permissions are left out.',
  );
  assert.match(APPROVE_AGAIN_NOTE, /does not reconnect a library that was disconnected/);
  assert.match(APPROVE_AGAIN_NOTE, /Reconnect it from the site/);
});

test('the Graph Explorer request holds the site id and client id and nothing secret', () => {
  const text = graphExplorerRequest(SITE, CLIENT);
  assert.match(text, new RegExp(`^POST https://graph\\.microsoft\\.com/v1\\.0/sites/${SITE.replaceAll('.', '\\.')}/permissions\\n`));
  assert.ok(text.includes(CLIENT));
  const body = JSON.parse(text.slice(text.indexOf('{')));
  assert.deepEqual(body.roles, ['read']);
  assert.equal(body.grantedToIdentities[0].application.id, CLIENT);
  assert.doesNotMatch(text, /secret|password|token/i);
});

test('a client id and an end date are checked', () => {
  assert.ok(validClientId(CLIENT));
  assert.ok(!validClientId('not-a-guid'));
  assert.equal(expiryOf(''), '');
  assert.equal(expiryOf('2027-01-31'), '2027-01-31');
  assert.equal(expiryOf('31/01/2027'), null);
  assert.equal(expiryOf('2027-13-45'), null);
});

test('a tenant row shows the secret only as set, with its end, never a value', () => {
  const rows = tenantRows([
    { id: 'a', name: 'Contoso', host: 'contoso.sharepoint.com', client_id: CLIENT, secret_set: true, secret_expires: '2027-01-31', secret_warning: null, libraries_using: 2, client_secret: 'hunter2' },
  ]);
  assert.equal(rows.length, 1);
  assert.equal(rows[0].secret, 'Set. Expires 2027-01-31');
  assert.equal(rows[0].libraries, 2);
  assert.ok(!JSON.stringify(rows).includes('hunter2'));
  assert.equal(secretLine({ secret_set: true, secret_expires: null }), 'Set. No end date recorded');
  assert.equal(secretLine({ secret_set: false }), 'Not set');
  assert.deepEqual(tenantRows(undefined), []);
});

test('approved library rows carry the name, site and connected libraries', () => {
  const rows = libraryRows([
    { id: 'l1', name: 'Documents', site_id: SITE, address: 'https://x', tenant_name: 'Contoso', connected: [{ id: 'n1', name: 'Policies' }, { id: 'n2', name: 'Forms' }] },
    { id: 'l2', name: 'Archive', site_id: SITE, connected: [] },
  ]);
  assert.equal(rows.length, 2);
  assert.equal(connectedText(rows[0].connected), 'Policies, Forms');
  assert.equal(connectedText(rows[1].connected), 'None');
  assert.deepEqual(libraryRows(undefined), []);
  // The site is shown by name, never by Graph's key (host, site guid, web guid).
  const named = libraryRows([{ id: 'l3', name: 'Docs', site_id: SITE, address: 'https://contoso.sharepoint.com/sites/Finance%20Team/Shared%20Documents' }]);
  assert.equal(named[0].site, 'Finance Team');
  assert.ok(!named[0].site.includes(','));
  assert.equal(named[0].siteKey, SITE);
  assert.equal(siteNameOf('https://contoso.sharepoint.com/Shared%20Documents'), 'contoso.sharepoint.com');
  assert.equal(siteNameOf('nonsense'), '');
  assert.equal(rows[1].site, 'A SharePoint site');
});

test('withdrawing says how many libraries stop', () => {
  assert.match(withdrawQuestion('Documents', []), /^Stop approving Documents\? Nothing in SharePoint is changed\.$/);
  assert.match(withdrawQuestion('Documents', [{}]), /1 library reads from it/);
  assert.match(withdrawQuestion('Documents', [{}, {}]), /2 libraries read from it/);
});

test('refusals use the server sentence, or one of our own', () => {
  assert.match(microsoftErrorText('invalid_request'), /\(client\) id/);
  assert.match(microsoftErrorText('secret_store_unavailable'), /secret store/);
  assert.equal(microsoftErrorText('tenant_sign_in_failed', { message: 'Check the id.' }), 'Check the id.');
  assert.equal(microsoftErrorText('nonsense', {}), '');
});

test('a check says what it found, and a missing grant shows the request', () => {
  assert.equal(checkText({ ok: true, message: 'ShareCraft can read this library.' }), 'ShareCraft can read this library.');
  assert.equal(checkText({ ok: false }), 'ShareCraft cannot read this library.');
  assert.ok(needsGrant({ ok: false, reason: 'not_granted', site_id: SITE, client_id: CLIENT }));
  assert.ok(needsGrant({ error: 'library_not_granted', site_id: SITE, client_id: CLIENT }));
  assert.ok(!needsGrant({ ok: false, reason: 'gone' }));
  assert.ok(!needsGrant({ ok: true, reason: 'ok' }));
  assert.ok(!needsGrant(null));
});

test('hidden counts are said in plain words and zero counts are left out', () => {
  const lines = sharePointHiddenLines({ restricted: 3, packages: 1, flagged: 0, system: 2, size: 1, links: 5 });
  assert.deepEqual(lines, [
    '3 files in folders with their own SharePoint permissions',
    '1 notebook or other package',
    '2 temporary lock files',
    '1 file that is too large',
  ]);
  assert.deepEqual(sharePointHiddenLines(null), []);
});

test('the source summary follows the state', () => {
  const ok = sharePointSummary({ state: 'ok', library_name: 'Documents' }, '2 minutes ago');
  assert.equal(ok.tone, 'ok');
  assert.match(ok.headline, /Documents/);
  assert.match(ok.detail, /Checked 2 minutes ago/);
  assert.equal(sharePointSummary({ state: 'syncing' }).tone, 'working');
  assert.equal(sharePointSummary({ state: 'failed', last_error: '' }).tone, 'attention');
  assert.match(sharePointSummary({ state: 'ok', approved: false }).headline, /no longer approved/);
});

test('a stopped library says the server\'s own reason', () => {
  const stopped = (last_error) => sharePointSummary({ state: 'not_connected', last_error });
  const reasons = [
    'ShareCraft could not sign in to Microsoft 365. An administrator can check the app\'s secret.',
    'ShareCraft is no longer allowed to read this SharePoint site.',
    'The SharePoint folder this library shows is gone. A library owner can connect it again.',
    'This SharePoint library is no longer approved for ShareCraft.',
  ];
  for (const reason of reasons) {
    const summary = stopped(reason);
    assert.equal(summary.headline, reason);
    assert.equal(summary.tone, 'attention');
    assert.doesNotMatch(summary.headline, /^This library is no longer approved, so/);
  }
  // No sentence from the server: a plain one of ours, not a claim about approval.
  assert.doesNotMatch(stopped('').headline, /approved/);
  assert.doesNotMatch(stopped(null).headline, /approved/);
  // A source marked as not approved keeps the approval sentence.
  assert.match(sharePointSummary({ state: 'not_connected', approved: false, last_error: reasons[0] }).headline, /no longer approved/);
  assert.equal(microsoftErrorText('library_already_approved', { message: 'Approved already.' }), 'Approved already.');
});

test('the file details name who checked a file out and link to SharePoint where known', () => {
  const full = sharePointFileNote({ checked_out_by: 'Ada Lovelace', sharepoint_url: 'https://contoso.sharepoint.com/sites/x/Docs/a.docx' });
  assert.equal(full.checkedOut, 'Checked out in SharePoint by Ada Lovelace.');
  assert.equal(full.url, 'https://contoso.sharepoint.com/sites/x/Docs/a.docx');
  assert.equal(full.linkText, 'Open in SharePoint');
  // Not known (a viewer is not given the address): nothing is said.
  assert.deepEqual(sharePointFileNote({ bytes: 3 }), { checkedOut: '', url: '', linkText: 'Open in SharePoint' });
  assert.equal(sharePointFileNote(null).url, '');
  // Only a secure web address is ever linked.
  assert.equal(sharePointFileNote({ sharepoint_url: 'javascript:alert(1)' }).url, '');
  assert.equal(sharePointFileNote({ sharepoint_url: 'http://contoso.sharepoint.com/a' }).url, '');
});

test('source-panel knows a SharePoint source', () => {
  const source = { kind: 'sharepoint', state: 'ok', library_name: 'Documents', site: 'team', last_checked_at: null };
  assert.equal(sourceAccess({ ok: true, status: 200, data: source }), 'connected');
  assert.equal(sourceAccess({ ok: true, status: 200, data: { kind: 'sharepoint' } }), 'unknown');
  assert.equal(sourceName(source), 'Documents in team');
  assert.equal(sourceName({ kind: 'sharepoint' }), 'a SharePoint library');
  assert.equal(sourceSummary(source).tone, 'ok');
  assert.equal(unavailableText('locked', 'sharepoint'), 'Locked in SharePoint');
  assert.equal(unavailableText('flagged', 'sharepoint'), 'Marked unsafe by SharePoint');
  assert.equal(unavailableText('nonsense', 'sharepoint'), 'Unavailable');
});

const read = (name) => readFileSync(new URL(`./${name}`, import.meta.url), 'utf8');

test('the settings page keeps the client secret write-only', () => {
  const html = read('sharing.html');
  assert.match(html, /id="m365-secret"[^>]*type="password"|type="password"[^>]*id="m365-secret"/);
  assert.match(html, /id="m365-secret"[^>]*autocomplete="new-password"/);
  const js = read('sharing.js');
  assert.doesNotMatch(js, /m365-secret'\)\.value\s*=\s*[^'\s;]/);
  assert.match(js, /m365-secret'\)\.value = ''/);
  assert.doesNotMatch(js, /client_secret\s*[:=]\s*tenant\./);
});

test('the settings tables are banded and the pages use the existing styles', () => {
  const html = read('sharing.html');
  assert.match(html, /<table class="banded" id="m365-tenants-table"/);
  assert.match(html, /<table class="banded" id="m365-libraries-table"/);
  assert.match(html, /<pre class="text" id="m365-grant-request"/);
  assert.match(html, /Copy<\/button>/);
  assert.match(read('site.html'), /name="library-source" value="sharepoint"/);
  assert.match(read('library-settings.html'), /Update now/);
  assert.match(read('file.html'), /id="sharepoint-note"/);
});
