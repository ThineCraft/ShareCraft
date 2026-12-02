import { api, messageFor, safeNext, showMessage, tooManyAttemptsMessage } from './common.js';
import { leave, motionNow } from './flee.js';

const form = document.getElementById('form');
const email = document.getElementById('email');
const password = document.getElementById('password');
const submit = document.getElementById('submit');
const error = document.getElementById('error');

// The page starts with the button off, so the form is never sent before this script handles it.
submit.disabled = false;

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
