// Microsoft sign-in on the sign-in page: what it says when a sign-in did not happen, the address
// the button goes to, and whether to try quietly. No DOM here.
import { safeNext } from './common.js';

const SENTENCES = {
  not_allowed: 'Your Microsoft account isn’t set up to use this ShareCraft. Ask your IT department to give you access.',
  account_exists: 'An account with this email already exists in ShareCraft. Ask an administrator to connect it to your Microsoft account.',
  disabled: 'This account is turned off. Ask an administrator.',
  expired: 'The sign-in took too long. Try again.',
  failed: 'Signing in with Microsoft didn’t work. Try again, or ask an administrator.',
  busy: 'Too many people are signing in from your network right now. Wait a minute and try again.',
};

/** The sentence for a `?microsoft=` reason; '' for `quiet` and for one that is not known. */
export function microsoftSentence(reason) {
  return Object.hasOwn(SENTENCES, reason) ? SENTENCES[reason] : '';
}

/** Where a sign-in starts, coming back to `next` (a path on this site); `quiet` asks Microsoft
 * to show nothing. */
export function startHref(next, quiet) {
  return `/api/auth/microsoft/start?next=${encodeURIComponent(safeNext(next))}${quiet ? '&prompt=none' : ''}`;
}

/** Whether to go to Microsoft without being asked: this browser used it before (`info.quiet`,
 * from `GET /api/auth/microsoft`) and the page was not just sent back by a sign-in. */
export function shouldTryQuietly(info, search) {
  return Boolean(info?.enabled && info.quiet) && !new URLSearchParams(search).has('microsoft');
}

/** What the sign-in page does with what the server offers: `'quiet'` goes to Microsoft without
 * being asked, `'next'` goes straight on as this browser is signed in already, `'button'` shows
 * the button, `'none'` nothing. `isSignedIn` is asked only when a quiet try would be made. */
export async function offerStep(info, search, isSignedIn) {
  if (!info?.enabled) return 'none';
  if (!shouldTryQuietly(info, search)) return 'button';
  return (await isSignedIn()) ? 'next' : 'quiet';
}
