// An item's history, a list's recycle bin, and the notice about a list's structure. Whoever uses the
// history and the bin makes the elements they are drawn in and shows them. What can differ between
// requests (the list, the permissions, the item) is given as a function.

import { confirmDialog, formatDate, h, messageFor, seg, showMessage } from './common.js';

/** The sentence for a request about a list's items that was refused. `result` is as `api` gives it. */
export function listErrorMessage(result) {
  const reason = result?.data?.reason;
  switch (result?.error) {
    case 'invalid_value':
      return typeof reason === 'string' && reason ? reason : 'Check this value and try again.';
    case 'type_broken':
      return 'This list’s content type cannot be read, so the list cannot be used until an administrator repairs the type.';
    case 'structure_pending':
      return 'This list’s structure is being updated. Try again in a moment.';
    default:
      return messageFor(result?.error);
  }
}

/** The name of the group `id` among `groups` of a resolved type and the groups inside them, or `null`. */
export function groupName(groups, id) {
  for (const group of groups) {
    const name = group.id === id ? group.name : groupName(group.groups, id);
    if (name) return name;
  }
  return null;
}

/** Keeps a quiet structure notice current without polling more often than every ten seconds. */
export function createStructureWatcher(load, show, {
  setTimer = globalThis.setTimeout,
  clearTimer = globalThis.clearTimeout,
} = {}) {
  let pending = false;
  let stalled = false;
  let timer = null;

  const cancel = () => {
    if (timer === null) return;
    clearTimer(timer);
    timer = null;
  };
  const schedule = () => {
    cancel();
    if (!pending) return;
    // Migrations that all stopped with an error wait for a person, so they are looked at less often.
    timer = setTimer(async () => {
      timer = null;
      await refresh();
    }, stalled ? 60_000 : 10_000);
  };
  // `details` is what the list said besides: the migrations that are copying, and how many items are
  // flagged. While a migration is unfinished the notice is kept current too.
  const apply = (value, details = undefined) => {
    const migrations = details?.migrations ?? [];
    pending = Boolean(value) || migrations.length > 0;
    stalled = !value && migrations.length > 0 && migrations.every((each) => each.state === 'failed');
    show(Boolean(value), details);
    schedule();
  };
  const refresh = async () => {
    cancel();
    try {
      const result = await load();
      if (result?.ok) apply(result.pending, result);
      else schedule();
      return result;
    } catch {
      schedule();
      return { ok: false };
    }
  };

  return { apply, refresh };
}

/** Keeps independent list-bin cursors per stage and appends each following page. */
export function createBinPager(stages, request) {
  let pages = new Map();
  const snapshot = () => ({
    ok: true,
    entries: stages.flatMap((stage) => pages.get(stage)?.entries ?? []),
    more: stages.some((stage) => pages.get(stage)?.more),
  });
  const load = async (reset) => {
    const nextPages = reset ? new Map() : new Map(pages);
    const wanted = stages.filter((stage) => !nextPages.has(stage) || nextPages.get(stage).more);
    const answers = await Promise.all(wanted.map(async (stage) => ({
      stage,
      answer: await request(stage, nextPages.get(stage)?.next ?? null),
    })));
    const failed = answers.find(({ answer }) => !answer.ok);
    if (failed) return { ok: false, error: failed.answer.error };
    for (const { stage, answer } of answers) {
      const previous = nextPages.get(stage)?.entries ?? [];
      nextPages.set(stage, {
        entries: [...previous, ...(answer.data?.entries ?? [])],
        more: Boolean(answer.data?.more),
        next: answer.data?.next ?? null,
      });
    }
    pages = nextPages;
    return snapshot();
  };
  return {
    reset: () => load(true),
    more: () => load(false),
  };
}

/**
 * The versions of the item that `current()` names as `{ id, version }`, drawn in the elements `list`,
 * `error` and the button `more`.
 *
 * `request(method, path, body)` is `api` of common.js. `nameOf(id)` is the name of a column or a group,
 * or `null`. `mayRestore()` resolves to what the person agreed to lose for it, in a form of the page's
 * own, or to something false when nothing may be restored. `restored(data, agreement)` and
 * `conflict(data, agreement)` take the server's answer and that; `say(text)` comes after the first is
 * done. Returns `{ open(), reload(), clear() }`; `clear` takes away what is shown when another item is.
 */
export function createHistory({
  request, listId, canEdit, nameOf, current, restored, conflict, say, mayRestore = null, list, error, more,
}) {
  let before = null;
  let generation = 0;

  async function load(replace) {
    const own = ++generation;
    showMessage(error, '');
    const from = before ? `&before=${seg(before)}` : '';
    const result = await request('GET', `/lists/${seg(listId())}/items/${seg(current().id)}/history?limit=50${from}`);
    if (own !== generation) return;
    if (!result.ok) {
      showMessage(error, listErrorMessage(result));
      return;
    }
    const versions = result.data.versions ?? [];
    const rows = versions.map(makeRow);
    if (replace) list.replaceChildren(...rows);
    else list.append(...rows);
    before = versions.at(-1)?.version ?? null;
    more.hidden = !result.data.more;
  }

  function makeRow(version) {
    const names = (version.changed ?? []).map((id) => nameOf(id) ?? 'Structure').join(', ') || 'Item';
    const restore = h('button', {
      type: 'button',
      class: 'plain small',
      hidden: !canEdit() || version.version === current().version,
    }, 'Restore');
    restore.addEventListener('click', () => restoreVersion(version.version, restore));
    return h('li', {},
      h('span', { class: 'grow' },
        h('strong', {}, formatDate(version.at)),
        h('br'),
        h('small', {}, `${version.by?.name ?? 'Someone'} · ${names}`)),
      restore);
  }

  async function restoreVersion(from, button) {
    const agreement = mayRestore ? await mayRestore() : true;
    if (!agreement) return;
    const { id, version } = current();
    button.disabled = true;
    const result = await request('POST', `/lists/${seg(listId())}/items/${seg(id)}/restore`, { from, version });
    button.disabled = false;
    if (result.ok) {
      await restored(result.data, agreement);
      say(result.data.unchanged ? 'Already the same as this version' : 'That version was restored as a new version.');
    } else if (result.status === 409 && result.error === 'item_changed') {
      conflict(result.data, agreement);
    } else {
      showMessage(error, listErrorMessage(result));
    }
  }

  function reload() {
    before = null;
    return load(true);
  }

  function clear() {
    // An answer that is still on its way is about what was shown.
    generation += 1;
    before = null;
    list.replaceChildren();
    showMessage(error, '');
    more.hidden = true;
  }

  more.addEventListener('click', () => load(false));
  return {
    open() {
      list.replaceChildren();
      return reload();
    },
    reload,
    clear,
  };
}

/**
 * The list's deleted items, drawn in the elements `list`, `error`, `empty` and the button `more`.
 * `can()` gives the person's permissions on the list. `changed()` reads the items again after one came
 * back, `say(text)` tells what was done, and `focusPanel()` takes the focus when no entry can. Returns
 * `{ open() }`.
 */
export function createBin({ request, listId, can, changed, say, focusPanel, list, error, empty, more }) {
  let pager = null;

  async function load(reset = true) {
    showMessage(error, '');
    const first = reset || !pager;
    if (first) {
      pager = createBinPager(can().manage ? [1, 2] : [1], (stage, before) => {
        const cursor = before ? `&before=${seg(before)}` : '';
        return request('GET', `/lists/${seg(listId())}/bin?stage=${stage}${cursor}`);
      });
    }
    more.disabled = true;
    const result = await (first ? pager.reset() : pager.more());
    more.disabled = false;
    if (!result.ok) {
      showMessage(error, listErrorMessage(result));
      return;
    }
    list.replaceChildren(...result.entries.map(makeRow));
    empty.hidden = result.entries.length !== 0;
    more.hidden = !result.more;
  }

  function makeRow(entry) {
    const button = (text, kind, shown, run) => {
      const made = h('button', { type: 'button', class: `${kind} small`, hidden: !shown }, text);
      made.addEventListener('click', () => run(entry, made));
      return made;
    };
    const by = typeof entry.deleted_by === 'string' ? entry.deleted_by : entry.deleted_by?.name;
    return h('li', {},
      h('span', { class: 'grow' },
        h('strong', {}, entry.damaged ? '(damaged)' : (entry.title || 'Untitled item')),
        h('br'),
        h('small', {}, `Stage ${entry.stage} · deleted ${formatDate(entry.deleted_at)}${by ? ` by ${by}` : ''}`)),
      button('Restore', 'plain', can().delete, restore),
      button('Move to second stage', 'plain', can().delete && entry.stage === 1, moveOn),
      button('Purge', 'danger', can().manage && entry.stage === 2, purge));
  }

  // Does something to an entry. Returns whether it was done; the reason it was not is shown.
  async function act(entry, action, button) {
    button.disabled = true;
    const result = await request('POST', `/lists/${seg(listId())}/bin/${seg(entry.item)}/${action}`);
    button.disabled = false;
    if (!result.ok) showMessage(error, listErrorMessage(result));
    return result.ok;
  }

  // Reads the entries again after something was done with `button`. They are drawn anew, which takes the
  // focus away with it. Unless the person has moved it by then, it goes to the entry now at that place.
  async function loadAfter(button) {
    const place = [...list.children].indexOf(button.closest('li'));
    await load();
    const focused = document.activeElement;
    if (focused && focused !== document.body) return;
    const rows = [...list.children];
    const row = rows[Math.max(place, 0)] ?? rows.at(-1);
    const next = [...(row?.querySelectorAll('button') ?? [])].find((each) => !each.hidden && !each.disabled);
    if (next) next.focus();
    else focusPanel();
  }

  async function restore(entry, button) {
    if (!(await act(entry, 'restore', button))) return;
    await Promise.all([loadAfter(button), changed()]);
    say('The item was restored.');
  }

  async function moveOn(entry, button) {
    if (!(await act(entry, 'second-stage', button))) return;
    await loadAfter(button);
    say('The item was moved to the second recycle-bin stage.');
  }

  async function purge(entry, button) {
    const text = `Purge ${entry.title || 'this item'}? Its row will be removed, while Git keeps its history.`;
    if (!(await confirmDialog(text, 'Purge item'))) {
      button.focus();
      return;
    }
    if (!(await act(entry, 'purge', button))) return;
    await loadAfter(button);
    say('The item was purged.');
  }

  more.addEventListener('click', () => load(false));
  return { open: () => load() };
}
