/** The status announced after saving a new or edited content type. */
export const typeSavedMessage = () => 'The content type was saved.';

/** Empty for a valid ISO-style currency code, otherwise a form refusal. */
export function currencyCodeProblem(code) {
  return /^[A-Z]{3}$/.test(code) ? '' : 'Use a currency code of three capital letters.';
}

/** The accessible name of a structure editor Add button. */
export const addLocationLabel = (location) => `Add to ${location}`;

/** Keeps focus on a usable move control when the moved row reaches an end. */
export function movedFocusAction(action, disabled) {
  if (!disabled) return action;
  return action === 'up' ? 'down' : 'up';
}
