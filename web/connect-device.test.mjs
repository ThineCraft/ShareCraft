import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import {
  allowText,
  cancelAddress,
  deviceRequest,
  isLoopbackRedirect,
  redirectWith,
  removeDeviceText,
} from './connect-device-view.js';

const page = readFileSync(new URL('./connect-device.html', import.meta.url), 'utf8');
const script = readFileSync(new URL('./connect-device.js', import.meta.url), 'utf8');

test('only_a_loopback_address_is_a_redirect', () => {
  for (const good of ['http://127.0.0.1:53111/', 'http://[::1]:53111/', 'http://127.0.0.1/cb?x=1']) {
    assert.equal(isLoopbackRedirect(good), true, good);
  }
  for (const bad of [
    'https://evil.example/',
    'http://192.168.1.2/',
    'http://localhost.evil/',
    'http://localhost:53111/',
    'http://127.0.0.1.evil.test/',
    'http://127.0.0.1@evil.test/',
    'http://127.0.0.1:99999/',
    'http://127.0.0.1:/',
    'http://127.0.0.1\\@evil.test/',
    'http://127.0.0.1/ x',
    '',
    null,
  ]) {
    assert.equal(isLoopbackRedirect(bad), false, String(bad));
  }
});

test('redirect_is_built_with_code_and_state', () => {
  assert.equal(
    redirectWith('http://127.0.0.1:53111/', { code: 'scc_abc-_1', state: 's t&a=te' }),
    'http://127.0.0.1:53111/?code=scc_abc-_1&state=s%20t%26a%3Dte',
  );
  // A query already there is kept, and a fragment is dropped.
  assert.equal(
    redirectWith('http://127.0.0.1:53111/cb?x=1#frag', { code: 'c' }),
    'http://127.0.0.1:53111/cb?x=1&code=c',
  );
});

test('cancel_goes_back_with_an_error_and_the_state', () => {
  assert.equal(
    cancelAddress({ redirect: 'http://[::1]:8080/', state: 'xyz' }),
    'http://[::1]:8080/?error=cancelled&state=xyz',
  );
  assert.equal(cancelAddress({ redirect: 'http://127.0.0.1:1/', state: '' }), 'http://127.0.0.1:1/?error=cancelled');
});

test('request_is_read_from_the_address', () => {
  const ok = deviceRequest(
    '?redirect=http%3A%2F%2F127.0.0.1%3A53111%2F&challenge=abc&state=s1&device=%20Ann%27s%20laptop%20',
  );
  assert.deepEqual(ok, {
    redirect: 'http://127.0.0.1:53111/',
    challenge: 'abc',
    state: 's1',
    device: "Ann's laptop",
  });
  // Anything that could send the code elsewhere, or is incomplete, is no request.
  assert.equal(deviceRequest('?redirect=https%3A%2F%2Fevil.example%2F&challenge=a&state=s&device=PC'), null);
  assert.equal(deviceRequest('?redirect=http%3A%2F%2F127.0.0.1%3A1%2F&state=s&device=PC'), null);
  assert.equal(deviceRequest('?redirect=http%3A%2F%2F127.0.0.1%3A1%2F&challenge=a&state=s'), null);
  assert.equal(deviceRequest(''), null);
});

test('texts_say_what_is_allowed', () => {
  assert.deepEqual(allowText("Ann's laptop"), {
    heading: "Allow DriveCraft on Ann's laptop?",
    body: 'DriveCraft will be able to sync the libraries you can open, as you. You can remove this computer later from Computers in your account menu.',
  });
  assert.equal(
    removeDeviceText('Ann\'s laptop'),
    "Remove Ann's laptop? DriveCraft on it stops syncing until it is signed in again.",
  );
});

test('page_never_submits_by_itself', () => {
  // A deliberate click: two buttons, no form to send, nothing started on load but the reading.
  assert.match(page, /id="allow"/);
  assert.match(page, /id="cancel"/);
  assert.doesNotMatch(page, /<form/i);
  assert.doesNotMatch(page, /http-equiv="refresh"/i);
  assert.doesNotMatch(script, /setTimeout|setInterval/);
  // The only place the page leaves for is an address the server or the cancel builder made.
  assert.equal([...script.matchAll(/location\.(assign|replace)\(/g)].length, 2);
});
