// "Edit columns" on the list page: a panel in which a site manager changes the list's fields and groups,
// sees what the change would do to the items, and saves it as a new type for this list or as an update of
// the list's type. The panel keeps the edits as a tree and turns the difference into the server's `ListEdit`s.

import { api as defaultApi, h, messageFor, seg, showMessage } from './common.js';
import { diffFromParent, fromResolved } from './type-model.js';
import { openSaveDialog } from './structure-save.js';
import {
  KIND_CHOICES,
  checkControl,
  choiceNameOf,
  kindControls,
  kindFromChoice,
  selectControl,
  textControl,
  usesControls,
} from './kind-controls.js';

// The kinds and their controls are shared with the types page (kind-controls.js).
export { KIND_CHOICES, kindFromChoice };

export const CHANGED_TEXT = 'The columns of this list changed. Check the fields and save again.';

export const NOT_READ_TEXT = 'The columns of this list changed, but the new columns could not be read. Reload the page and try again.';

const kindLabel = (kind) => KIND_CHOICES.find(([name]) => name === choiceNameOf(kind))?.[1]
  ?? { person: 'Person', lookup: 'Lookup' }[kind?.kind] ?? 'Unknown';

const columnIds = (node, found = new Set()) => {
  for (const field of node.fields) found.add(field.column);
  for (const group of node.groups) columnIds(group, found);
  return found;
};

/**
 * The `ListEdit`s that turn the tree `original` into `edited`. `newColumns` maps the identifier of each
 * column made while editing to its `{name, description, group, kind}`; `kinds` maps a column's identifier
 * to the kind it is to become, `{kind, name, choice_renames}`. A removed column's kind change is dropped.
 */
export function editsFromTreeChanges({ original, edited, newColumns = new Map(), kinds = new Map() }) {
  const edits = [];
  const choice = (column) => (newColumns.has(column)
    ? { source: 'new', ...newColumns.get(column) }
    : { source: 'existing', id: column });
  const addField = (under, uses) => edits.push({ edit: 'add_field', under, column: choice(uses.column), uses });
  const addGroup = (under, group) => {
    edits.push({
      edit: 'add_group',
      under,
      group: { id: group.id, name: group.name, repeating: group.repeating, fields: [], groups: [] },
    });
    for (const field of group.fields) addField(group.id, field);
    for (const child of group.groups) addGroup(group.id, child);
  };
  const changes = diffFromParent(original, edited);
  // A field taken out of one place and added in another is a move: its column and its values stay.
  const taken = new Set(changes.filter((change) => change.change === 'remove').map((change) => change.id));
  const moved = new Set(changes.filter((change) => change.change === 'add_field' && taken.has(change.field.column))
    .map((change) => change.field.column));
  for (const change of changes) {
    if (change.change === 'remove') {
      if (!moved.has(change.id)) edits.push({ edit: 'remove', id: change.id });
    } else if (change.change === 'add_field' && moved.has(change.field.column)) {
      edits.push({ edit: 'move_field', column: change.field.column, to: change.under });
    } else if (change.change === 'add_field') addField(change.under, change.field);
    else if (change.change === 'add_group') addGroup(change.under, change.group);
    else if (change.change === 'change_use') edits.push({ edit: 'change_use', column: change.column, uses: change.field });
  }
  // A group that was single and is repeating now, or the other way round (its data is moved on saving).
  const originalGroups = new Map();
  const collectGroups = (node, into) => node.groups.forEach((group) => { into.set(group.id, group); collectGroups(group, into); });
  collectGroups(original, originalGroups);
  const editedGroups = new Map();
  collectGroups(edited, editedGroups);
  for (const [id, group] of editedGroups) {
    const before = originalGroups.get(id);
    if (before && before.repeating !== group.repeating) edits.push({ edit: 'set_repeating', group: id, repeating: group.repeating });
  }
  const present = columnIds(edited);
  for (const [column, change] of kinds) {
    if (!present.has(column)) continue;
    edits.push({
      edit: 'change_kind',
      column,
      kind: change.kind,
      name: change.name ?? null,
      choice_renames: change.choice_renames ?? {},
    });
  }
  return edits;
}

/** The sentence for a refused request of the panel. `result` is as `api` gives it. */
export function refusalText(result) {
  const reason = result?.data?.reason;
  switch (result?.error) {
    case 'type_changed':
      return CHANGED_TEXT;
    case 'invalid_structure':
      return typeof reason === 'string' && reason ? `These changes can’t be made: ${reason}.` : 'These changes can’t be made.';
    case 'no_conversion':
      return 'The values of one of the columns can’t be converted to that kind.';
    case 'kind_change_not_yet':
      return 'A group can be made repeating or single, or have a field moved into it or out of it, only when it is directly in the item, has no groups of its own (in any type that builds on this one) and belongs to this type, not to its parent type. A field can move only between the item and such a group.';
    case 'name_taken':
      return 'A type with that name exists already. Choose another name.';
    case 'forbidden':
      return 'You can’t change the columns of this list.';
    default:
      return messageFor(result?.error);
  }
}

const clone = (value) => structuredClone(value);
let lastId = 0;
const uid = (name) => `structure-${name}-${(lastId += 1)}`;

// A small modal form. `read()` gives `{ value }` or `{ error }`; resolves to the value, or to `null`.
function formDialog({ title, controls, submit, focus }) {
  return new Promise((resolve) => {
    const titleId = uid('title');
    const dialog = h('dialog', { 'aria-labelledby': titleId });
    const message = h('p', { role: 'alert', class: 'msg' });
    const cancel = h('button', { type: 'button', class: 'plain' }, 'Cancel');
    const form = h('form', { class: 'stack-wide' }, h('h2', { id: titleId }, title), ...controls.map((each) => each.node ?? each),
      message, h('div', { class: 'row end' }, cancel, h('button', { type: 'submit' }, submit.label)));
    dialog.append(form);
    let done = false;
    const finish = (value) => {
      if (done) return;
      done = true;
      if (dialog.open) dialog.close();
      dialog.remove();
      resolve(value);
    };
    cancel.addEventListener('click', () => finish(null));
    dialog.addEventListener('close', () => finish(null));
    form.addEventListener('submit', (event) => {
      event.preventDefault();
      const answer = submit.read();
      if (answer.error) {
        showMessage(message, answer.error);
        return;
      }
      finish(answer.value);
    });
    document.body.append(dialog);
    dialog.showModal();
    (focus?.() ?? cancel).focus();
  });
}

/**
 * The editor of a list's columns. `listId`, `listInfo` (`GET /api/lists/{id}`: `type`, `resolved`, `site`),
 * `columns` (the columns of the site's gallery by identifier) and `siteName` describe the list. `request`
 * is `api` of common.js. `hooks.say(text)` tells the person something and `hooks.saved(answer)` is called
 * once the save went through. Returns `{ open(opener) }`.
 */
export function createStructureEditor({ listId, listInfo, columns, siteName = '', request = defaultApi, hooks }) {
  let type = { ...listInfo.type };
  let resolved = listInfo.resolved;
  let base = fromResolved(resolved.root);
  let edited = clone(base);
  let newColumns = new Map();
  let kinds = new Map();
  let known = new Map();
  let opener = null;

  const dialog = h('dialog', { class: 'wide-dialog structure-edit', 'aria-labelledby': 'structure-edit-title' });
  const heading = h('h2', { id: 'structure-edit-title' }, 'Edit columns');
  const note = h('p', { class: 'meta' });
  const tree = h('div', { class: 'structure-tree' });
  const message = h('p', { role: 'alert', class: 'msg' });
  const cancel = h('button', { type: 'button', class: 'plain' }, 'Cancel');
  const saveButton = h('button', { type: 'button' }, 'Save');
  dialog.append(heading, note, tree, message, h('div', { class: 'row end' }, cancel, saveButton));
  document.body.append(dialog);

  const collect = (root) => {
    for (const field of root.fields ?? []) known.set(field.column.id, field.column);
    for (const group of root.groups ?? []) collect(group);
  };
  const learn = () => {
    known = new Map([...columns].filter(([, column]) => !column.replaced_by));
    collect(resolved.root);
  };
  const columnOf = (id) => newColumns.get(id) ?? known.get(id);
  const nameOf = (id) => kinds.get(id)?.name || columnOf(id)?.name || 'Unknown column';
  const edits = () => editsFromTreeChanges({ original: base, edited, newColumns, kinds });

  const findUse = (node, id) => node.fields.find((field) => field.column === id)
    ?? node.groups.map((group) => findUse(group, id)).find(Boolean);
  const groupAt = (node, id) => (id === null ? node : node.groups.map((group) => (group.id === id ? group : groupAt(group, id))).find(Boolean));
  const removeFrom = (node, id) => {
    node.fields = node.fields.filter((field) => field.column !== id);
    node.groups = node.groups.filter((group) => group.id !== id);
    node.groups.forEach((group) => removeFrom(group, id));
  };
  const hasColumn = (id) => columnIds(edited).has(id);

  // The tree.

  function button(text, label, run, className = 'plain small', key = null) {
    const made = h('button', { type: 'button', class: className, 'aria-label': label, 'data-key': key }, text);
    made.addEventListener('click', run);
    return made;
  }

  function fieldRow(field) {
    const id = field.column;
    const changed = kinds.get(id);
    const column = columnOf(id);
    const pending = [
      newColumns.has(id) ? 'New' : null,
      changed ? `Will become ${kindLabel(changed.kind)}, converting its values` : null,
    ].filter(Boolean);
    const marks = [
      field.required ? 'Required' : '', field.unique ? 'Unique' : '', field.hidden ? 'Hidden' : '',
      field.read_only ? 'Read-only' : '', field.indexed ? 'Indexed' : '',
    ].filter(Boolean);
    const name = nameOf(id);
    const actions = h('span', { class: 'actions' },
      button('Settings', `Settings of ${name}`, () => editUse(id), 'plain small', `use ${id}`),
      button('Change kind', `Change the kind of ${name}`, () => changeKind(id), 'plain small', `kind ${id}`),
      button('Move', `Move ${name} into another group or to the item`, () => moveField(id), 'plain small', `move ${id}`),
      button('Remove', `Remove ${name}`, () => removeNode(id), 'ghost danger small', `remove ${id}`));
    const settings = actions.firstElementChild;
    if (changed) {
      settings.disabled = true;
      actions.querySelector('button[data-key^="move "]').disabled = true;
    }
    return h('li', {}, h('span', { class: 'grow' },
      h('strong', {}, name), h('br'),
      h('small', {}, [kindLabel(column?.kind), ...marks].join(' · ')),
      pending.length ? h('small', { class: 'row-pending' }, ` · ${pending.join(' · ')}`) : null,
      changed ? h('small', { class: 'row-pending' }, h('br'), 'Settings and moving are locked until the new kind is saved.') : null), actions);
  }

  // What a group switched in this editing will do when saved.
  const flipText = (group) => {
    const was = groupAt(base, group.id);
    if (!was || was.repeating === group.repeating) return '';
    return group.repeating
      ? 'Will become repeating; each item keeps its values as its first entry'
      : 'Will become single; each item keeps its first entry, and items with more are flagged';
  };

  function toggleRepeating(id) {
    const group = groupAt(edited, id);
    if (group) group.repeating = !group.repeating;
    draw(`repeating ${id}`);
  }

  function children(node, nested) {
    const items = [
      ...node.fields.map(fieldRow),
      ...node.groups.map((group) => h('li', { class: 'nav-item' },
        h('div', { class: 'row' }, h('span', { class: 'grow' }, h('strong', {}, group.name), h('br'),
          h('small', {}, group.repeating ? 'Repeating group' : 'Group'),
          flipText(group) ? h('small', { class: 'row-pending' }, ` · ${flipText(group)}`) : null), h('span', { class: 'actions' },
          nested || group.groups.length > 0 ? null : button(group.repeating ? 'Make single' : 'Make repeating',
            `${group.repeating ? 'Make single' : 'Make repeating'}: ${group.name}`, () => toggleRepeating(group.id), 'plain small', `repeating ${group.id}`),
          button('Add field', `Add a field to ${group.name}`, () => addFieldTo(group.id), 'plain small', `add-field ${group.id}`),
          button('Add group', `Add a group to ${group.name}`, () => addGroupTo(group.id), 'plain small', `add-group ${group.id}`),
          button('Remove', `Remove ${group.name}`, () => removeNode(group.id), 'ghost danger small', `remove ${group.id}`))),
        children(group, true))),
    ];
    if (items.length === 0) return h('p', { class: 'meta' }, nested ? 'No fields or groups.' : 'The item has no fields or groups yet.');
    return h('ul', { class: nested ? 'list nav-children' : 'list' }, ...items);
  }

  function draw(focusKey = null) {
    tree.replaceChildren(
      h('div', { class: 'toolbar' }, h('strong', {}, 'Item'),
        button('Add field', 'Add a field to the item', () => addFieldTo(null), 'plain small', 'add-field item'),
        button('Add group', 'Add a group to the item', () => addGroupTo(null), 'plain small', 'add-group item')),
      children(edited, false));
    const count = edits().length;
    note.textContent = count === 0
      ? `The columns of ‘${type.name}’. Change them here; nothing is saved until you press Save.`
      : `${count} ${count === 1 ? 'change' : 'changes'} waiting to be saved.`;
    saveButton.disabled = count === 0;
    if (focusKey) [...tree.querySelectorAll('button[data-key]')].find((each) => each.dataset.key === focusKey)?.focus();
  }

  // The changes.

  async function addFieldTo(under) {
    const taken = columnIds(edited);
    const available = [...known.values()].filter((column) => !taken.has(column.id));
    const NEW = '+new';
    const source = selectControl('Column', [
      ...available.map((column) => [column.id, `${column.name} — ${kindLabel(column.kind)}`]),
      [NEW, 'A new column…'],
    ], available[0]?.id ?? NEW);
    const name = textControl('Name of the new column', '', { maxlength: '120' });
    const kind = kindControls(null, { kinds: KIND_CHOICES });
    const uses = usesControls({ column: '', required: false, hidden: false, default: null, read_only: false, indexed: false, unique: false });
    // The settings of a new column are asked for only when one is made.
    const fresh = h('div', { class: 'stack-wide' }, name.node, ...kind.nodes);
    const sync = () => {
      fresh.hidden = source.select.value !== NEW;
    };
    source.select.addEventListener('change', sync);
    sync();
    const result = await formDialog({
      title: 'Add field',
      controls: [source, fresh, ...uses.nodes],
      focus: () => source.select,
      submit: {
        label: 'Add field',
        read() {
          const use = uses.read();
          if (source.select.value !== NEW) return { value: { existing: source.select.value, use } };
          const made = kind.read();
          if (made.error) return made;
          const typed = name.input.value.trim();
          if (typed === '') return { error: 'Give the new column a name.' };
          return { value: { fresh: { name: typed, kind: made.value }, use } };
        },
      },
    });
    if (!result) return draw(`add-field ${under ?? 'item'}`);
    const target = groupAt(edited, under);
    if (!target) return draw();
    let id = result.existing;
    if (result.fresh) {
      id = globalThis.crypto.randomUUID();
      newColumns.set(id, { name: result.fresh.name, description: '', group: 'General', kind: result.fresh.kind });
    }
    target.fields.push({ ...result.use, column: id });
    learn();
    return draw(`use ${id}`);
  }

  async function addGroupTo(under) {
    const name = textControl('Name', '', { maxlength: '120', required: true });
    const repeating = checkControl('Repeating group', false);
    const result = await formDialog({
      title: 'Add group',
      controls: [name, repeating],
      focus: () => name.input,
      submit: {
        label: 'Add group',
        read: () => (name.input.value.trim() === ''
          ? { error: 'Give the group a name.' }
          : { value: { name: name.input.value.trim(), repeating: repeating.input.checked } }),
      },
    });
    const target = groupAt(edited, under);
    if (!result || !target) return draw(`add-group ${under ?? 'item'}`);
    const id = globalThis.crypto.randomUUID();
    target.groups.push({ id, name: result.name, repeating: result.repeating, fields: [], groups: [] });
    return draw(`add-field ${id}`);
  }

  async function editUse(id) {
    const current = findUse(edited, id);
    if (!current) return draw();
    const uses = usesControls(current);
    const result = await formDialog({
      title: `Settings of ${nameOf(id)}`,
      controls: uses.nodes,
      focus: () => uses.nodes[0].querySelector('input'),
      submit: { label: 'Use these settings', read: () => ({ value: uses.read() }) },
    });
    if (result) Object.assign(current, result, { column: id });
    return draw(`use ${id}`);
  }

  async function changeKind(id) {
    // The editor starts from the pending change, if there is one, so it can be adjusted; the renames it
    // records are still from the column as it is saved, which is what the server converts from.
    const pending = kinds.get(id);
    const saved = columnOf(id)?.kind ?? null;
    const kind = kindControls(pending?.kind ?? saved, {
      kinds: KIND_CHOICES,
      saved,
      renames: pending?.choice_renames ?? {},
    });
    const name = textControl('New name (leave empty to keep it)', kinds.get(id)?.name ?? '', { maxlength: '120' });
    const result = await formDialog({
      title: pending ? `Change the kind of ${nameOf(id)} (will become ${kindLabel(pending.kind)})` : `Change the kind of ${nameOf(id)}`,
      controls: [...kind.nodes, name],
      focus: kind.focus,
      submit: {
        label: 'Change kind',
        read() {
          const made = kind.read();
          return made.error ? made : { value: { kind: made.value, renames: made.renames, name: name.input.value.trim() || null } };
        },
      },
    });
    if (result) {
      if (newColumns.has(id)) {
        // A column made in this editing has no values: it just is the other kind.
        const own = newColumns.get(id);
        newColumns.set(id, { ...own, kind: result.kind, name: result.name ?? own.name });
      } else {
        kinds.set(id, { kind: result.kind, name: result.name, choice_renames: result.renames });
      }
    }
    return draw(`kind ${id}`);
  }

  const ITEM = '+item';
  // Where a group's fields are stored: the nearest repeating group around it, `null` for the item
  // table (the item itself and single groups). `undefined` when there is no such group.
  const placeIn = (node, id, place = null) => {
    if (id === null) return null;
    for (const group of node.groups) {
      const here = group.repeating ? group.id : place;
      if (group.id === id) return here;
      const inner = placeIn(group, id, here);
      if (inner !== undefined) return inner;
    }
    return undefined;
  };
  // The places a field can be moved to, as far as the server builds it: the item and the groups
  // directly under it. A field moves freely within the item table (the item and its single groups),
  // and between that table and a repeating group that has no groups of its own, never from one
  // repeating group to another.
  const placesFor = (from) => {
    const current = placeIn(edited, from);
    const plainTop = (id) => edited.groups.some((top) => top.id === id && top.repeating && top.groups.length === 0);
    const toGroup = (group) => {
      if (group.id === from) return false;
      const there = group.repeating ? group.id : null;
      if (there === current) return !group.repeating;
      if (current === null) return plainTop(group.id);
      return !group.repeating && from === current && plainTop(current);
    };
    const toItem = from !== null && (current === null || (from === current && plainTop(current)));
    return [
      ...(toItem ? [[ITEM, 'The item']] : []),
      ...edited.groups.filter(toGroup).map((group) => [group.id, `${group.name}${group.repeating ? ' (repeating)' : ''}`]),
    ];
  };
  const containerOf = (node, id) => (node.fields.some((field) => field.column === id)
    ? node.id ?? null
    : node.groups.map((group) => containerOf(group, id)).find((found) => found !== undefined));

  async function moveField(id) {
    const current = findUse(edited, id);
    if (!current) return draw();
    const here = containerOf(edited, id) ?? null;
    const choices = placesFor(here);
    if (choices.length === 0) {
      showMessage(message, 'This column can’t move anywhere else: a column moves between the item (or a single group) and a repeating group that has no groups of its own.');
      return draw(`move ${id}`);
    }
    showMessage(message, '');
    const where = selectControl('Move to', choices, choices[0][0]);
    const result = await formDialog({
      title: `Move ${nameOf(id)}`,
      controls: [where],
      focus: () => where.select,
      submit: { label: 'Move', read: () => ({ value: { to: where.select.value === ITEM ? null : where.select.value } }) },
    });
    if (!result) return draw(`move ${id}`);
    const target = groupAt(edited, result.to);
    if (!target) return draw(`move ${id}`);
    removeFrom(edited, id);
    target.fields.push(current);
    return draw(`move ${id}`);
  }

  function removeNode(id) {
    const siblings = [...tree.querySelectorAll('button[data-key^="remove "]')].map((each) => each.dataset.key);
    const at = siblings.indexOf(`remove ${id}`);
    removeFrom(edited, id);
    newColumns.delete(id);
    kinds.delete(id);
    draw(siblings[at + 1] ?? siblings[at - 1] ?? 'add-field item');
  }

  // Reads the list again after its type changed, and keeps what was typed.
  async function reloadType() {
    const answer = await request('GET', `/lists/${seg(listId)}`);
    if (!answer.ok) return false;
    type = { ...answer.data.type };
    resolved = answer.data.resolved;
    base = fromResolved(resolved.root);
    learn();
    return true;
  }

  async function save() {
    showMessage(message, '');
    const list = edits();
    if (list.length === 0) return;
    saveButton.disabled = true;
    const checked = await request('POST', `/lists/${seg(listId)}/structure/check`, { type_version: type.version, edits: list });
    saveButton.disabled = false;
    if (!checked.ok) return stale(checked);
    const refused = checked.data.no_conversion ?? [];
    if (refused.length > 0) {
      const names = refused.map((each) => each.name).join(', ');
      showMessage(message, `The values of ${names} can’t be converted to the kind you chose.`);
      return undefined;
    }
    let result = null;
    const saved = await openSaveDialog({
      check: checked.data,
      siteName,
      submit: async (save) => {
        const answer = await request('PUT', `/lists/${seg(listId)}/structure`, { type_version: type.version, edits: list, save });
        if (answer.ok) {
          result = answer.data;
          return { ok: true };
        }
        if (answer.error === 'type_changed') {
          const text = (await reloadType()) ? CHANGED_TEXT : NOT_READ_TEXT;
          showMessage(message, text);
          return { ok: false, leave: true, message: text };
        }
        return { ok: false, message: refusalText(answer) };
      },
    });
    if (saved) {
      dialog.close();
      hooks.saved(result);
    } else {
      draw();
      // The edits stay; focus goes back to the control that asked to save.
      saveButton.focus();
    }
    return undefined;
  }

  async function stale(answer) {
    if (answer.error === 'type_changed') {
      const read = await reloadType();
      draw();
      showMessage(message, read ? CHANGED_TEXT : NOT_READ_TEXT);
    } else {
      showMessage(message, refusalText(answer));
    }
  }

  saveButton.addEventListener('click', save);
  cancel.addEventListener('click', () => dialog.close());
  // Escape reaches the dialog on top first. While another dialog is open above this one, this
  // one stays open with its edits, even if the browser grouped the two Escape presses.
  dialog.addEventListener('cancel', (event) => {
    const open = [...document.querySelectorAll('dialog[open]')];
    if (open.at(-1) !== dialog) event.preventDefault();
  });
  dialog.addEventListener('close', () => opener?.focus());

  return {
    open(from) {
      opener = from ?? null;
      edited = clone(base);
      newColumns = new Map();
      kinds = new Map();
      showMessage(message, '');
      learn();
      draw();
      dialog.showModal();
      tree.querySelector('button')?.focus();
    },
  };
}
