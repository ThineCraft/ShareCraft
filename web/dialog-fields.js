// The fields of the list page's dialogs: a control with its label, and a line for the reason it was
// refused.

import { h } from './common.js';

/**
 * Whether a key press is an Enter meant for the dialog: the one that opened it may still be held down,
 * and one can be for an input method.
 */
export const isEnter = (event) => event.key === 'Enter' && !event.repeat && !event.isComposing;

let lastId = 0;

/**
 * A line for the reason `control` was refused, or for a reason that is no control's. It keeps its
 * place while empty, so that nothing moves. Returns `{ line, say(reason) }`; `null` empties it.
 */
export function reasonLine(control = null) {
  lastId += 1;
  const line = h('p', { id: `dialog-reason-${lastId}`, class: 'dialog-reason', role: 'alert' });
  return {
    line,
    say(reason) {
      line.textContent = reason ?? '';
      if (reason) {
        control?.setAttribute('aria-invalid', 'true');
        control?.setAttribute('aria-describedby', line.id);
      } else {
        control?.removeAttribute('aria-invalid');
        control?.removeAttribute('aria-describedby');
      }
    },
  };
}

/**
 * A control with its label and its reason. `before` and `after` stand beside the control. Returns
 * `{ element, control, say(reason), focus(), read() }`.
 */
export function labelled(label, control, { before = null, after = null } = {}) {
  const { line, say } = reasonLine(control);
  control.id = `${line.id}-control`;
  return {
    element: h('div', { class: 'dialog-field' },
      h('label', { for: control.id }, label),
      h('div', { class: 'dialog-line' }, before, control, after),
      line),
    control,
    say,
    focus: () => control.focus(),
    // A date typed in part reads as empty. This text is refused, where empty would mean no limit.
    read: () => (control.validity?.badInput ? 'unfinished' : control.value),
  };
}

/** An input filled in with `value`. */
export function textBox(attributes, value) {
  const input = h('input', { type: 'text', autocomplete: 'off', ...attributes });
  input.value = value ?? '';
  return input;
}
