// The page where a signed-in person allows DriveCraft on a PC (design 5.1). DriveCraft opens it
// with `?redirect=&challenge=&state=&device=`; Allow asks the server for a one-time code and
// sends the browser to the loopback address with the code, Cancel sends it there with
// `error=cancelled`. Nothing is sent until the person clicks, and the code goes nowhere but the
// loopback address the request named: the page refuses any other, and so does the server.

import { api, h, messageFor, requireMe, setupTopbar, showMessage } from './common.js';
import { allowText, cancelAddress, deviceRequest, isLoopbackRedirect } from './connect-device-view.js';

const $ = (id) => document.getElementById(id);
const error = $('error');
const request = deviceRequest(location.search);

if (!request) {
  $('heading').textContent = 'This is not a request from DriveCraft';
  $('body').textContent =
    'Open DriveCraft on your computer and choose to sign in to ShareCraft from there. Nothing was allowed.';
} else {
  // Not signed in: the person goes to sign-in and comes back to this same address.
  const me = await requireMe();
  setupTopbar(me, error);
  const text = allowText(request.device);
  $('heading').replaceChildren('Allow DriveCraft on ', h('strong', {}, request.device), '?');
  document.title = `${text.heading} — ShareCraft`;
  $('body').textContent = text.body;
  $('choices').hidden = false;

  const allow = $('allow');
  const cancel = $('cancel');
  allow.addEventListener('click', async () => {
    showMessage(error, '');
    allow.disabled = true;
    cancel.disabled = true;
    const result = await api('POST', '/devices/codes', {
      redirect: request.redirect,
      challenge: request.challenge,
      device: request.device,
      state: request.state,
    });
    const where = result.data?.location;
    // The code is sent only to the address DriveCraft gave, whatever the server answers.
    if (!result.ok || typeof where !== 'string' || !isLoopbackRedirect(where) || !where.startsWith(request.redirect.split('#')[0])) {
      showMessage(error, messageFor(result.ok ? 'unknown' : result.error));
      allow.disabled = false;
      cancel.disabled = false;
      return;
    }
    $('status').textContent = 'Allowed. You can go back to DriveCraft.';
    location.assign(where);
  });
  cancel.addEventListener('click', () => {
    allow.disabled = true;
    cancel.disabled = true;
    location.assign(cancelAddress(request));
  });
}
