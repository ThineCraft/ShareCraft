// What the Allow page (connect-device.js) and the Computers page (computers.js) say and build, kept
// apart from the pages so it can be tested: the request DriveCraft's address carries, the loopback
// check, the addresses the browser is sent to, and the sentences. Pure: no page needed.

/**
 * Whether `redirect` is an address DriveCraft listens on: `http://127.0.0.1` or `http://[::1]`
 * with any port, and nothing that could make a browser go elsewhere (no user name, no backslash,
 * no space). The server checks the same rule again; this one keeps the page from ever offering
 * to send a code anywhere else.
 */
export function isLoopbackRedirect(redirect) {
  if (typeof redirect !== 'string' || !redirect.startsWith('http://')) return false;
  const rest = redirect.slice('http://'.length);
  const end = rest.search(/[/?#]/);
  const authority = end === -1 ? rest : rest.slice(0, end);
  const tail = end === -1 ? '' : rest.slice(end);
  if (/[\\ ]/.test(tail) || authority.includes('@')) return false;
  let port;
  if (authority.startsWith('127.0.0.1')) port = authority.slice('127.0.0.1'.length);
  else if (authority.startsWith('[::1]')) port = authority.slice('[::1]'.length);
  else return false;
  if (port === '') return true;
  if (!port.startsWith(':')) return false;
  const digits = port.slice(1);
  return /^[0-9]{1,5}$/.test(digits) && Number(digits) >= 1 && Number(digits) <= 65535;
}

/**
 * The request in the page address (`?redirect=&challenge=&state=&device=`), or null when it is
 * incomplete or the redirect is not a loopback address. The device name is trimmed.
 */
export function deviceRequest(search) {
  const params = new URLSearchParams(search);
  const redirect = params.get('redirect') ?? '';
  const challenge = params.get('challenge') ?? '';
  const device = (params.get('device') ?? '').trim();
  const state = params.get('state') ?? '';
  if (!isLoopbackRedirect(redirect) || challenge === '' || device === '') return null;
  return { redirect, challenge, state, device };
}

/**
 * `redirect` with `params` added to its query, each value percent-encoded; empty ones are left
 * out. Any fragment is dropped.
 */
export function redirectWith(redirect, params) {
  const base = redirect.split('#')[0];
  const pairs = Object.entries(params)
    .filter(([, value]) => value !== '' && value != null)
    .map(([name, value]) => `${name}=${encodeURIComponent(value)}`);
  if (pairs.length === 0) return base;
  return `${base}${base.includes('?') ? '&' : '?'}${pairs.join('&')}`;
}

/** Where Cancel sends the browser: the loopback address with `error=cancelled` and the state. */
export function cancelAddress({ redirect, state }) {
  return redirectWith(redirect, { error: 'cancelled', state });
}

/** The heading and the sentence of the Allow page for the PC named `device`. */
export function allowText(device) {
  return {
    heading: `Allow DriveCraft on ${device}?`,
    body: 'DriveCraft will be able to sync the libraries you can open, as you. You can remove this computer later from Computers in your account menu.',
  };
}

/** What the Computers page asks before removing the PC named `device`. */
export const removeDeviceText = (device) =>
  `Remove ${device}? DriveCraft on it stops syncing until it is signed in again.`;
