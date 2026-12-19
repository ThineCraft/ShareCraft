// The progress cards on the types page: "4 of 7 lists updated", each list's state, and a Retry for a list
// that failed. A card is a `[data-progress=<type id>]` element inside `root`. Each card keeps one live
// region that is updated in place, and its list is redrawn only when the answer changed, so a focused
// Retry keeps its focus. While any list may still wait or run, the cards ask again every few seconds.

import { h, messageFor, seg } from './common.js';
import { progressLines } from './types-ui.js';

/**
 * `request` is `api`; `owns(typeId)` says whether the person may retry lists of that type;
 * `typeName(typeId)` names it; `onError(text)` shows a failure. `timers` and `isHidden` can be replaced in
 * tests. Returns `{ set, refresh, schedule, stop, retry }`.
 */
export function createProgressCards({
  root,
  request,
  owns = () => false,
  typeName = () => 'this type',
  onError = () => {},
  timers = { set: (run, ms) => setTimeout(run, ms), clear: (timer) => clearTimeout(timer) },
  isHidden = () => globalThis.document?.hidden === true,
  interval = 3000,
}) {
  const answers = new Map();
  const drawn = new WeakMap();
  const parts = new WeakMap();
  let timer = null;

  const cardOf = (id) => [...root.querySelectorAll('[data-progress]')].find((node) => node.getAttribute('data-progress') === id);

  function partsOf(card) {
    if (!parts.has(card)) {
      const status = h('p', { class: 'meta', role: 'status' });
      const list = h('ul', { class: 'list' });
      card.append(status, list);
      parts.set(card, { status, list });
    }
    return parts.get(card);
  }

  function draw(id) {
    const card = cardOf(id);
    if (!card) return;
    const { status, list } = partsOf(card);
    const shown = progressLines(answers.get(id));
    const header = shown?.header ?? '';
    if (status.textContent !== header) status.textContent = header;
    const key = JSON.stringify([shown?.lines ?? [], owns(id)]);
    if (drawn.get(card) === key) return;
    drawn.set(card, key);
    list.hidden = !shown;
    list.setAttribute('aria-label', `Lists being updated for ${typeName(id)}`);
    list.replaceChildren(...(shown?.lines ?? []).map((line) => {
      const retry = line.failed && line.id && owns(id)
        ? h('button', { type: 'button', class: 'plain small', 'aria-label': `Try ${line.name} again` }, 'Retry')
        : null;
      retry?.addEventListener('click', () => retryList(id, line.id, retry));
      return h('li', {}, h('span', { class: 'grow' }, h('small', {}, line.text)), retry);
    }));
  }

  async function refresh(ids) {
    await Promise.all(ids.map(async (id) => {
      const answer = await request('GET', `/types/${seg(id)}/progress`);
      answers.set(id, answer.ok ? answer.data : null);
      draw(id);
    }));
  }

  function stop() {
    if (timer !== null) timers.clear(timer);
    timer = null;
  }

  // While some list may still wait or run, ask again; when only failed lists are left, stop.
  function schedule() {
    stop();
    const active = [...answers].filter(([, answer]) => progressLines(answer)?.active).map(([id]) => id);
    if (active.length === 0) return;
    timer = timers.set(async () => {
      timer = null;
      if (!isHidden()) await refresh(active);
      schedule();
    }, interval);
  }

  async function retryList(typeId, listId, button) {
    button.disabled = true;
    const result = await request('POST', `/types/${seg(typeId)}/progress/${seg(listId)}/retry`);
    if (!result.ok) {
      button.disabled = false;
      onError(messageFor(result.error));
      return;
    }
    await refresh([typeId]);
    schedule();
    // The Retry that was pressed is gone once its list waits again: focus moves to the next, or to the type.
    const card = cardOf(typeId);
    (card?.querySelector('button') ?? card?.closest('li')?.querySelector('button'))?.focus();
  }

  return {
    set(id, answer) {
      answers.set(id, answer);
      draw(id);
    },
    refresh,
    schedule,
    stop,
    retry: retryList,
  };
}
