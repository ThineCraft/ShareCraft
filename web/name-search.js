// A control that picks people, or items of another list: a search box with the matches under it as one
// types, and the chosen names, each with a button that takes it away.

import { h } from './common.js';
import { keyed } from './keyed.js';
import { createPickerSearch } from './picker-search.js';
import { icon } from './table-icons.js';

/**
 * `find(text)` resolves to the matches, or to `null` when the search failed. A match is an object with
 * an `id` and its name in the property `shown`. With `multiple` the value is an array of matches, else
 * one match or `null`. `change(value)` is called with each new value. `name` is the field's name and
 * `input` are attributes for the box.
 *
 * Returns `{ element, input, show(value) }`.
 */
export function nameSearch({ name, find, shown, multiple, change, input: attributes }) {
  let chosen = [];
  // The matches in the list, by id.
  let offered = new Map();

  const input = h('input', {
    type: 'text', role: 'combobox', 'aria-autocomplete': 'list', 'aria-expanded': 'false', autocomplete: 'off',
    placeholder: 'Search', ...attributes,
  });
  const listbox = h('ul', { id: `${attributes.id}-matches`, role: 'listbox', 'aria-label': name, hidden: true });
  const status = h('p', { class: 'search-status', role: 'status' });
  const popup = h('div', { class: 'list-search-options', hidden: true }, status, listbox);
  const picked = h('ul', { class: 'picked-names', 'aria-label': `Chosen: ${name}` });
  const element = h('div', { class: 'list-search' }, input, popup, picked);
  input.setAttribute('aria-controls', listbox.id);

  const options = () => listbox.querySelectorAll('[role=option]');

  const search = createPickerSearch({
    find,
    draw(matches) {
      const left = (matches ?? []).filter((match) => !chosen.some((each) => each.id === match.id));
      offered = new Map();
      // The focus goes to the box before its match is taken away: lost to the page, it would close the list.
      const focused = document.activeElement?.closest?.('li[data-key]');
      if (listbox.contains(focused) && !left.some((match) => match.id === focused.dataset.key)) input.focus();
      keyed(listbox, left.map((match) => ({ key: match.id, match })), makeOption, (li, { match }) => {
        offered.set(match.id, match);
        li.firstElementChild.textContent = match[shown];
      });
      listbox.hidden = left.length === 0;
      if (!matches) tell('The search failed. Press Enter to try again.');
      else tell(left.length === 0 ? 'No matches.' : '');
    },
  });

  function tell(text) {
    status.textContent = text;
  }

  // Opens the list, and searches now or, while the person types, after a short rest.
  function open(how) {
    popup.hidden = false;
    input.setAttribute('aria-expanded', 'true');
    // Matches that are there stay until the new ones come, so that the list does not flicker.
    if (listbox.hidden) tell('Searching…');
    search[how](input.value.trim());
  }

  function close() {
    search.cancel();
    popup.hidden = true;
    listbox.hidden = true;
    listbox.replaceChildren();
    tell('');
    input.setAttribute('aria-expanded', 'false');
  }

  function makeOption({ key }) {
    const option = h('button', { type: 'button', role: 'option', 'aria-selected': 'false', tabindex: '-1' });
    option.addEventListener('click', () => {
      const match = offered.get(key);
      chosen = multiple ? [...chosen, match] : [match];
      input.value = '';
      input.focus();
      close();
      changed();
    });
    return h('li', { role: 'presentation' }, option);
  }

  function changed() {
    draw();
    change(multiple ? chosen : chosen[0] ?? null);
  }

  function draw() {
    keyed(picked, chosen.map((each) => ({ key: each.id, each })), ({ key }) => {
      const remove = h('button', { type: 'button', class: 'panel-icon' }, icon('close'));
      remove.addEventListener('click', () => {
        const at = chosen.findIndex((each) => each.id === key);
        chosen = chosen.filter((each) => each.id !== key);
        changed();
        (picked.children[Math.min(at, chosen.length - 1)]?.querySelector('button') ?? input).focus();
      });
      return h('li', {}, h('span', {}), remove);
    }, (li, { each }) => {
      const [text, remove] = li.children;
      text.textContent = each[shown];
      remove.setAttribute('aria-label', `Remove ${each[shown]}`);
      remove.title = `Remove ${each[shown]}`;
    });
    picked.hidden = chosen.length === 0;
  }

  input.addEventListener('click', () => {
    if (popup.hidden) open('now');
  });
  input.addEventListener('input', () => open('debounce'));
  element.addEventListener('keydown', (event) => {
    if (event.isComposing) return;
    const inBox = event.target === input;
    const all = options();
    const at = [...all].indexOf(event.target);
    if (event.key === 'Escape' && !popup.hidden) {
      event.preventDefault();
      event.stopPropagation(); // not also the Escape of the panel
      input.focus();
      close();
    } else if (event.key === 'Enter' && inBox) {
      event.preventDefault();
      if (!event.repeat) open('now');
    } else if (event.key === 'ArrowDown' && (inBox || at >= 0)) {
      event.preventDefault();
      if (popup.hidden) open('now');
      else all[Math.min(all.length - 1, at + 1)]?.focus();
    } else if (event.key === 'ArrowUp' && at >= 0) {
      event.preventDefault();
      (all[at - 1] ?? input).focus();
    }
  });
  // A press on the list must not take the focus out of the box, which would close the list.
  popup.addEventListener('mousedown', (event) => event.preventDefault());
  element.addEventListener('focusout', (event) => {
    // In another window the page keeps its active element: the person has not left the box.
    if (element.contains(event.relatedTarget) || document.activeElement === input) return;
    close();
    // Text that picked nothing is not the field's value, and must not look like it.
    input.value = '';
  });

  return {
    element,
    input,
    show(value) {
      const next = (multiple ? value ?? [] : [value ?? []]).flat();
      if (JSON.stringify(next) === JSON.stringify(chosen)) return;
      chosen = next;
      draw();
    },
  };
}
