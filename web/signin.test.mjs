import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { microsoftSentence, offerStep, shouldTryQuietly, startHref } from './signin-microsoft.js';

const page = readFileSync(new URL('./signin.html', import.meta.url), 'utf8');

test('signin_form_never_puts_the_password_in_the_address', () => {
  // A form sent before signin.js loads must not be a GET, which would put the email and
  // password in the address; and its button starts off until the script turns it on.
  const form = page.match(/<form[^>]*id="form"[^>]*>/)[0];
  assert.match(form, /method="post"/);
  assert.match(form, /action="\/api\/session"/);
  assert.match(page, /<button type="submit" id="submit" disabled>/);
});

const text = (s) => s.replaceAll("'", '\u2019');

test('each_reason_for_not_signing_in_with_microsoft_has_its_sentence', () => {
  const sentences = {
    not_allowed: "Your Microsoft account isn't set up to use this ShareCraft. Ask your IT department to give you access.",
    account_exists: 'An account with this email already exists in ShareCraft. Ask an administrator to connect it to your Microsoft account.',
    disabled: 'This account is turned off. Ask an administrator.',
    expired: 'The sign-in took too long. Try again.',
    failed: "Signing in with Microsoft didn't work. Try again, or ask an administrator.",
    busy: 'Too many people are signing in from your network right now. Wait a minute and try again.',
  };
  for (const [reason, sentence] of Object.entries(sentences)) assert.equal(microsoftSentence(reason), text(sentence), reason);
  for (const reason of ['quiet', 'something_else', 'toString', '', null, undefined]) assert.equal(microsoftSentence(reason), '', String(reason));
});

test('the_start_address_carries_a_same_site_next_and_asks_quietly_when_told', () => {
  globalThis.location = { origin: 'https://share.example' };
  try {
    const start = '/api/auth/microsoft/start?next=';
    assert.equal(startHref('/sites/x?y=1&z=2#a', false), `${start}%2Fsites%2Fx%3Fy%3D1%26z%3D2%23a`);
    assert.equal(startHref('/sites/x', true), `${start}%2Fsites%2Fx&prompt=none`);
    for (const next of ['//evil.example', '/\\evil.example', '/..//evil.example', '/.//evil.example', '/%2e%2e//evil.example', 'https://evil.example', null]) {
      assert.equal(startHref(next, false), `${start}%2F`, String(next));
    }
  } finally {
    delete globalThis.location;
  }
});

test('the_quiet_try_is_made_only_on_a_first_load_of_a_browser_that_used_it', () => {
  const info = { enabled: true, quiet: true };
  assert.equal(shouldTryQuietly(info, ''), true);
  assert.equal(shouldTryQuietly(info, '?next=%2Fsites'), true);
  assert.equal(shouldTryQuietly(info, '?microsoft=quiet&next=%2F'), false);
  assert.equal(shouldTryQuietly(info, '?microsoft=failed'), false);
  assert.equal(shouldTryQuietly(info, '?microsoft='), false);
  assert.equal(shouldTryQuietly({ enabled: false, quiet: true }, ''), false);
  assert.equal(shouldTryQuietly({ enabled: true, quiet: false }, ''), false);
  assert.equal(shouldTryQuietly(null, ''), false);
});

test('no_quiet_try_is_made_by_someone_already_signed_in', async () => {
  const info = { enabled: true, quiet: true };
  const is = (signedIn) => async () => signedIn;
  assert.equal(await offerStep(info, '', is(true)), 'next');
  assert.equal(await offerStep(info, '', is(false)), 'quiet');
  // Nothing is asked when there would be no quiet try.
  const never = () => assert.fail('asked who is signed in');
  assert.equal(await offerStep(info, '?microsoft=quiet', never), 'button');
  assert.equal(await offerStep({ enabled: true, quiet: false }, '', never), 'button');
  assert.equal(await offerStep({ enabled: false, quiet: true }, '', never), 'none');
  assert.equal(await offerStep(null, '', never), 'none');
});

test('signin_page_holds_a_hidden_microsoft_button_above_the_form', () => {
  const block = page.indexOf('<div id="microsoft" class="signin-microsoft" hidden>');
  assert.ok(block > 0 && block < page.indexOf('<form id="form"'));
  assert.match(page, /<a id="microsoft-button" class="button secondary" href="\/api\/auth\/microsoft\/start\?next=%2F">/);
  assert.ok(!page.includes('@'), 'a page holds no address');
});
