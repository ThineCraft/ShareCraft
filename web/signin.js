import { api, messageFor, safeNext, showMessage, tooManyAttemptsMessage } from './common.js';
import { leave, motionNow } from './flee.js';
import { microsoftSentence, offerStep, startHref } from './signin-microsoft.js';

const form = document.getElementById('form');
const email = document.getElementById('email');
const password = document.getElementById('password');
const submit = document.getElementById('submit');
const error = document.getElementById('error');

// The page starts with the button off, so the form is never sent before this script handles it.
submit.disabled = false;

const query = new URLSearchParams(location.search);
showMessage(error, microsoftSentence(query.get('microsoft')));
offerMicrosoft();

/** Shows the Microsoft button when this server offers it, or goes straight to Microsoft when
 * this browser signed in that way before; a browser that is signed in already goes on. */
async function offerMicrosoft() {
  const { data } = await api('GET', '/auth/microsoft');
  const next = query.get('next');
  const step = await offerStep(data, location.search, signedIn);
  if (step === 'none') return;
  if (step !== 'button') {
    // Replaced, so that Back does not come here and be sent away again.
    location.replace(step === 'next' ? safeNext(next) : startHref(next, true));
    return;
  }
  document.getElementById('microsoft-button').href = startHref(next, false);
  document.getElementById('microsoft').hidden = false;
}

/** Whether this browser has a session. Not through `api`, which answers "no" by opening the
 * sign-in page, and this is it. */
function signedIn() {
  return fetch('/api/me', { credentials: 'same-origin' }).then((response) => response.ok, () => false);
}

form.addEventListener('submit', async (event) => {
  event.preventDefault();
  showMessage(error, '');
  submit.disabled = true;
  submit.textContent = 'Signing in…';
  const result = await api('POST', '/session', {
    email: email.value.trim(),
    password: password.value,
  });
  submit.disabled = false;
  submit.textContent = 'Sign in';
  if (result.ok) {
    const next = new URLSearchParams(location.search).get('next');
    // The button stays lit while the rest of the page lifts away, then ShareCraft comes in.
    submit.textContent = 'Welcome';
    try {
      sessionStorage.setItem('sharecraft-direction', 'deeper');
    } catch {
      // no direction: the page rises in
    }
    const go = () => location.assign(safeNext(next));
    leave(submit).then(go, go);
    return;
  }
  // A refusal shakes the form, the way a game says "not that".
  if (motionNow() === 'lively') {
    form.animate(
      [{ transform: 'none' }, { transform: 'translateX(-10px)' }, { transform: 'translateX(9px)' }, { transform: 'translateX(-6px)' }, { transform: 'translateX(4px)' }, { transform: 'none' }],
      { duration: 420, easing: 'ease-out' },
    );
  }
  password.value = '';
  showMessage(
    error,
    result.error === 'too_many_attempts'
      ? tooManyAttemptsMessage(result.data?.retry_after)
      : messageFor(result.error),
  );
  password.focus();
});
