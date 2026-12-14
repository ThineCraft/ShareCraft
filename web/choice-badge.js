// How a choice is shown everywhere: its text, with its colour as a mark beside it.

import { h } from './common.js';

/** The badge of the choice `text` of a choice field. `kind` is the field's kind, with its choices. */
export function choiceBadge(kind, text) {
  const mark = h('span', { class: 'choice-mark', 'aria-hidden': 'true' });
  const colour = kind.choices.find((choice) => choice.value === text)?.colour;
  if (colour) mark.style.backgroundColor = colour;
  return h('span', { class: 'choice-badge' }, mark, h('span', {}, text));
}
