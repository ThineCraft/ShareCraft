// An item's history and a list's recycle bin. Both list pages use them; each page makes the elements
// they are drawn in and shows them. What can differ between requests (the list, the permissions, the
// item) is given as a function, so that a page can create these before it has loaded its list.

import { confirmDialog, formatDate, h, messageFor, seg, showMessage } from './common.js';
import { createBinPager } from './list-page-model.js';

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

/**
 * The versions of the item that `current()` names as `{ id, version }`, drawn in the elements `list`,
 * `error` and the button `more`.
 *
 * `request(method, path, body)` is `api` of common.js. `nameOf(id)` is the name of a column or a group,
 * or `null`. `mayRestore()` resolves to what the person agreed to lose for it, in a form of the page's
 * own, or to something false when nothing may be restored. `restored(data, agreement)` and
 * `conflict(data, agreement)` take the server's answer and that; `say(text)` comes after the first is
 * done. Returns `{ open(), reload() }`.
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

  more.addEventListener('click', () => load(false));
  return {
    open() {
      list.replaceChildren();
      return reload();
    },
    reload,
  };
}

/**
 * The list's deleted items, drawn in the elements `list`, `error`, `empty` and the button `more`.
 * `can()` gives the person's permissions on the list. `changed()` reads the items again after one came
 * back, and `say(text)` tells what was done. Returns `{ open() }`.
 */
export function createBin({ request, listId, can, changed, say, list, error, empty, more }) {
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

  async function restore(entry, button) {
    if (!(await act(entry, 'restore', button))) return;
    await Promise.all([load(), changed()]);
    say('The item was restored.');
  }

  async function moveOn(entry, button) {
    if (!(await act(entry, 'second-stage', button))) return;
    await load();
    say('The item was moved to the second recycle-bin stage.');
  }

  async function purge(entry, button) {
    const text = `Purge ${entry.title || 'this item'}? Its row will be removed, while Git keeps its history.`;
    if (!(await confirmDialog(text, 'Purge item'))) {
      button.focus();
      return;
    }
    if (!(await act(entry, 'purge', button))) return;
    await load();
    say('The item was purged.');
  }

  more.addEventListener('click', () => load(false));
  return { open: () => load() };
}
