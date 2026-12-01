import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import {
  APPROVE_AGAIN_NOTE,
  SETUP_COMMAND_EXPIRED,
  SETUP_COMMAND_REPLACED,
  SIGNIN_START_PENDING,
  SETUP_ONE_LINE_NOTE,
  SETUP_POLICY_NOTE,
  SETUP_SAVED_LINES,
  setupClientOrganisation,
  setupCommandView,
  CONNECT_SENTENCE,
  GRANT_WHO,
  grantApproved,
  LOST_TOUCH,
  pollDelay,
  pollGivesUp,
  SETUP_STEPS,
  SETUP_WARNING,
  SIGNIN_UNVERIFIED,
  SIGNIN_WHO,
  ADDRESS_NOT_REGISTERED,
  NOT_HTTPS_NOTICE,
  OPEN_SIGNIN_LINK,
  PUBLISH_SECONDS,
  SIGNIN_WAITING,
  originAllowsMicrosoftSignin,
  publishSecondsLeft,
  publishingLine,
  checkText,
  connectedText,
  dateParts,
  expiryOf,
  graphExplorerRequest,
  grantBody,
  setupBody,
  ACCESS_WRITE_NOTE,
  libraryRows,
  microsoftErrorText,
  minutesLeft,
  needsGrant,
  opensManual,
  organisationOf,
  removeTenantQuestion,
  secretLine,
  setUpByText,
  awayText,
  awayWhen,
  fileWaitingText,
  sharePointFileNote,
  sharePointHiddenLines,
  sharePointSummary,
  signinPanel,
  signinStartErrorText,
  signinView,
  siteNameOf,
  stepRows,
  tenantRows,
  validClientId,
  withdrawQuestion,
} from './sharepoint.js';
import { sourceAccess, sourceName, sourceSummary, unavailableText } from './source-panel.js';

const CLIENT = '11111111-2222-3333-4444-555555555555';
const SITE = 'contoso.sharepoint.com,aaaa,bbbb';

test('grantBody includes access', () => {
  assert.deepEqual(grantBody('t1', 'contoso.sharepoint.com/sites/team', 'read_write'), {
    purpose: 'grant',
    tenant: 't1',
    address: 'contoso.sharepoint.com/sites/team',
    access: 'read_write',
  });
  assert.equal(grantBody('t1', 'a').access, 'read');
  assert.equal(grantBody('t1', 'a', 'anything else').access, 'read');
});

test('setupBody includes access and leaves out empty fields', () => {
  assert.deepEqual(setupBody({ address: 'a', name: '', library: '' }), { purpose: 'setup', address: 'a', access: 'read' });
  assert.deepEqual(setupBody({ address: 'a', name: 'N', library: 'L', access: 'read_write' }), {
    purpose: 'setup',
    address: 'a',
    name: 'N',
    library: 'L',
    access: 'read_write',
  });
});

test('the read and write note says what changes and what does not', () => {
  assert.equal(
    ACCESS_WRITE_NOTE,
    'ShareCraft will be able to change files in this site. Each library is still read-only until an administrator switches it.',
  );
});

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

test('summary says holding then ready', () => {
  const holding = { files: 1450, files_held: 1203, bytes: 4000000000, bytes_held: 3100000000, version_bytes: 52000000, ready: false };
  const busy = sharePointSummary({ state: 'ok', mode: 'read_write', library_name: 'Documents', holding }, '2 minutes ago');
  assert.equal(busy.tone, 'ok');
  assert.match(busy.detail, /Holding files: 1,203 of 1,450 \(3\.1 of 4\.0 GB\)/);
  const done = sharePointSummary({ state: 'ok', mode: 'read_write', library_name: 'Documents', holding: { ...holding, files_held: 1450, bytes_held: 4000000000, ready: true } });
  assert.match(done.detail, /Ready for an outage\. Files 4\.0 GB, versions 52 MB\./);
  assert.doesNotMatch(done.detail, /Holding files/);
  // A read-only library, or one the server has not counted, says neither.
  assert.doesNotMatch(sharePointSummary({ state: 'ok', mode: 'read_only', holding: null }).detail, /Holding|Ready for/);
  assert.doesNotMatch(sharePointSummary({ state: 'ok' }).detail, /Holding|Ready for/);
  // A small library is said in small units.
  const small = sharePointSummary({ state: 'ok', mode: 'read_write', holding: { files: 3, files_held: 1, bytes: 2500, bytes_held: 900, version_bytes: 0, ready: false } });
  assert.match(small.detail, /Holding files: 1 of 3 \(0\.9 of 2\.5 kB\)/);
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

// ---- setting up by one administrator sign-in ----

const T0 = Date.parse('2026-11-28T10:00:00Z');
const setupSteps = (...states) =>
  ['signed_in', 'app', 'permission', 'secret', 'connection', 'library', 'check'].map((key, at) => ({ key, state: states[at] ?? 'waiting' }));

/** Everything a view shows, as one string: what a person reads and the buttons they can press. */
const shown = (view) =>
  [view.title, view.status, ...view.steps.map((s) => `${s.label}: ${s.mark}`), ...view.buttons.map((b) => `[${b.label}]`)]
    .filter(Boolean)
    .join('\n');

test('minutes_left_rounds_down_and_stops_at_zero', () => {
  assert.equal(minutesLeft(T0 + 14 * 60000 + 59000, T0), 14);
  assert.equal(minutesLeft(new Date(T0 + 60000).toISOString(), new Date(T0).toISOString()), 1);
  assert.equal(minutesLeft(T0 + 59000, T0), 0);
  assert.equal(minutesLeft(T0 - 5000, T0), 0);
  assert.equal(minutesLeft('nonsense', T0), 0);
});

test('organisation_of_an_address', () => {
  assert.equal(organisationOf('https://contoso.sharepoint.com/sites/team'), 'contoso');
  assert.equal(organisationOf('Contoso.SharePoint.com'), 'contoso');
  assert.equal(organisationOf('contoso'), 'contoso');
  assert.equal(organisationOf(''), '');
});

test('step_rows_mark_done_now_and_not_yet', () => {
  const rows = stepRows('setup', setupSteps('done', 'done', 'current'), 'ana@contoso.com');
  assert.equal(rows.length, 7);
  assert.deepEqual(rows[0], { label: 'Signed in as ana@contoso.com', state: 'done', mark: 'Done' });
  assert.deepEqual(rows[1], { label: 'Made the app ShareCraft', state: 'done', mark: 'Done' });
  assert.deepEqual(rows[2], { label: 'Gave it permission to read chosen sites', state: 'current', mark: 'Now' });
  assert.deepEqual(rows[3], { label: 'Added a client secret', state: 'waiting', mark: 'Not yet' });
  assert.equal(rows[4].label, 'Saved the connection');
  assert.equal(rows[5].label, 'Approve the library');
  assert.equal(rows[6].label, 'Checking the app can sign in');
  const stopped = stepRows('setup', setupSteps('done', 'failed'), null);
  assert.equal(stopped[0].label, 'Signed in');
  assert.equal(stopped[1].mark, 'Stopped');
  // The mark is a word, so colour is never the only sign.
  for (const row of rows) assert.match(row.mark, /^[A-Za-z ]+$/);
  assert.deepEqual(stepRows('setup', undefined, null), []);
});

test('step_rows_for_grant_and_renew', () => {
  const grant = stepRows('grant', [{ key: 'signed_in', state: 'done' }, { key: 'site', state: 'done' }, { key: 'grant', state: 'current' }, { key: 'approve', state: 'waiting' }], 'ana@contoso.com');
  assert.deepEqual(grant.map((r) => r.label), ['Signed in as ana@contoso.com', 'Found the site', 'Gave ShareCraft read access', 'Approved the library']);
  const renew = stepRows('renew', ['signed_in', 'app', 'secret', 'prove', 'commit', 'remove_old'].map((key) => ({ key, state: 'waiting' })), null);
  assert.deepEqual(renew.slice(1).map((r) => r.label), [
    'Found the app',
    'Added a new client secret',
    'Checked the new secret signs in',
    'Switched to the new secret',
    'Removed the old secret',
  ]);
});

test('panel_for_each_answer', () => {
  assert.equal(signinPanel(null), 'none');
  assert.equal(signinPanel(undefined), 'none');
  assert.equal(signinPanel({ state: 'waiting' }), 'waiting');
  assert.equal(signinPanel({ state: 'working' }), 'working');
  assert.equal(signinPanel({ state: 'done', check_pending: false }), 'done');
  assert.equal(signinPanel({ state: 'done', check_pending: true }), 'done_pending');
  assert.equal(signinPanel({ state: 'failed' }), 'failed');
  assert.equal(signinPanel({ state: 'cancelled' }), 'failed');
  assert.equal(signinPanel({ state: 'expired' }), 'failed');
  assert.equal(signinView(null), null);
});

test('conditional_access_opens_manual', () => {
  assert.ok(opensManual({ state: 'failed', reason: 'conditional_access' }));
  assert.ok(opensManual({ state: 'failed', reason: 'unverified' }));
  assert.ok(!opensManual({ state: 'failed', reason: 'declined' }));
  assert.ok(!opensManual(null));
  const failed = signinView({ purpose: 'setup', state: 'failed', reason: 'conditional_access', message: 'Set ShareCraft up by hand.', steps: setupSteps('done'), can_continue: false });
  assert.ok(failed.openManual);
  assert.ok(!signinView({ purpose: 'setup', state: 'failed', reason: 'declined', message: 'Declined.', steps: [] }).openManual);
});

test('a_connection_row_knows_how_it_was_set_up_and_whether_it_waits', () => {
  const [by, hand] = tenantRows([
    { id: 'a', name: 'A', host: 'a.sharepoint.com', client_id: CLIENT, secret_set: true, set_up_by: 'signin', check_pending: true },
    { id: 'b', name: 'B', host: 'b.sharepoint.com', client_id: CLIENT, secret_set: true },
  ]);
  assert.equal(by.setUpBy, 'signin');
  assert.equal(by.checkPending, true);
  assert.equal(hand.setUpBy, 'manual');
  assert.equal(hand.checkPending, false);
  // The flag decides, whatever the sentence says.
  assert.ok(grantApproved({ purpose: 'grant', state: 'done', library_approved: true, message: 'Any wording at all.' }));
  assert.ok(!grantApproved({ purpose: 'grant', state: 'done', library_approved: false, message: 'Access is granted and the library is approved.' }));
  assert.ok(!grantApproved({ purpose: 'grant', state: 'done', message: 'Access is granted and the library is approved.' }));
  assert.ok(!grantApproved({ purpose: 'grant', state: 'failed', library_approved: true }));
  assert.ok(!grantApproved({ purpose: 'setup', state: 'done', library_approved: true }));
});

test('a_run_done_with_something_left_is_not_drawn_as_a_success', () => {
  const done = { purpose: 'grant', state: 'done', steps: [], check_pending: false };
  const complete = signinView({ ...done, outcome: 'complete', library_approved: true, message: 'Access is granted and the library is approved.' });
  assert.equal(complete.ok, true);
  const partial = signinView({ ...done, outcome: 'partial', library_approved: false, message: 'Access is granted, but SharePoint has not let ShareCraft in yet.' });
  assert.equal(partial.ok, false);
  assert.equal(partial.status, 'Access is granted, but SharePoint has not let ShareCraft in yet.');
  assert.deepEqual(partial.buttons.map((b) => b.action), ['dismiss']);
  // Setup that approved nothing, and a renewal that left the old secret, are partial too.
  assert.equal(signinView({ purpose: 'setup', state: 'done', outcome: 'partial', check_pending: true, message: 'Set up.', steps: [] }).ok, false);
  assert.equal(signinView({ purpose: 'renew', state: 'done', outcome: 'partial', message: 'The new secret is in use.', steps: [] }).ok, false);
  assert.equal(signinView({ purpose: 'renew', state: 'done', outcome: 'complete', message: 'Renewed.', steps: [] }).ok, true);
  // A sentence that merely sounds like success does not make it one.
  assert.equal(signinView({ ...done, outcome: 'partial', message: 'Access is granted and the library is approved.' }).ok, false);
});

test('app_missing_opens_manual_and_a_refused_start_has_a_signin_sentence', () => {
  assert.ok(opensManual({ state: 'failed', reason: 'app_missing' }));
  assert.match(signinStartErrorText('invalid_request'), /^That sign-in cannot be started or continued\./);
  assert.doesNotMatch(signinStartErrorText('invalid_request'), /client secret/);
  assert.equal(signinStartErrorText('signin_busy'), microsoftErrorText('signin_busy'));
  assert.match(microsoftErrorText('invalid_request'), /\(client\) id/);
});

test('a_date_in_a_cell_is_marked_so_it_never_breaks_at_a_hyphen', () => {
  assert.deepEqual(dateParts('Set. Expires 2027-01-31'), [
    { text: 'Set. Expires ', nowrap: false },
    { text: '2027-01-31', nowrap: true },
  ]);
  assert.deepEqual(dateParts('Not set'), [{ text: 'Not set', nowrap: false }]);
  assert.deepEqual(dateParts(''), []);
});

test('polls_back_off_and_give_up_after_two_minutes', () => {
  assert.deepEqual([0, 1, 2, 3, 4, 9].map(pollDelay), [3000, 6000, 12000, 30000, 30000, 30000]);
  assert.equal(pollDelay(undefined), 3000);
  assert.ok(!pollGivesUp(1000, 1000 + 119999));
  assert.ok(pollGivesUp(1000, 1000 + 120000));
  assert.match(LOST_TOUCH, /^ShareCraft lost touch with this sign-in\. Reload the page to see where it got to\.$/);
});

test('set_up_by_text', () => {
  assert.equal(setUpByText('signin'), 'By sign-in');
  assert.equal(setUpByText('manual'), 'By hand');
  assert.equal(setUpByText(undefined), 'By hand');
});

test('remove_question_names_the_entra_app', () => {
  const entra = 'The app ShareCraft in Microsoft Entra stays. Delete it there if you no longer need it.';
  assert.ok(removeTenantQuestion('Contoso', 'signin').endsWith(entra));
  assert.ok(!removeTenantQuestion('Contoso', 'manual').includes('Entra'));
  assert.ok(!removeTenantQuestion('Contoso').includes('Entra'));
});

test('signin_errors_have_sentences', () => {
  assert.equal(microsoftErrorText('signin_busy'), 'Another Microsoft sign-in is in progress. Wait for it, or cancel it.');
  assert.match(microsoftErrorText('signin_unavailable'), /Set it up by hand\.$/);
  assert.equal(microsoftErrorText('signin_finished'), 'That sign-in has finished already.');
});

test('the_who_and_unverified_sentences_are_the_design_text', () => {
  assert.equal(
    SIGNIN_WHO,
    'Sign in as a Global Administrator, or as a Privileged Role Administrator who is also a Cloud Application Administrator. To approve a library in the same step, also be a SharePoint Administrator and a member of its site.',
  );
  assert.equal(SIGNIN_UNVERIFIED, "You will see that ShareCraft Setup is unverified. That is expected until ThineCraft finishes Microsoft's publisher check.");
  assert.equal(GRANT_WHO, 'You sign in as a SharePoint Administrator who is a member of the site.');
});

test('a_waiting_run_says_to_sign_in_in_the_other_tab_and_shows_no_code', () => {
  const view = signinView({ purpose: 'setup', state: 'waiting', steps: setupSteps('current'), message: SIGNIN_WAITING }, { now: T0, organisation: 'contoso' });
  assert.equal(view.kind, 'waiting');
  assert.equal(view.focus, 'status');
  assert.equal(view.code, undefined);
  const text = shown(view);
  assert.equal(view.status, 'Waiting for you to sign in to Microsoft in the other tab.');
  assert.ok(!/devicelogin|Copy code/.test(text), 'no device code parts');
  assert.deepEqual(view.buttons, [{ action: 'cancel', label: 'Cancel' }]);
  // The same sentence when the run carries no wording of its own (just after the start).
  assert.equal(signinView({ purpose: 'setup', state: 'waiting' }, {}).status, SIGNIN_WAITING);
});

test('working_shows_the_steps_the_server_sentence_and_cancel', () => {
  const run = { purpose: 'setup', state: 'working', signed_in_as: 'ana@contoso.com', steps: setupSteps('done', 'current'), message: 'Microsoft is still setting up the app. This usually takes a few seconds.' };
  const text = shown(signinView(run, { organisation: 'contoso' }));
  assert.ok(text.includes('Signed in as ana@contoso.com: Done'));
  assert.ok(text.includes('Made the app ShareCraft: Now'));
  assert.ok(text.includes('Saved the connection: Not yet'));
  assert.ok(text.includes('Microsoft is still setting up the app.'));
  assert.ok(text.includes('[Cancel]'));
});

test('done_and_done_pending_say_what_the_server_says', () => {
  const done = signinView({ purpose: 'setup', state: 'done', message: '' }, { organisation: 'contoso' });
  assert.equal(done.status, 'Connected to contoso. ShareCraft signed in as its own app. Approve a library next.');
  assert.deepEqual(done.buttons, [{ action: 'dismiss', label: 'Close' }]);
  const pending = signinView({ purpose: 'setup', state: 'done', check_pending: true, message: 'Set up. Microsoft has not yet accepted the new secret. Choose Check again in a few minutes.' });
  assert.equal(pending.kind, 'done_pending');
  assert.match(pending.status, /Choose Check again/);
});

test('failed_offers_continue_only_for_setup_that_can_continue', () => {
  const base = { state: 'failed', reason: 'not_administrator', message: 'Microsoft 365 did not let this account give the app its permission.', steps: setupSteps('done', 'done', 'failed') };
  const setup = signinView({ ...base, purpose: 'setup', can_continue: true });
  assert.deepEqual(setup.buttons.map((b) => b.label), ['Continue setup', 'Start again']);
  assert.ok(shown(setup).includes('Gave it permission to read chosen sites: Stopped'));
  assert.deepEqual(signinView({ ...base, purpose: 'setup', can_continue: false }).buttons.map((b) => b.label), ['Start again']);
  // Grant and renew never show "Continue setup", even if the server says they can continue.
  for (const purpose of ['grant', 'renew']) {
    const labels = signinView({ ...base, purpose, can_continue: true }).buttons.map((b) => b.label);
    assert.ok(!labels.includes('Continue setup'), purpose);
  }
  // A cancelled run reads as stopped, with the server's sentence.
  assert.equal(signinView({ purpose: 'setup', state: 'cancelled', message: 'Cancelled. Nothing more was changed.', steps: [] }).status, 'Cancelled. Nothing more was changed.');
});

test('no_view_shows_a_token_secret_or_key_id', () => {
  const run = { purpose: 'renew', state: 'working', steps: [], message: 'Waiting for Microsoft to accept the new secret.', access_token: 'tok', client_secret: 'hunter2', key_id: 'kkkk' };
  const text = shown(signinView(run, {}));
  assert.ok(!/tok\b|hunter2|kkkk/.test(text));
});

test('sharing_page_has_the_signin_parts', () => {
  const html = read('sharing.html');
  assert.match(html, /id="m365-signin-card"/);
  assert.match(html, /Set up with Microsoft<\/button>/);
  assert.match(html, /id="m365-signin-status"[^>]*role="status"|role="status"[^>]*id="m365-signin-status"/);
  assert.match(html, /<details id="m365-manual">\s*<summary>Set it up by hand<\/summary>/);
  assert.doesNotMatch(html, /<details id="m365-manual"[^>]*\bopen\b/);
  assert.match(html, /<details id="m365-grant-manual">\s*<summary>Or grant it by hand in Graph Explorer<\/summary>/);
  assert.match(html, /target="_blank" rel="noopener"/);
  assert.doesNotMatch(html, /Copy code|devicelogin|signin-code/);
  assert.match(html, /id="m365-signin-open"[^>]*rel="noopener"[^>]*>Open the Microsoft sign-in</);
  const js = read('sharing.js');
  // The code is held in memory only.
  assert.doesNotMatch(js, /(localStorage|sessionStorage|indexedDB)[^\n]*(code|signin)/i);
  assert.match(js, /\/settings\/microsoft365\/signins/);
});

test('the_microsoft_tables_scroll_instead_of_crushing_at_phone_width', () => {
  const css = readFileSync(new URL('./style.css', import.meta.url), 'utf8');
  const rule = (selector) => css.split('\n').find((line) => line.startsWith(selector)) ?? '';
  // Headers never wrap, and the tables are wider than a phone so that the .scroll box scrolls.
  assert.match(css, /#m365-tenants-table thead th,#m365-libraries-table thead th[^{]*\{white-space:nowrap\}/);
  assert.match(rule('#m365-tenants-table{'), /min-width:\d+rem/);
  assert.match(rule('#m365-libraries-table{'), /min-width:\d+rem/);
  // A word is broken only when it cannot fit, never at every letter.
  assert.match(css, /#m365-tenants-table th,#m365-tenants-table td,#m365-libraries-table th,#m365-libraries-table td\{overflow-wrap:break-word\}/);
  // The result panel and its buttons have a gap.
  assert.match(css, /#m365-signin-panel:not\(\[hidden\]\)\{display:flex;flex-direction:column;gap:var\(--space-3\)/);
});

test('the setup command panel uses the exact sentences and the saved-script lines', () => {
  assert.deepEqual(SETUP_SAVED_LINES, ['Set-ExecutionPolicy -Scope Process -ExecutionPolicy Bypass', '.\\sharecraft-setup.ps1']);
  assert.equal(SETUP_POLICY_NOTE, 'This lets scripts run in this PowerShell window only. It needs no administrator rights and ends when you close the window.');
  assert.equal(SETUP_ONE_LINE_NOTE, "The one-line command above is not stopped by PowerShell's script policy.");
  assert.equal(SETUP_COMMAND_EXPIRED, 'This setup command expired. Make a new one.');
});

test('the setup command state lines follow the server state and stop at expiry', () => {
  const now = Date.parse('2026-11-29T10:00:00Z');
  const later = '2026-11-29T10:05:30Z';
  assert.equal(setupCommandView({ state: 'waiting' }, later, now).status, 'Waiting for the command');
  assert.equal(setupCommandView({ state: 'fetched' }, later, now).status, 'The script was fetched. Finish the Microsoft sign-in.');
  assert.equal(setupCommandView({ state: 'waiting' }, later, now).minutes, '5 minutes left.');
  const done = setupCommandView({ state: 'done', tenant_id: 'abc' }, later, now);
  assert.equal(done.status, 'ShareCraft Setup is ready.');
  assert.equal(done.polling, false);
  assert.equal(done.showLines, false);
  // A code past its end is expired even when the server has not said so, and polling stops.
  const expired = setupCommandView({ state: 'waiting' }, '2026-11-29T09:59:00Z', now);
  assert.equal(expired.status, 'This setup command expired. Make a new one.');
  assert.equal(expired.polling, false);
  assert.equal(expired.ok, false);
  assert.equal(setupCommandView({ state: 'expired' }, later, now).state, 'expired');
});

test('a saved setup client is shown by its tenant id, none by nothing', () => {
  assert.equal(setupClientOrganisation({ source: 'saved', tenant_id: '9f3c2a10-0000-0000-0000-000000000000' }), '9f3c2a10-0000-0000-0000-000000000000');
  assert.equal(setupClientOrganisation({ source: 'built_in', tenant_id: null }), '');
  assert.equal(setupClientOrganisation(null), '');
});

test('the settings page offers the setup command and sends the origin like other admin calls', () => {
  const html = read('sharing.html');
  assert.match(html, /id="m365-command-make"[^>]*>Create setup command</);
  assert.match(html, />Make a new setup client</);
  assert.match(html, />Download the script</);
  assert.match(html, /Saved the script instead\?/);
  const js = read('sharing.js');
  assert.match(js, /api\('POST', '\/settings\/microsoft365\/setup-commands', \{ origin: location\.origin \}\)/);
  assert.match(js, /api\('GET', '\/settings\/microsoft365\/setup-commands\/current'\)/);
  assert.match(js, /setup_command_allowed/);
  // The code and its address are never written into the page's own address or storage.
  assert.doesNotMatch(js, /(localStorage|sessionStorage|history\.(push|replace)State)[^\n]*cmd/);
  const css = read('style.css');
  assert.match(css, /\.cmd\{[^}]*overflow:auto/);
});

test('a_replaced_setup_command_says_so_and_stops_polling', () => {
  const view = setupCommandView({ state: 'replaced' }, '2099-01-01T00:00:00Z');
  assert.equal(view.status, 'This setup command was replaced. Make a new one.');
  assert.equal(SETUP_COMMAND_REPLACED, view.status);
  assert.equal(view.polling, false);
  assert.equal(view.showLines, false);
  assert.equal(view.ok, false);
});

test('the_pending_start_note_and_the_buttons_that_wait_for_their_post', () => {
  assert.equal(SIGNIN_START_PENDING, 'Starting the sign-in.');
  const js = read('sharing.js');
  assert.match(js, /signinBusy = true;\s*syncSigninButtons\(\);\s*showStartPending\(\)/);
  assert.match(js, /for \(const button of buttons\) button\.disabled = true;/);
  assert.match(js, /arrangeSignin\(\);/);
});

test('the_page_origin_is_one_microsoft_can_return_to', () => {
  assert.equal(originAllowsMicrosoftSignin('https://share.example.com'), true);
  assert.equal(originAllowsMicrosoftSignin('http://localhost:8788'), true);
  assert.equal(originAllowsMicrosoftSignin('http://127.0.0.1:8788'), true);
  assert.equal(originAllowsMicrosoftSignin('http://192.168.1.20:8788'), false);
  assert.equal(originAllowsMicrosoftSignin('http://share.example.com'), false);
  assert.equal(originAllowsMicrosoftSignin('http://localhost.evil.example'), false);
  assert.equal(originAllowsMicrosoftSignin('nonsense'), false);
  assert.equal(originAllowsMicrosoftSignin(''), false);
  assert.equal(NOT_HTTPS_NOTICE, 'Microsoft only sends sign-ins back to https addresses or to this computer. Open ShareCraft at its https address to use these, or set it up by hand below.');
  assert.equal(microsoftErrorText('origin_not_https', {}), NOT_HTTPS_NOTICE);
});

test('a_new_setup_client_counts_down_90_seconds_from_its_registration', () => {
  const at = '2026-11-30T10:00:00Z';
  const start = Date.parse(at);
  assert.equal(PUBLISH_SECONDS, 90);
  assert.equal(publishSecondsLeft(at, start), 90);
  assert.equal(publishSecondsLeft(at, start + 1000), 89);
  assert.equal(publishSecondsLeft(at, start + 89500), 1);
  assert.equal(publishSecondsLeft(at, start + 90000), 0);
  assert.equal(publishSecondsLeft(at, start + 3600000), 0);
  assert.equal(publishSecondsLeft(null, start), 0);
  assert.equal(publishSecondsLeft('nonsense', start), 0);
  assert.equal(publishingLine(42), 'Microsoft is publishing ShareCraft Setup. Set up with Microsoft is ready in 42 seconds.');
  assert.equal(publishingLine(1), 'Microsoft is publishing ShareCraft Setup. Set up with Microsoft is ready in 1 second.');
});

test('an_unregistered_address_shows_its_sentence_and_the_tab_is_handled_in_the_click', () => {
  assert.equal(ADDRESS_NOT_REGISTERED, 'ShareCraft Setup does not know this address yet. Make a new setup command from this address.');
  assert.equal(microsoftErrorText('address_not_registered', {}), ADDRESS_NOT_REGISTERED);
  assert.equal(OPEN_SIGNIN_LINK, 'Open the Microsoft sign-in');
  const js = read('sharing.js');
  const html = read('sharing.html');
  assert.match(html, /id="m365-command-unregistered"/);
  // Every start sends the origin; the blank tab opens before the first await and is closed when the start fails.
  assert.match(js, /\{ \.\.\.body, origin: location\.origin \}/);
  assert.match(js, /window\.open\('', '_blank'\)/);
  assert.equal((js.match(/const tab = openSigninTab\(\);/g) ?? []).length, 4);
  assert.match(js, /if \(!result\.ok\) \{\s*closeSigninTab\(tab\);/);
  assert.match(js, /tab\.location\.href = url/);
  assert.doesNotMatch(js, /postMessage|window\.opener|addEventListener\('message'/);
  assert.doesNotMatch(js, /innerHTML/);
});

test('awayText says why, since when, how much waits, and that editing carries on', () => {
  const now = new Date(2026, 11, 3, 9, 30); // Thursday 3 December, local time
  const since = new Date(2026, 11, 1, 14, 2).toISOString(); // Tuesday
  const away = (reason, extra = {}) =>
    awayText({ mode: 'read_write', write_state: 'away', away_reason: reason, away_since: since, writes: { saving: 37, failed: 0 }, ...extra }, now);
  assert.equal(away('unreachable'), "SharePoint can't be reached since Tue 14:02. 37 changes waiting. Editing carries on.");
  assert.equal(away('sign_in'), "Microsoft 365 stopped accepting ShareCraft's sign-in since Tue 14:02. 37 changes waiting. Editing carries on.");
  assert.equal(away('forbidden'), "ShareCraft's app lost its write access to this site since Tue 14:02. 37 changes waiting. Editing carries on.");
  assert.equal(away('throttled'), 'SharePoint asked ShareCraft to slow down since Tue 14:02. 37 changes waiting. Editing carries on.');
  // One change, and none.
  assert.equal(
    away('unreachable', { writes: { saving: 1, failed: 0 } }),
    "SharePoint can't be reached since Tue 14:02. 1 change waiting. Editing carries on.",
  );
  assert.equal(away('unreachable', { writes: { saving: 0, failed: 0 } }), "SharePoint can't be reached since Tue 14:02. Editing carries on.");
  // A strict setting: the server's sentence, which says what to do.
  const strict =
    "This library requires files to be checked out before editing in SharePoint, so ShareCraft can only read it. A SharePoint owner can turn off Require check out in the library's versioning settings. Turn the setting off in SharePoint, or discard the waiting changes and switch the library back to read-only.";
  assert.equal(away('check_out', { write_error: strict }), `${strict} 37 changes waiting.`);
  // Not away, or not read and write: nothing.
  assert.equal(awayText({ mode: 'read_write', write_state: 'ok' }, now), '');
  assert.equal(awayText({ mode: 'read_only', write_state: 'away', away_reason: 'unreachable' }, now), '');
  assert.equal(awayText(null, now), '');
});

test('awayWhen gives the day of the week within six days, else the date', () => {
  const now = new Date(2026, 11, 3, 9, 30);
  assert.equal(awayWhen(new Date(2026, 11, 3, 8, 5).toISOString(), now), 'Thu 08:05');
  assert.equal(awayWhen(new Date(2026, 10, 28, 23, 59).toISOString(), now), 'Sat 23:59');
  assert.equal(awayWhen(new Date(2026, 10, 20, 7, 0).toISOString(), now), '20 Nov 07:00');
  assert.equal(awayWhen('not a time', now), '');
});

test('the summary of an away library leads with awayText and does not say read-only', () => {
  const now = new Date(2026, 11, 3, 9, 30);
  const source = {
    kind: 'sharepoint',
    state: 'ok',
    mode: 'read_write',
    library_name: 'Documents',
    write_state: 'away',
    away_reason: 'unreachable',
    away_since: new Date(2026, 11, 1, 14, 2).toISOString(),
    writes: { saving: 37, failed: 0 },
    holding: null,
  };
  const summary = sharePointSummary(source, '2 minutes ago', now);
  assert.equal(summary.headline, "SharePoint can't be reached since Tue 14:02. 37 changes waiting. Editing carries on.");
  assert.equal(summary.tone, 'attention');
  assert.doesNotMatch(`${summary.headline} ${summary.detail}`, /read-only|cannot be changed/);
  // A read-and-write library that is not away never says it cannot be changed, whatever its state.
  for (const state of ['ok', 'connecting', 'syncing', 'rate_limited', 'failed']) {
    const s = sharePointSummary({ ...source, state, write_state: 'ok' }, '', now);
    assert.doesNotMatch(`${s.headline} ${s.detail}`, /read-only|cannot be changed/, state);
  }
  // A read-only library still says so.
  assert.match(sharePointSummary({ state: 'ok', mode: 'read_only', library_name: 'Documents' }).detail, /cannot be changed here/);
});

test('fileWaitingText says a change waits to go to SharePoint, naming who has the file', () => {
  assert.equal(fileWaitingText({ waiting: true, waiting_reason: null, failed: null }), 'Waiting to go to SharePoint');
  assert.equal(
    fileWaitingText({ waiting: true, waiting_reason: 'Checked out in SharePoint by Sam.', failed: null }),
    'Waiting to go to SharePoint. Checked out in SharePoint by Sam.',
  );
  // A failed change is the failed banner's, not this one's.
  assert.equal(fileWaitingText({ waiting: true, waiting_reason: null, failed: 'SharePoint does not allow that name.' }), '');
  assert.equal(fileWaitingText({ bytes: 3 }), '');
  assert.equal(fileWaitingText(null), '');
});