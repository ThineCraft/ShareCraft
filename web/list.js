// One list: a newest-first page of items, with the item form, History and the list's own bin.

import {
  api,
  confirmDialog,
  formatDate,
  h,
  messageFor,
  queryId,
  regionalSettings,
  requireMe,
  seg,
  setupTopbar,
  showCrumbs,
  showMessage,
  siteChrome,
} from './common.js';
import { addEntry, formModel, moveEntry, removeEntry, toInput } from './list-form.js';
import { conflictReloadOptions, hydrateResolved, visibleRootFields } from './list-page-model.js';
import { dateTimeInput, dateTimeValue, formatValue, parseInput, shownText } from './list-values.js';

const $ = (id) => document.getElementById(id);
const PAGE_SIZE = 50;
const MISSING = 'This list does not exist, or you do not have access to it.';

let me;
let listId;
let listInfo;
let resolved;
let columns = new Map();
let visibleFields = [];
let pageOffset = 0;
let pageTotal = 0;
let editorModel = null;
let editorItemId = null;
let editorVersion = null;
let editorDirty = false;
let fieldReaders = [];
let controlNumber = 0;
let historyBefore = null;
let peopleCache = null;
let lookupCache = new Map();
let returnFocus = null;
let conflictItem = null;

await boot();

async function boot() {
  wirePage();
  me = await requireMe();
  setupTopbar(me, $('error'));
  listId = queryId(location.search);
  if (!listId) return fail(MISSING);
  const here = await showCrumbs($('crumbs'), listId, { linkLast: false });
  if (!here) return fail(MISSING);
  const answer = await api('GET', `/lists/${seg(listId)}`);
  if (!answer.ok) return fail(answer.status === 404 ? MISSING : messageFor(answer.error));
  listInfo = answer.data;
  await siteChrome(listInfo.site, { currentId: listId, footer: true });
  const columnAnswer = await api('GET', `/columns?site=${seg(listInfo.site)}`);
  if (!columnAnswer.ok) return fail(messageFor(columnAnswer.error));
  columns = new Map(columnAnswer.data.map((column) => [column.id, column]));
  resolved = hydrateResolved(listInfo.resolved, columns);
  visibleFields = visibleRootFields(resolved);
  $('title').textContent = listInfo.name;
  $('type-name').textContent = `${listInfo.type.name} · newest first`;
  document.title = `${listInfo.name} — ShareCraft`;
  $('new-item').hidden = !listInfo.can.add;
  await loadItems();
}

function wirePage() {
  $('new-item').addEventListener('click', (event) => openNewItem(event.currentTarget));
  $('open-bin').addEventListener('click', (event) => openBin(event.currentTarget));
  $('previous-page').addEventListener('click', () => changePage(-1));
  $('next-page').addEventListener('click', () => changePage(1));
  $('close-item').addEventListener('click', closeItem);
  $('item-form').addEventListener('submit', saveItem);
  $('delete-item').addEventListener('click', deleteItem);
  $('item-history').addEventListener('click', openHistory);
  $('close-history').addEventListener('click', () => showPanel('item-panel'));
  $('more-history').addEventListener('click', () => loadHistory(false));
  $('close-bin').addEventListener('click', closeBin);
  $('reload-item').addEventListener('click', reloadItem);
  addEventListener('beforeunload', (event) => {
    if (!editorDirty) return;
    event.preventDefault();
    event.returnValue = '';
  });
}

function fail(text) {
  showMessage($('error'), text);
  throw new Error(text);
}

async function loadItems({ focus = null } = {}) {
  showMessage($('error'), '');
  const result = await api('GET', `/lists/${seg(listId)}/items?offset=${pageOffset}&limit=${PAGE_SIZE}`);
  if (!result.ok) return showMessage($('error'), messageFor(result.error));
  const items = Array.isArray(result.data?.items) ? result.data.items : [];
  pageTotal = Number(result.data?.total) || 0;
  if (items.length === 0 && pageTotal > 0 && pageOffset >= pageTotal) {
    pageOffset = Math.floor((pageTotal - 1) / PAGE_SIZE) * PAGE_SIZE;
    return loadItems({ focus });
  }
  if (pageTotal === 0) pageOffset = 0;
  drawTable(items);
  drawPager(items.length);
  if (focus && panels().every((panel) => panel.hidden)) findItemButton(focus)?.focus();
}

function itemRecord(row) {
  return row?.item && typeof row.item === 'object' ? row.item : row;
}

function drawTable(rows) {
  const headers = visibleFields.map((field) => h('th', { scope: 'col' }, field.column.name));
  if (headers.length === 0) headers.push(h('th', { scope: 'col' }, 'Item'));
  $('item-head').replaceChildren(...headers);
  $('items').replaceChildren(...rows.map(itemRow));
  $('items-empty').hidden = pageTotal !== 0;
  document.querySelector('.list-table').hidden = pageTotal === 0;
}

function itemRow(row) {
  const item = itemRecord(row);
  const fields = visibleFields.length ? visibleFields : [null];
  return h('tr', {}, ...fields.map((field, index) => {
    const text = field ? formatValue(field.column, item.values?.[field.column.id], regionalSettings().language, regionalSettings().timeZone) : 'Open item';
    if (index !== 0) return h('td', {}, text);
    const button = h('button', {
      type: 'button',
      class: 'list-item-open',
      'data-item-id': item.id,
      'aria-label': `Open ${text || 'item'}`,
    }, text || 'Untitled item');
    button.addEventListener('click', () => openItem(item.id, button));
    return h('td', {}, button);
  }));
}

function findItemButton(id) {
  return [...$('items').querySelectorAll('[data-item-id]')].find((button) => button.dataset.itemId === id);
}

function drawPager(count) {
  const first = pageTotal === 0 ? 0 : pageOffset + 1;
  const last = Math.min(pageOffset + count, pageTotal);
  $('page-status').textContent = `${first}–${last} of ${pageTotal}`;
  $('previous-page').disabled = pageOffset === 0;
  $('next-page').disabled = pageOffset + count >= pageTotal;
}

async function changePage(direction) {
  const next = Math.max(0, pageOffset + direction * PAGE_SIZE);
  if (next === pageOffset || next >= Math.max(pageTotal, 1)) return;
  pageOffset = next;
  await loadItems();
  $('items').querySelector('button')?.focus();
}

function panels() {
  return [$('item-panel'), $('history-panel'), $('bin-panel')];
}

function showPanel(id) {
  for (const panel of panels()) panel.hidden = panel.id !== id;
  document.body.classList.toggle('list-panel-open', Boolean(id));
  if (id) $(id).querySelector('h2')?.focus();
}

async function openNewItem(trigger) {
  if (!(await confirmDiscardChanges())) return;
  returnFocus = trigger;
  editorItemId = null;
  editorVersion = null;
  editorModel = formModel(resolved, null);
  editorDirty = false;
  drawItemForm();
  showPanel('item-panel');
}

async function openItem(id, trigger, { discard = true } = {}) {
  if (discard && !(await confirmDiscardChanges())) return;
  returnFocus = trigger ?? returnFocus;
  showMessage($('item-error'), '');
  const result = await api('GET', `/lists/${seg(listId)}/items/${seg(id)}`);
  if (!result.ok) return showMessage($('error'), messageFor(result.error));
  editorItemId = id;
  editorVersion = result.data.version;
  editorModel = formModel(resolved, { ...result.data.item, version: result.data.version });
  editorDirty = false;
  drawItemForm();
  showPanel('item-panel');
}

function drawItemForm(focus = null) {
  controlNumber = 0;
  fieldReaders = [];
  $('item-panel-title').textContent = editorItemId ? 'Edit item' : 'New item';
  $('item-panel-note').textContent = editorItemId ? `Version ${shortVersion(editorVersion)}` : listInfo.type.name;
  $('conflict').hidden = true;
  showMessage($('item-error'), '');
  $('delete-item').hidden = !editorItemId || !listInfo.can.delete;
  $('item-history').hidden = !editorItemId;
  $('save-item').hidden = editorItemId ? !listInfo.can.edit : !listInfo.can.add;
  $('item-fields').replaceChildren(
    renderFieldSet(editorModel.fields, 'Item'),
    ...editorModel.groups.map((group) => renderGroup(group, 0)),
  );
  if (focus) focusFormAction(focus);
}

function renderFieldSet(fields, label) {
  const section = h('div', { class: 'list-field-set', 'aria-label': label });
  for (const field of fields) {
    if (field.uses.hidden || !field.column) continue;
    section.append(fieldControl(field));
  }
  return section;
}

function renderGroup(group, depth) {
  const section = h('fieldset', { class: 'list-group', 'data-depth': depth });
  const legend = h('legend', {}, group.name);
  if (group.repeating) {
    const add = h('button', {
      type: 'button',
      class: 'plain small',
      'data-group-add': group.id,
      'data-group-parent-key': group.parentEntryKey ?? '',
    }, `Add ${group.name}`);
    add.addEventListener('click', () => addGroupEntry(group, null));
    legend.append(' ', add);
  }
  section.append(legend);
  if (group.entries.length === 0) section.append(h('p', { class: 'meta' }, `No ${group.name.toLowerCase()} yet.`));
  group.entries.forEach((entry, index) => section.append(renderEntry(group, entry, index, depth)));
  return section;
}

function renderEntry(group, entry, index, depth) {
  const article = h('section', { class: 'list-entry', 'data-entry-key': entry.key });
  if (group.repeating) {
    const actions = h('div', { class: 'entry-actions' }, h('strong', {}, `${group.name} ${index + 1}`));
    const up = entryButton('Up', `Move ${group.name} ${index + 1} up`, entry, 'up', index === 0, () => moveGroupEntry(entry.key, -1, 'up'));
    const down = entryButton('Down', `Move ${group.name} ${index + 1} down`, entry, 'down', index === group.entries.length - 1, () => moveGroupEntry(entry.key, 1, 'down'));
    const remove = entryButton('Remove', `Remove ${group.name} ${index + 1}`, entry, 'remove', false, () => removeGroupEntry(group, entry, index));
    actions.append(h('span', { class: 'spacer' }), up, down, remove);
    article.append(actions);
  }
  article.append(renderFieldSet(entry.fields, `${group.name} ${index + 1}`));
  for (const nested of entry.groups) {
    const nestedSection = renderGroup(nested, depth + 1);
    if (nested.repeating) {
      const add = nestedSection.querySelector('[data-group-add]');
      add.replaceWith(nestedAddButton(nested, entry));
    }
    article.append(nestedSection);
  }
  return article;
}

function nestedAddButton(group, parentEntry) {
  const button = h('button', {
    type: 'button',
    class: 'plain small',
    'data-group-add': group.id,
    'data-group-parent-key': parentEntry.key,
  }, `Add ${group.name}`);
  button.addEventListener('click', () => addGroupEntry(group, parentEntry.key));
  return button;
}

function entryButton(text, label, entry, action, disabled, run) {
  const button = h('button', {
    type: 'button',
    class: action === 'remove' ? 'ghost danger small' : 'plain small',
    'aria-label': label,
    'data-entry-action': action,
    'data-entry-key': entry.key,
    disabled,
  }, text);
  button.addEventListener('click', run);
  return button;
}

function addGroupEntry(group, parentEntryKey) {
  try {
    syncFormValues();
    editorModel = addEntry(editorModel, group.id, parentEntryKey);
    editorDirty = true;
    const added = groupAt(editorModel.groups, group.id, parentEntryKey)?.entries.at(-1);
    drawItemForm(added?.key ? { key: added.key, action: 'remove' } : null);
  } catch (error) {
    showMessage($('item-error'), error.message);
  }
}

function groupAt(groups, groupId, parentEntryKey) {
  for (const group of groups) {
    if (group.id === groupId && parentEntryKey === null) return group;
    for (const entry of group.entries) {
      if (entry.key === parentEntryKey) {
        const direct = entry.groups.find((nested) => nested.id === groupId);
        if (direct) return direct;
      }
      const nested = groupAt(entry.groups, groupId, parentEntryKey);
      if (nested) return nested;
    }
  }
  return null;
}

function moveGroupEntry(entryKey, delta, action) {
  syncFormValues();
  editorModel = moveEntry(editorModel, entryKey, delta);
  editorDirty = true;
  drawItemForm({ key: entryKey, action });
}

function removeGroupEntry(group, entry, index) {
  syncFormValues();
  const sibling = group.entries[index + 1] ?? group.entries[index - 1] ?? null;
  editorModel = removeEntry(editorModel, entry.key);
  editorDirty = true;
  drawItemForm(sibling?.key
    ? { key: sibling.key, action: 'remove' }
    : { group: group.id, parentKey: group.parentEntryKey });
}

function focusFormAction(target) {
  let button;
  if (target.key) {
    button = [...$('item-fields').querySelectorAll('[data-entry-action]')]
      .find((entry) => entry.dataset.entryKey === target.key && entry.dataset.entryAction === target.action);
  } else if (target.group) {
    button = [...$('item-fields').querySelectorAll('[data-group-add]')]
      .find((entry) => entry.dataset.groupAdd === target.group
        && entry.dataset.groupParentKey === (target.parentKey ?? ''));
  }
  button?.focus();
}

function fieldControl(field) {
  controlNumber += 1;
  const id = `list-field-${controlNumber}`;
  const errorId = `${id}-error`;
  const error = h('small', { id: errorId, class: 'msg field-error', hidden: true });
  const labelText = `${field.column.name}${field.uses.required ? ' (required)' : ''}`;
  const control = inputFor(field, id, errorId);
  const wrap = h('div', { class: 'field list-field' });
  if (field.column.kind.kind === 'yes_no') {
    wrap.append(h('span', { class: 'label' }, labelText), control.element, error);
  } else {
    wrap.append(h('label', { for: id }, labelText), control.element);
    if (field.column.kind.kind === 'currency') wrap.append(h('small', { class: 'meta' }, field.column.kind.code));
    wrap.append(error);
  }
  fieldReaders.push({ field, error, element: control.focus, read: control.read });
  return wrap;
}

function inputFor(field, id, errorId) {
  const kind = field.column.kind;
  const disabled = Boolean(field.uses.read_only);
  if (kind.kind === 'text') {
    const element = kind.multiline
      ? h('textarea', { id, class: 'short', maxlength: kind.max_length, disabled, 'aria-describedby': errorId }, field.value ?? '')
      : h('input', { id, type: 'text', maxlength: kind.max_length, value: field.value ?? '', disabled, 'aria-describedby': errorId });
    dirtyOnInput(element, field, () => element.value);
    return { element, focus: element, read: () => element.value };
  }
  if (kind.kind === 'number' || kind.kind === 'currency') {
    const element = h('input', { id, type: 'text', inputmode: 'decimal', value: field.value ?? '', disabled, 'aria-describedby': errorId });
    dirtyOnInput(element, field, () => element.value);
    return { element, focus: element, read: () => element.value };
  }
  if (kind.kind === 'date') {
    const timeZone = regionalSettings().timeZone;
    const initialValue = field.value;
    const initialInput = kind.time ? dateTimeInput(initialValue, timeZone) : field.value ?? '';
    const element = h('input', {
      id,
      type: kind.time ? 'datetime-local' : 'date',
      value: initialInput,
      step: kind.time ? 1 : null,
      disabled,
      'aria-describedby': errorId,
    });
    const read = () => {
      if (!kind.time) return element.value;
      if (element.value === initialInput) return initialValue ?? '';
      return dateTimeValue(element.value, timeZone) ?? element.value;
    };
    dirtyOnInput(element, field, read);
    return { element, focus: element, read };
  }
  if (kind.kind === 'yes_no') {
    const element = h('input', { id, type: 'checkbox', role: 'switch', checked: field.value === true, disabled, 'aria-describedby': errorId });
    const read = () => element.checked;
    syncOn(element, 'change', field, read);
    return { element: h('label', { class: 'check switch', for: id }, element, h('span', {}, 'Yes')), focus: element, read };
  }
  if (kind.kind === 'choice' && kind.multiple) {
    const chosen = new Set(Array.isArray(field.value) ? field.value : []);
    const checks = kind.choices.map((choice, index) => {
      const checkId = `${id}-${index}`;
      const input = h('input', { id: checkId, type: 'checkbox', value: choice.value, checked: chosen.has(choice.value), disabled });
      return h('label', { class: 'check', for: checkId }, input, h('span', {}, choice.value));
    });
    const set = h('fieldset', { id, class: 'choice-set compact', 'aria-describedby': errorId }, h('legend', { class: 'visually-hidden' }, field.column.name), ...checks);
    const read = () => [...set.querySelectorAll('input:checked')].map((input) => input.value);
    for (const input of set.querySelectorAll('input')) syncOn(input, 'change', field, read);
    return { element: set, focus: checks[0]?.querySelector('input') ?? set, read };
  }
  if (kind.kind === 'choice') {
    const select = h('select', { id, disabled, 'aria-describedby': errorId }, h('option', { value: '' }, 'Choose…'), ...kind.choices.map((choice) => h('option', { value: choice.value }, choice.value)));
    select.value = field.value ?? '';
    const read = () => select.value;
    syncOn(select, 'change', field, read);
    return { element: select, focus: select, read };
  }
  if (kind.kind === 'person') return searchControl(field, id, errorId, personOptions, 'Search people', 'name', Boolean(kind.multiple));
  if (kind.kind === 'lookup') return searchControl(field, id, errorId, (query) => lookupOptions(kind, query), 'Search items', 'shown', false);
  const unsupported = h('input', { id, type: 'text', value: '', disabled: true, 'aria-describedby': errorId });
  return { element: unsupported, focus: unsupported, read: () => null };
}

function dirtyOnInput(element, field, read) {
  syncOn(element, 'input', field, read);
}

function syncOn(element, eventName, field, read) {
  element.addEventListener(eventName, () => {
    field.value = read();
    markDirty();
  });
}

function markDirty() {
  editorDirty = true;
}

function searchControl(field, id, errorId, find, placeholder, shownKey, multiple) {
  let selected = multiple ? (Array.isArray(field.value) ? structuredClone(field.value) : []) : field.value ? [structuredClone(field.value)] : [];
  const input = h('input', { id, type: 'search', role: 'combobox', 'aria-autocomplete': 'list', 'aria-expanded': 'false', autocomplete: 'off', placeholder, 'aria-describedby': errorId, disabled: field.uses.read_only });
  const listbox = h('ul', { class: 'combo-options list-search-options', role: 'listbox', hidden: true });
  const picked = h('ul', { class: 'list picked-values', 'aria-label': `Chosen ${field.column.name}` });
  function drawPicked(focusAt = null) {
    picked.replaceChildren(...selected.map((entry, index) => {
      const remove = h('button', { type: 'button', class: 'ghost small', 'aria-label': `Remove ${entry[shownKey]}` }, 'Remove');
      remove.addEventListener('click', () => {
        selected.splice(index, 1);
        field.value = multiple ? structuredClone(selected) : selected[0] ?? null;
        markDirty();
        drawPicked(Math.min(index, selected.length - 1));
      });
      return h('li', {}, h('span', { class: 'grow' }, entry[shownKey]), field.uses.read_only ? null : remove);
    }));
    if (focusAt !== null && selected.length) picked.querySelectorAll('button')[focusAt]?.focus();
  }
  async function drawOptions() {
    const options = await find(input.value.trim());
    const chosenIds = new Set(selected.map((entry) => entry.id));
    const available = options.filter((entry) => !chosenIds.has(entry.id));
    listbox.replaceChildren(...available.map((entry) => {
      const button = h('button', { type: 'button', role: 'option' }, entry[shownKey]);
      button.addEventListener('click', () => {
        selected = multiple ? [...selected, structuredClone(entry)] : [structuredClone(entry)];
        input.value = '';
        field.value = multiple ? structuredClone(selected) : structuredClone(selected[0]);
        markDirty();
        drawPicked();
        hideOptions();
        input.focus();
      });
      return h('li', { role: 'presentation' }, button);
    }), ...(available.length ? [] : [h('li', { class: 'combo-empty', role: 'presentation' }, 'No matches.') ]));
    listbox.hidden = false;
    input.setAttribute('aria-expanded', 'true');
  }
  function hideOptions() {
    listbox.hidden = true;
    input.setAttribute('aria-expanded', 'false');
  }
  input.addEventListener('input', () => {
    drawOptions();
  });
  input.addEventListener('focus', drawOptions);
  input.addEventListener('keydown', (event) => {
    if (event.key === 'Escape') hideOptions();
    if (event.key === 'ArrowDown') {
      event.preventDefault();
      listbox.querySelector('button')?.focus();
    }
  });
  listbox.addEventListener('keydown', (event) => {
    const options = [...listbox.querySelectorAll('button')];
    const at = options.indexOf(document.activeElement);
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      options[Math.max(0, Math.min(options.length - 1, at + (event.key === 'ArrowDown' ? 1 : -1)))]?.focus();
    } else if (event.key === 'Escape') {
      hideOptions();
      input.focus();
    }
  });
  drawPicked();
  return {
    element: h('div', { class: 'list-search' }, input, listbox, picked),
    focus: input,
    read: () => multiple ? structuredClone(selected) : structuredClone(selected[0] ?? null),
  };
}

async function personOptions(query) {
  if (peopleCache === null) {
    const result = me?.is_admin ? await api('GET', '/admin/users') : null;
    peopleCache = result?.ok ? result.data.filter((person) => !person.disabled).map((person) => ({ id: person.id, name: person.name })) : [];
    if (me?.id && !peopleCache.some((person) => person.id === me.id)) peopleCache.push({ id: me.id, name: me.name });
  }
  const term = query.toLocaleLowerCase();
  return peopleCache.filter((person) => person.name.toLocaleLowerCase().includes(term)).slice(0, 20);
}

async function lookupOptions(kind, query) {
  if (!lookupCache.has(kind.list)) {
    const result = await api('GET', `/lists/${seg(kind.list)}/items?offset=0&limit=200`);
    const options = result.ok ? result.data.items.map((row) => {
      const item = itemRecord(row);
      return { id: item.id, list: kind.list, shown: shownText(item.values?.[kind.shown]) };
    }) : [];
    lookupCache.set(kind.list, options);
  }
  const term = query.toLocaleLowerCase();
  return lookupCache.get(kind.list).filter((entry) => entry.shown.toLocaleLowerCase().includes(term)).slice(0, 20);
}

function readForm() {
  let firstInvalid = null;
  for (const reader of fieldReaders) {
    reader.error.hidden = true;
    let raw;
    try {
      raw = reader.read();
    } catch {
      raw = null;
    }
    const parsed = parseInput(reader.field.column, raw);
    let reason = parsed.ok ? '' : parsed.reason;
    if (!reason && reader.field.uses.required && emptyValue(parsed.value)) reason = 'This value is required.';
    if (reason) {
      reader.error.textContent = reason;
      reader.error.hidden = false;
      firstInvalid ??= reader;
    } else reader.field.value = parsed.value;
  }
  firstInvalid?.element.focus();
  return firstInvalid === null;
}

function syncFormValues() {
  for (const reader of fieldReaders) {
    try {
      reader.field.value = reader.read();
    } catch {
      // Keep the previous raw value if a control is between valid browser states.
    }
  }
}

function emptyValue(value) {
  return value === null || value === undefined || value === '' || (Array.isArray(value) && value.length === 0);
}

async function saveItem(event) {
  event.preventDefault();
  showMessage($('item-error'), '');
  if (!readForm()) return;
  const body = toInput(editorModel);
  if (editorItemId) body.version = editorVersion;
  $('save-item').disabled = true;
  const result = editorItemId
    ? await api('PUT', `/lists/${seg(listId)}/items/${seg(editorItemId)}`, body)
    : await api('POST', `/lists/${seg(listId)}/items`, body);
  $('save-item').disabled = false;
  if (!result.ok) {
    if (result.status === 409 && result.error === 'item_changed') return showConflict(result.data);
    if (result.error === 'invalid_value' && result.data?.column) showColumnError(result.data.column, result.data.reason);
    else showMessage($('item-error'), messageFor(result.error));
    return;
  }
  editorItemId = result.data.item.id;
  editorVersion = result.data.version;
  editorModel = formModel(resolved, { ...result.data.item, version: editorVersion });
  editorDirty = false;
  drawItemForm();
  await loadItems({ focus: editorItemId });
  showMessage($('status'), 'The item was saved.');
}

function showColumnError(columnId, reason) {
  const reader = fieldReaders.find((entry) => entry.field.column.id === columnId);
  if (!reader) return showMessage($('item-error'), reason || 'Check this item and try again.');
  reader.error.textContent = reason || 'Check this value.';
  reader.error.hidden = false;
  reader.element.focus();
}

function showConflict(data) {
  conflictItem = data?.item && data?.version ? { item: data.item, version: data.version } : null;
  const name = savedByName(data) || 'Someone';
  $('conflict-text').textContent = `${name} saved this item meanwhile`;
  $('conflict').hidden = false;
  $('reload-item').focus();
}

function savedByName(data) {
  const candidates = [
    data?.by,
    data?.saved_by,
    data?.item?.changed?.by,
    data?.item?.modified?.by,
    data?.item?.created?.by,
  ];
  for (const candidate of candidates) {
    if (typeof candidate === 'string' && candidate) return candidate;
    if (typeof candidate?.name === 'string' && candidate.name) return candidate.name;
  }
  return null;
}

async function reloadItem() {
  if (!editorItemId) return;
  editorDirty = false;
  if (conflictItem) {
    const current = conflictItem;
    conflictItem = null;
    editorVersion = current.version;
    editorModel = formModel(resolved, { ...current.item, version: current.version });
    drawItemForm();
    showPanel('item-panel');
    return;
  }
  await openItem(editorItemId, returnFocus, conflictReloadOptions());
}

async function deleteItem() {
  if (!editorItemId || !listInfo.can.delete) return;
  if (!(await confirmDialog('Delete this item? It will move to this list’s recycle bin.', 'Delete item'))) return $('delete-item').focus();
  const id = editorItemId;
  const result = await api('DELETE', `/lists/${seg(listId)}/items/${seg(id)}?version=${seg(editorVersion)}`);
  if (!result.ok) {
    if (result.status === 409 && result.error === 'item_changed') return showConflict(result.data);
    return showMessage($('item-error'), messageFor(result.error));
  }
  editorDirty = false;
  editorItemId = null;
  editorModel = null;
  showPanel(null);
  await loadItems();
  showMessage($('status'), 'The item was moved to the recycle bin.');
  $('open-bin').focus();
}

async function closeItem() {
  if (!(await confirmDiscardChanges())) return;
  editorDirty = false;
  showPanel(null);
  returnFocus?.isConnected && returnFocus.focus();
}

async function confirmDiscardChanges() {
  if (!editorDirty) return true;
  return confirmDialog('Discard the unsaved changes to this item?', 'Discard changes');
}

async function openHistory() {
  if (!editorItemId) return;
  historyBefore = null;
  $('history-list').replaceChildren();
  showPanel('history-panel');
  await loadHistory(true);
}

async function loadHistory(replace) {
  showMessage($('history-error'), '');
  const before = historyBefore ? `&before=${seg(historyBefore)}` : '';
  const result = await api('GET', `/lists/${seg(listId)}/items/${seg(editorItemId)}/history?limit=50${before}`);
  if (!result.ok) return showMessage($('history-error'), messageFor(result.error));
  const versions = result.data.versions ?? [];
  const rows = versions.map(historyRow);
  if (replace) $('history-list').replaceChildren(...rows);
  else $('history-list').append(...rows);
  historyBefore = versions.at(-1)?.version ?? null;
  $('more-history').hidden = !result.data.more;
}

function historyRow(version) {
  const names = (version.changed ?? []).map(nameOfStructure).join(', ') || 'Item';
  const restore = h('button', {
    type: 'button',
    class: 'plain small',
    hidden: !listInfo.can.edit || version.version === editorVersion,
  }, 'Restore');
  restore.addEventListener('click', () => restoreVersion(version.version, restore));
  return h('li', {},
    h('span', { class: 'grow' },
      h('strong', {}, formatDate(version.at)),
      h('br'),
      h('small', {}, `${version.by?.name ?? 'Someone'} · ${names}`),
    ),
    restore,
  );
}

function nameOfStructure(id) {
  return columns.get(id)?.name ?? findGroupName(resolved.root.groups, id) ?? 'Structure';
}

function findGroupName(groups, id) {
  for (const group of groups) {
    if (group.id === id) return group.name;
    const nested = findGroupName(group.groups, id);
    if (nested) return nested;
  }
  return null;
}

async function restoreVersion(from, button) {
  button.disabled = true;
  const result = await api('POST', `/lists/${seg(listId)}/items/${seg(editorItemId)}/restore`, { from, version: editorVersion });
  button.disabled = false;
  if (!result.ok) {
    if (result.status === 409 && result.error === 'item_changed') {
      showPanel('item-panel');
      return showConflict(result.data);
    }
    return showMessage($('history-error'), messageFor(result.error));
  }
  editorVersion = result.data.version;
  editorModel = formModel(resolved, { ...result.data.item, version: editorVersion });
  editorDirty = false;
  drawItemForm();
  showPanel('item-panel');
  await loadItems({ focus: editorItemId });
  showMessage($('status'), 'That version was restored as a new version.');
}

async function openBin(trigger) {
  if (!(await confirmDiscardChanges())) return;
  returnFocus = trigger;
  editorDirty = false;
  showPanel('bin-panel');
  await loadBin();
}

async function loadBin() {
  showMessage($('bin-error'), '');
  const answers = await Promise.all([
    api('GET', `/lists/${seg(listId)}/bin?stage=1`),
    ...(listInfo.can.manage ? [api('GET', `/lists/${seg(listId)}/bin?stage=2`)] : []),
  ]);
  const failed = answers.find((answer) => !answer.ok);
  if (failed) return showMessage($('bin-error'), messageFor(failed.error));
  const entries = answers.flatMap((answer) => answer.data.entries ?? []);
  $('bin-list').replaceChildren(...entries.map(binRow));
  $('bin-empty').hidden = entries.length !== 0;
}

function binRow(entry) {
  const restore = h('button', { type: 'button', class: 'plain small', hidden: !listInfo.can.delete }, 'Restore');
  restore.addEventListener('click', () => restoreFromBin(entry.item, restore));
  const secondStage = h('button', {
    type: 'button',
    class: 'plain small',
    hidden: !listInfo.can.delete || entry.stage !== 1,
  }, 'Move to second stage');
  secondStage.addEventListener('click', () => moveToSecondStage(entry, secondStage));
  const purge = h('button', { type: 'button', class: 'danger small', hidden: !listInfo.can.manage || entry.stage !== 2 }, 'Purge');
  purge.addEventListener('click', () => purgeFromBin(entry, purge));
  const by = typeof entry.deleted_by === 'string' ? entry.deleted_by : entry.deleted_by?.name;
  return h('li', {},
    h('span', { class: 'grow' },
      h('strong', {}, entry.title || 'Untitled item'),
      h('br'),
      h('small', {}, `Stage ${entry.stage} · deleted ${formatDate(entry.deleted_at)}${by ? ` by ${by}` : ''}`),
    ),
    restore,
    secondStage,
    purge,
  );
}

async function restoreFromBin(itemId, button) {
  button.disabled = true;
  const result = await api('POST', `/lists/${seg(listId)}/bin/${seg(itemId)}/restore`);
  button.disabled = false;
  if (!result.ok) return showMessage($('bin-error'), messageFor(result.error));
  await Promise.all([loadBin(), loadItems()]);
  showMessage($('status'), 'The item was restored.');
}

async function moveToSecondStage(entry, button) {
  button.disabled = true;
  const result = await api('POST', `/lists/${seg(listId)}/bin/${seg(entry.item)}/second-stage`);
  button.disabled = false;
  if (!result.ok) return showMessage($('bin-error'), messageFor(result.error));
  await loadBin();
  showMessage($('status'), 'The item was moved to the second recycle-bin stage.');
}

async function purgeFromBin(entry, button) {
  if (!(await confirmDialog(`Purge ${entry.title || 'this item'}? Its row will be removed, while Git keeps its history.`, 'Purge item'))) return button.focus();
  button.disabled = true;
  const result = await api('POST', `/lists/${seg(listId)}/bin/${seg(entry.item)}/purge`);
  button.disabled = false;
  if (!result.ok) return showMessage($('bin-error'), messageFor(result.error));
  await loadBin();
  showMessage($('status'), 'The item was purged.');
}

function closeBin() {
  showPanel(null);
  returnFocus?.isConnected && returnFocus.focus();
}

function shortVersion(version) {
  return typeof version === 'string' ? version.slice(0, 8) : 'new';
}
