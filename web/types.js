// Reusable columns and content types at organisation or site level. The page is deliberately
// button-driven: every structural edit, including ordering, works without dragging.

import {
  api,
  can,
  confirmDialog,
  h,
  messageFor,
  organisationChrome,
  regionalSettings,
  requireMe,
  seg,
  setupTopbar,
  showCrumbs,
  showMessage,
  siteChrome,
} from './common.js';
import { dateTimeInput, dateTimeValue } from './list-values.js';
import { setupMenu } from './menu.js';
import { createPickerSearch } from './picker-search.js';
import {
  addLocationLabel,
  currencyCodeProblem,
  lookupDefaultMatches,
  lookupDefaultQuery,
  movedFocusAction,
  typeSavedMessage,
} from './types-ui.js';
import {
  addField,
  addGroup,
  diffFromParent,
  emptyType,
  moveNode,
  removeNode,
  setUse,
} from './type-model.js';

const $ = (id) => document.getElementById(id);
const KIND_LABELS = Object.freeze({
  text: 'Text',
  number: 'Number',
  currency: 'Currency',
  date: 'Date',
  yes_no: 'Yes/no',
  choice: 'Choice',
  person: 'Person',
  lookup: 'Lookup',
});
const TYPE_ERRORS = Object.freeze({
  invalid_structure: 'The structure is not valid. Check for duplicate fields, missing parents, and the five-level group limit.',
  kind_change_not_yet: 'Whether an existing group repeats cannot be changed yet. Remove it and add a new group instead.',
  forbidden: 'You no longer have permission to change content types at this level.',
});
const COLUMN_ERRORS = Object.freeze({
  invalid_structure: 'Check the name and the settings for this kind, then try again.',
  kind_change_not_yet: 'The kind and its saved settings cannot be changed yet.',
  forbidden: 'You no longer have permission to change columns at this level.',
});
const MISSING_SITE = 'This site does not exist, or you do not have access to it.';

let me;
let siteId = null;
let siteInfo = null;
let columnRows = [];
let typeRows = [];
let editingColumn = null;
let editorRecord = null;
let editorState = null;
let editorParentTree = null;
let editorParentId = null;
let editorLocked = false;
let fieldTarget = null;
let groupTarget = null;
let addMenuNumber = 0;
let editorDirty = false;
let lookupLists = null;
let lookupListsLoading = null;
let fieldDefaultValue = null;

await boot();

async function boot() {
  wirePage();
  me = await requireMe();
  setupTopbar(me, $('error'));
  siteId = new URLSearchParams(location.search).get('site') || null;
  if (siteId) await bootSite();
  else await bootOrganisation();
  await Promise.all([loadColumns(), loadTypes()]);
}

function wirePage() {
  $('columns-tab').addEventListener('click', () => selectTab('columns'));
  $('types-tab').addEventListener('click', () => selectTab('types'));
  for (const tab of [$('columns-tab'), $('types-tab')]) tab.addEventListener('keydown', tabKey);
  $('new-column').addEventListener('click', () => openColumnDialog());
  $('new-type').addEventListener('click', startType);
  $('column-kind').addEventListener('change', drawKindSettings);
  $('column-form').addEventListener('submit', saveColumn);
  $('cancel-column').addEventListener('click', () => $('column-dialog').close());
  $('type-parent').addEventListener('change', changeParent);
  $('type-form').addEventListener('submit', saveType);
  $('cancel-type').addEventListener('click', closeTypeEditor);
  $('reload-type').addEventListener('click', reloadType);
  $('group-form').addEventListener('submit', finishGroup);
  $('cancel-group').addEventListener('click', () => $('group-dialog').close());
  $('field-form').addEventListener('submit', finishField);
  $('cancel-field').addEventListener('click', () => $('field-dialog').close());
  $('field-column').addEventListener('change', () => {
    fieldDefaultValue = null;
    describeDefault();
  });
  $('type-name').addEventListener('input', markEditorDirty);
  $('type-description').addEventListener('input', markEditorDirty);
  addEventListener('beforeunload', (event) => {
    if (!editorDirty) return;
    event.preventDefault();
    event.returnValue = '';
  });
}

async function bootOrganisation() {
  await organisationChrome();
  if (!me.is_admin) fail('Only administrators can manage organisation columns and content types.');
  $('crumbs').replaceChildren(h('a', { href: '/admin.html' }, 'Admin centre'));
  $('intro').textContent = 'Organisation columns and content types are available to every site.';
}

async function bootSite() {
  const here = await showCrumbs($('crumbs'), siteId);
  if (!here) fail(MISSING_SITE);
  const current = here.path.at(-1);
  if (current?.kind !== 'site') fail(MISSING_SITE);
  siteInfo = (await siteChrome(siteId)).site;
  if (!siteInfo) fail(MISSING_SITE);
  if (!can(here.access, 'manage_site')) fail('Only the owners of this site can manage its columns and content types.');
  $('title').textContent = `Columns and types of ${siteInfo.name}`;
  document.title = `${siteInfo.name} columns and types — ShareCraft`;
  $('intro').textContent = 'This page includes organisation definitions and the columns and types belonging only to this site.';
}

function fail(text) {
  showMessage($('error'), text);
  throw new Error(text);
}

function levelQuery() {
  return siteId ? `?site=${seg(siteId)}` : '';
}

function pageLevel() {
  return siteId ? { site: siteId } : 'org';
}

function ownsLevel(level) {
  return siteId ? level?.site === siteId : level === 'org';
}

function levelLabel(level) {
  if (level === 'org') return 'Organisation';
  if (level?.site === siteId) return siteInfo?.name ?? 'This site';
  return 'Site';
}

function selectTab(name) {
  showMessage($('status'), '');
  const columns = name === 'columns';
  $('columns-tab').setAttribute('aria-selected', String(columns));
  $('columns-tab').tabIndex = columns ? 0 : -1;
  $('types-tab').setAttribute('aria-selected', String(!columns));
  $('types-tab').tabIndex = columns ? -1 : 0;
  $('columns-panel').hidden = !columns;
  $('types-panel').hidden = columns;
}

function tabKey(event) {
  const tabs = [$('columns-tab'), $('types-tab')];
  const at = tabs.indexOf(event.currentTarget);
  let next = null;
  if (event.key === 'ArrowLeft') next = (at + tabs.length - 1) % tabs.length;
  if (event.key === 'ArrowRight') next = (at + 1) % tabs.length;
  if (event.key === 'Home') next = 0;
  if (event.key === 'End') next = tabs.length - 1;
  if (next === null) return;
  event.preventDefault();
  selectTab(next === 0 ? 'columns' : 'types');
  tabs[next].focus();
}

async function loadColumns() {
  const result = await api('GET', `/columns${levelQuery()}`);
  if (!result.ok) {
    showMessage($('error'), messageFor(result.error));
    return;
  }
  columnRows = result.data;
  drawColumns();
}

function drawColumns() {
  $('columns').replaceChildren(...columnRows.map(columnRow));
  $('columns-empty').hidden = columnRows.length !== 0;
  $('columns').closest('table').hidden = columnRows.length === 0;
}

function columnRow(column) {
  const edit = ownsLevel(column.level)
    ? h('button', { type: 'button', class: 'plain small', 'aria-label': `Edit ${column.name}` }, 'Edit')
    : null;
  edit?.addEventListener('click', () => openColumnDialog(column));
  return h(
    'tr',
    {},
    h('th', { scope: 'row' }, column.name),
    h('td', {}, kindLabel(column.kind)),
    h('td', {}, column.group || '—'),
    h('td', {}, levelLabel(column.level)),
    h('td', {}, edit ?? h('span', { class: 'meta' }, 'Inherited')),
  );
}

function kindLabel(kind) {
  const base = KIND_LABELS[kind?.kind] ?? 'Unknown';
  if (kind?.kind === 'currency' && kind.code) return `${base} (${kind.code})`;
  if (kind?.kind === 'text') return `${base}, ${kind.multiline ? 'several lines' : 'one line'}`;
  if (kind?.kind === 'choice' && kind.multiple) return `${base}, several`;
  if (kind?.kind === 'person' && kind.multiple) return `${base}, several`;
  if (kind?.kind === 'date' && kind.time) return `${base} and time`;
  return base;
}

function openColumnDialog(column = null) {
  showMessage($('status'), '');
  editingColumn = column;
  $('column-dialog-title').textContent = column ? `Edit ${column.name}` : 'New column';
  $('save-column').textContent = column ? 'Save column' : 'Add column';
  $('column-name').value = column?.name ?? '';
  $('column-description').value = column?.description ?? '';
  $('column-group').value = column?.group ?? '';
  $('column-kind').value = column?.kind?.kind ?? 'text';
  $('column-kind').disabled = Boolean(column);
  $('kind-fixed').hidden = !column;
  showMessage($('column-message'), '');
  drawKindSettings();
  $('column-dialog').showModal();
  $('column-name').focus();
}

function drawKindSettings() {
  const kindName = editingColumn?.kind?.kind ?? $('column-kind').value;
  const kind = editingColumn?.kind ?? defaultKind(kindName);
  const disabled = Boolean(editingColumn);
  const controls = [];
  if (kindName === 'text') {
    controls.push(checkControl('kind-multiline', 'Several lines', kind.multiline, disabled));
    controls.push(numberControl('kind-max-length', 'Maximum characters', kind.max_length, { min: 1, max: 65536, disabled }));
  } else if (kindName === 'number') {
    controls.push(numberControl('kind-decimals', 'Decimal places (leave empty for any)', kind.decimals, { min: 0, max: 18, disabled, required: false }));
    controls.push(textControl('kind-min', 'Minimum (optional)', kind.min ?? '', disabled));
    controls.push(textControl('kind-max', 'Maximum (optional)', kind.max ?? '', disabled));
  } else if (kindName === 'currency') {
    controls.push(textControl('kind-code', 'Currency code', kind.code, disabled, { maxlength: 3, required: true }));
    controls.push(numberControl('kind-decimals', 'Decimal places', kind.decimals, { min: 0, max: 4, disabled }));
  } else if (kindName === 'date') {
    controls.push(checkControl('kind-time', 'Include a time', kind.time, disabled));
  } else if (kindName === 'yes_no') {
    controls.push(checkControl('kind-default', 'On by default', kind.default, disabled));
  } else if (kindName === 'choice') {
    controls.push(textareaControl('kind-choices', 'Choices, one per line', choicesText(kind.choices), disabled, 'An optional colour follows a |, for example Urgent | #b42318.'));
    controls.push(checkControl('kind-multiple', 'Allow several choices', kind.multiple, disabled));
  } else if (kindName === 'person') {
    controls.push(checkControl('kind-multiple', 'Allow several people', kind.multiple, disabled));
    controls.push(checkControl('kind-groups', 'Allow groups too', kind.groups, disabled));
  } else if (kindName === 'lookup') {
    controls.push(...lookupKindControls(kind, disabled));
  }
  $('kind-settings').replaceChildren(...controls);
}

function lookupKindControls(kind, disabled) {
  if (lookupLists === null) {
    loadLookupLists().then(() => {
      if ($('column-dialog').open && (editingColumn?.kind?.kind ?? $('column-kind').value) === 'lookup') drawKindSettings();
      if ($('field-dialog').open) describeDefault();
    });
  }
  const lists = lookupLists ?? [];
  const target = h('select', { id: 'kind-list', disabled: disabled || lookupLists === null, required: true },
    ...(lookupLists === null ? [h('option', { value: '' }, 'Loading lists…')] : [h('option', { value: '' }, 'Choose a list…')]),
    ...lists.map((list) => h('option', { value: list.id }, `${list.name} — ${list.siteName}`)));
  if (kind.list && !lists.some((list) => list.id === kind.list)) target.append(h('option', { value: kind.list }, kind.list));
  target.value = kind.list ?? '';
  const shown = lookupShownSelect(target.value, kind.shown, disabled || lookupLists === null);
  target.addEventListener('change', () => {
    const replacement = lookupShownSelect(target.value, '', disabled);
    $('kind-shown').closest('.field').replaceWith(replacement);
  });
  return [
    h('div', { class: 'field' }, h('label', { for: 'kind-list' }, 'Target list'), target),
    shown,
  ];
}

function lookupShownSelect(listId, value, disabled) {
  const list = lookupLists?.find((entry) => entry.id === listId);
  const fields = list ? shownTextFields(list.resolved?.root) : [];
  const select = h('select', { id: 'kind-shown', disabled, required: true }, h('option', { value: '' }, 'Choose a text field…'),
    ...fields.map((field) => h('option', { value: field.id }, field.name)));
  if (value && !fields.some((field) => field.id === value)) select.append(h('option', { value }, value));
  select.value = value ?? '';
  return h('div', { class: 'field' }, h('label', { for: 'kind-shown' }, 'Text field to show'), select);
}

function shownTextFields(group) {
  if (!group || group.repeating) return [];
  return [
    ...(group.fields ?? [])
      .filter((field) => field.column?.kind?.kind === 'text')
      .map((field) => ({ id: field.column.id, name: field.column.name })),
    ...(group.groups ?? []).flatMap(shownTextFields),
  ];
}

async function loadLookupLists() {
  if (lookupLists !== null) return lookupLists;
  if (lookupListsLoading) return lookupListsLoading;
  lookupListsLoading = (async () => {
    const sites = await api('GET', '/sites');
    if (!sites.ok) return [];
    const answers = await Promise.all(sites.data.map(async (site) => ({
      site,
      answer: await api('GET', `/sites/${seg(site.id)}/lists`),
    })));
    return answers.flatMap(({ site, answer }) => answer.ok
      ? answer.data.filter((list) => list.resolved).map((list) => ({ ...list, siteName: site.name }))
      : []);
  })();
  lookupLists = await lookupListsLoading;
  lookupListsLoading = null;
  return lookupLists;
}

function defaultKind(name) {
  if (name === 'number') return { kind: name, decimals: null, min: null, max: null };
  if (name === 'currency') return { kind: name, code: 'USD', decimals: 2 };
  if (name === 'date') return { kind: name, time: false };
  if (name === 'yes_no') return { kind: name, default: false };
  if (name === 'choice') return { kind: name, choices: [], multiple: false };
  if (name === 'person') return { kind: name, multiple: false, groups: false };
  if (name === 'lookup') return { kind: name, list: '', shown: '' };
  return { kind: 'text', multiline: false, max_length: 255 };
}

function textControl(id, label, value, disabled, extra = {}) {
  return h('div', { class: 'field' }, h('label', { for: id }, label), h('input', { type: 'text', id, value: value ?? '', disabled, ...extra }));
}

function numberControl(id, label, value, options) {
  return h('div', { class: 'field' }, h('label', { for: id }, label), h('input', { type: 'number', id, value: value ?? '', required: options.required !== false, ...options }));
}

function checkControl(id, label, checked, disabled) {
  return h('label', { class: 'check' }, h('input', { type: 'checkbox', id, checked, disabled }), ` ${label}`);
}

function textareaControl(id, label, value, disabled, note) {
  return h('div', { class: 'field' }, h('label', { for: id }, label), h('textarea', { id, class: 'short', disabled }, value), h('small', { class: 'meta' }, note));
}

function choicesText(choices) {
  return (choices ?? []).map((choice) => `${choice.value}${choice.colour ? ` | ${choice.colour}` : ''}`).join('\n');
}

function readKind() {
  const name = $('column-kind').value;
  if (name === 'text') return { kind: name, multiline: $('kind-multiline').checked, max_length: integer('kind-max-length') };
  if (name === 'number') {
    return {
      kind: name,
      decimals: optionalInteger('kind-decimals'),
      min: optionalDecimal('kind-min'),
      max: optionalDecimal('kind-max'),
    };
  }
  if (name === 'currency') return { kind: name, code: $('kind-code').value.trim().toUpperCase(), decimals: integer('kind-decimals') };
  if (name === 'date') return { kind: name, time: $('kind-time').checked };
  if (name === 'yes_no') return { kind: name, default: $('kind-default').checked };
  if (name === 'choice') return { kind: name, choices: readChoices(), multiple: $('kind-multiple').checked };
  if (name === 'person') return { kind: name, multiple: $('kind-multiple').checked, groups: $('kind-groups').checked };
  return { kind: 'lookup', list: $('kind-list').value.trim(), shown: $('kind-shown').value.trim() };
}

function integer(id) {
  return Number.parseInt($(id).value, 10);
}

function optionalInteger(id) {
  return $(id).value === '' ? null : integer(id);
}

function optionalDecimal(id) {
  const value = $(id).value.trim();
  return value === '' ? null : value;
}

function readChoices() {
  return $('kind-choices').value
    .split(/\r?\n/)
    .filter((line) => line.trim() !== '')
    .map((line) => {
      const split = line.indexOf('|');
      const pipeCount = line.split('|').length - 1;
      if (pipeCount > 1) {
        throw new Error('A choice value cannot contain |. Use only one | to separate its optional colour.');
      }
      return split === -1
        ? { value: line.trim(), colour: null }
        : { value: line.slice(0, split).trim(), colour: line.slice(split + 1).trim() || null };
    });
}

async function saveColumn(event) {
  event.preventDefault();
  showMessage($('column-message'), '');
  const details = {
    name: $('column-name').value.trim(),
    description: $('column-description').value,
    group: $('column-group').value.trim(),
  };
  let kind;
  try {
    kind = editingColumn ? null : readKind();
  } catch (error) {
    return showMessage($('column-message'), error.message);
  }
  const currencyProblem = kind?.kind === 'currency' ? currencyCodeProblem(kind.code) : '';
  if (currencyProblem) return showMessage($('column-message'), currencyProblem);
  const result = editingColumn
    ? await api('PATCH', `/columns/${seg(editingColumn.id)}`, details)
    : await api('POST', `/columns${levelQuery()}`, { id: crypto.randomUUID(), ...details, kind });
  if (!result.ok) return showMessage($('column-message'), COLUMN_ERRORS[result.error] ?? messageFor(result.error));
  $('column-dialog').close();
  await loadColumns();
  showMessage($('status'), editingColumn ? 'The column was saved.' : 'The column was added.');
}

async function loadTypes() {
  const result = await api('GET', `/types${levelQuery()}`);
  if (!result.ok) {
    showMessage($('error'), messageFor(result.error));
    return;
  }
  typeRows = result.data;
  drawTypes();
}

function drawTypes() {
  $('types').replaceChildren(...typeRows.map(typeRow));
  $('types-empty').hidden = typeRows.length !== 0;
}

function typeRow(record) {
  const own = ownsLevel(record.level);
  const action = h('button', { type: 'button', class: 'plain small', 'aria-label': `${own ? 'Edit' : 'View'} ${record.name}` }, own ? 'Edit' : 'View');
  action.addEventListener('click', () => openType(record.id));
  const parent = record.parent ? typeRows.find((entry) => entry.id === record.parent)?.name ?? 'another type' : 'Base type';
  return h(
    'li',
    {},
    h('span', { class: 'grow' }, h('strong', {}, record.name), h('br'), h('small', {}, `${levelLabel(record.level)} · ${record.parent ? `Derived from ${parent}` : parent} · Version ${record.version}`)),
    action,
  );
}

async function startType() {
  if (!(await confirmDiscardChanges())) return;
  showMessage($('status'), '');
  editorRecord = null;
  editorParentTree = null;
  editorParentId = null;
  editorLocked = false;
  editorDirty = false;
  editorState = emptyType(pageLevel());
  $('type-editor-title').textContent = 'New content type';
  $('type-name').value = '';
  $('type-description').value = '';
  $('type-name').disabled = false;
  $('type-description').disabled = false;
  $('parent-field').hidden = false;
  $('parent-line').hidden = true;
  $('save-type').hidden = false;
  $('cancel-type').textContent = 'Cancel';
  $('reload-type').hidden = true;
  fillParentChoices();
  showMessage($('type-message'), '');
  drawTypeTree();
  $('type-editor').hidden = false;
  $('type-name').focus();
}

function fillParentChoices() {
  const options = [h('option', { value: '' }, 'Nothing — start with an empty type')];
  for (const record of typeRows) options.push(h('option', { value: record.id }, `${record.name} (${levelLabel(record.level)})`));
  $('type-parent').replaceChildren(...options);
  $('type-parent').value = editorParentId ?? '';
}

async function changeParent() {
  showMessage($('type-message'), '');
  const nextParentId = $('type-parent').value || null;
  if (nextParentId === editorParentId) return;
  if (!(await confirmDiscardChanges())) {
    $('type-parent').value = editorParentId ?? '';
    return;
  }
  if (!nextParentId) {
    editorParentId = null;
    editorParentTree = null;
    editorState = emptyType(pageLevel());
    editorDirty = true;
    drawTypeTree();
    return;
  }
  const result = await api('GET', `/types/${seg(nextParentId)}`);
  if (!result.ok) {
    $('type-parent').value = editorParentId ?? '';
    showMessage($('type-message'), messageFor(result.error));
    return;
  }
  editorParentId = nextParentId;
  editorParentTree = treeFromResolved(result.data.resolved.root);
  editorState = { ...emptyType(pageLevel()), fields: editorParentTree.fields, groups: editorParentTree.groups };
  editorDirty = true;
  drawTypeTree();
}

async function openType(id, { discard = true } = {}) {
  if (discard && !(await confirmDiscardChanges())) return;
  showMessage($('status'), '');
  showMessage($('type-message'), '');
  const result = await api('GET', `/types/${seg(id)}`);
  if (!result.ok) return showMessage($('error'), messageFor(result.error));
  editorRecord = result.data.record;
  editorLocked = !ownsLevel(editorRecord.level);
  editorParentId = editorRecord.parent;
  editorState = { ...emptyType(editorRecord.level), ...treeFromResolved(result.data.resolved.root) };
  editorParentTree = null;
  if (editorParentId) {
    const parent = await api('GET', `/types/${seg(editorParentId)}`);
    if (!parent.ok) return showMessage($('error'), messageFor(parent.error));
    editorParentTree = treeFromResolved(parent.data.resolved.root);
  }
  $('type-editor-title').textContent = `${editorLocked ? 'View' : 'Edit'} ${editorRecord.name}`;
  $('type-name').value = editorRecord.name;
  $('type-description').value = editorRecord.description;
  $('type-name').disabled = editorLocked;
  $('type-description').disabled = editorLocked;
  $('parent-field').hidden = true;
  $('parent-line').hidden = false;
  $('parent-line').textContent = editorParentId
    ? `Derived from ${typeRows.find((entry) => entry.id === editorParentId)?.name ?? 'another content type'}.`
    : 'Base content type.';
  $('save-type').hidden = editorLocked;
  $('cancel-type').textContent = editorLocked ? 'Close' : 'Cancel';
  $('reload-type').hidden = true;
  editorDirty = false;
  drawTypeTree();
  $('type-editor').hidden = false;
  $('type-editor-title').focus?.();
}

function treeFromResolved(root) {
  return {
    fields: (root.fields ?? []).map((field) => structuredClone(field.uses)),
    groups: (root.groups ?? []).map(groupFromResolved),
  };
}

function groupFromResolved(group) {
  return {
    id: group.id,
    name: group.name,
    repeating: group.repeating,
    fields: (group.fields ?? []).map((field) => structuredClone(field.uses)),
    groups: (group.groups ?? []).map(groupFromResolved),
  };
}

function drawTypeTree() {
  addMenuNumber = 0;
  const itemHead = h('div', { class: 'toolbar' }, h('strong', {}, 'Item'));
  if (!editorLocked) itemHead.append(addMenu(null, addLocationLabel('the item')));
  const children = renderChildren(editorState, false);
  $('type-tree').replaceChildren(itemHead, children ?? h('p', { class: 'meta' }, 'The item has no fields or groups yet.'));
}

function renderChildren(node, nested) {
  const children = [];
  const siblingIds = [...node.fields.map((field) => field.column), ...node.groups.map((group) => group.id)];
  const parentId = nested ? node.id : null;
  node.fields.forEach((field, index) => children.push(fieldRow(field, index, node.fields.length, parentId, siblingIds, index)));
  node.groups.forEach((group, index) => children.push(groupRow(group, index, node.groups.length, parentId, siblingIds, node.fields.length + index)));
  if (children.length === 0) return null;
  return h('ul', { class: nested ? 'list nav-children' : 'list' }, ...children);
}

function fieldRow(field, index, count, parentId, siblingIds, siblingIndex) {
  const column = columnRows.find((entry) => entry.id === field.column);
  const name = column?.name ?? 'Unknown column';
  const actions = h('span', { class: 'actions' });
  if (!editorLocked) {
    const settings = actionButton('Settings', `Settings of ${name}`, () => openFieldDialog(null, field.column), false, 'plain small', field.column, 'settings');
    actions.append(settings);
    if (!editorParentId) {
      const up = actionButton('Up', `Move ${name} up`, () => move(field.column, -1, 'up'), index === 0, 'plain small', field.column, 'up');
      const down = actionButton('Down', `Move ${name} down`, () => move(field.column, 1, 'down'), index === count - 1, 'plain small', field.column, 'down');
      actions.append(up, down);
    }
    const removeButton = actionButton('Remove', `Remove ${name}`, () => remove(field.column, siblingIds, siblingIndex, parentId), false, 'ghost danger small', field.column, 'remove');
    actions.append(removeButton);
  }
  const marks = [field.required ? 'Required' : '', field.hidden ? 'Hidden' : '', field.read_only ? 'Read-only' : '', field.indexed ? 'Indexed' : '', field.unique ? 'Unique' : ''].filter(Boolean);
  return h('li', {}, h('span', { class: 'grow' }, h('strong', {}, name), h('br'), h('small', {}, `${kindLabel(column?.kind)}${marks.length ? ` · ${marks.join(', ')}` : ''}`)), actions);
}

function groupRow(group, index, count, parentId, siblingIds, siblingIndex) {
  const actions = h('span', { class: 'actions' });
  if (!editorLocked) {
    actions.append(addMenu(group.id, addLocationLabel(group.name)));
    if (!editorParentId) {
      const up = actionButton('Up', `Move ${group.name} up`, () => move(group.id, -1, 'up'), index === 0, 'plain small', group.id, 'up');
      const down = actionButton('Down', `Move ${group.name} down`, () => move(group.id, 1, 'down'), index === count - 1, 'plain small', group.id, 'down');
      actions.append(up, down);
    }
    const removeButton = actionButton('Remove', `Remove ${group.name}`, () => remove(group.id, siblingIds, siblingIndex, parentId), false, 'ghost danger small', group.id, 'remove');
    actions.append(removeButton);
  }
  const nested = renderChildren(group, true);
  return h(
    'li',
    { class: 'nav-item' },
    h('div', { class: 'row' }, h('span', { class: 'grow' }, h('strong', {}, group.name), h('br'), h('small', {}, group.repeating ? 'Repeating group' : 'Group')), actions),
    nested ?? h('p', { class: 'meta' }, 'No fields or groups.'),
  );
}

function actionButton(text, label, action, disabled = false, className = 'plain small', nodeId = null, treeAction = null) {
  const button = h('button', { type: 'button', class: className, 'aria-label': label, disabled, 'data-node-id': nodeId, 'data-tree-action': treeAction }, text);
  button.addEventListener('click', action);
  return button;
}

function addMenu(parentId, label) {
  addMenuNumber += 1;
  const button = h('button', { type: 'button', class: 'plain small', id: `type-add-${addMenuNumber}`, 'aria-label': label, 'data-add-parent': parentId ?? 'item' }, 'Add');
  const field = h('button', { type: 'button', role: 'menuitem' }, 'Add field');
  const group = h('button', { type: 'button', role: 'menuitem' }, 'Add group');
  const menu = h('ul', { class: 'menu', id: `type-add-menu-${addMenuNumber}`, 'aria-label': label }, h('li', { role: 'none' }, field), h('li', { role: 'none' }, group));
  field.addEventListener('click', () => openFieldDialog(parentId));
  group.addEventListener('click', () => openGroupDialog(parentId));
  setupMenu(button, menu);
  return h('span', { class: 'menu-wrap' }, button, menu);
}

function move(id, delta, action) {
  editorState = moveNode(editorState, id, delta);
  editorDirty = true;
  drawTypeTree();
  focusTreeAction(id, action);
}

function remove(id, siblingIds, index, parentId) {
  const siblingId = siblingIds[index + 1] ?? siblingIds[index - 1] ?? null;
  editorState = removeNode(editorState, id);
  editorDirty = true;
  drawTypeTree();
  if (siblingId) focusTreeAction(siblingId, 'remove');
  else focusAdd(parentId);
}

function focusTreeAction(id, action) {
  const buttons = [...$('type-tree').querySelectorAll('button[data-node-id]')];
  const button = buttons.find((entry) => entry.dataset.nodeId === id && entry.dataset.treeAction === action);
  const wanted = movedFocusAction(action, button?.disabled === true);
  buttons.find((entry) => entry.dataset.nodeId === id && entry.dataset.treeAction === wanted)?.focus();
}

function focusAdd(parentId) {
  const key = parentId ?? 'item';
  const button = [...$('type-tree').querySelectorAll('button[data-add-parent]')]
    .find((entry) => entry.dataset.addParent === key);
  button?.focus();
}

function openGroupDialog(parentId) {
  groupTarget = parentId;
  $('group-name').value = '';
  $('group-repeating').checked = false;
  showMessage($('group-message'), '');
  $('group-dialog').showModal();
  $('group-name').focus();
}

function finishGroup(event) {
  event.preventDefault();
  showMessage($('group-message'), '');
  try {
    editorState = addGroup(editorState, groupTarget, $('group-name').value.trim(), $('group-repeating').checked);
  } catch (error) {
    return showMessage($('group-message'), error.message);
  }
  $('group-dialog').close();
  editorDirty = true;
  drawTypeTree();
}

function openFieldDialog(groupId, columnId = null) {
  fieldTarget = { groupId, columnId };
  const editing = columnId !== null;
  $('field-dialog-title').textContent = editing ? `Settings of ${columnName(columnId)}` : 'Add field';
  $('save-field').textContent = editing ? 'Save field settings' : 'Add field';
  $('field-picker').hidden = editing;
  if (editing) {
    writeUse(findUse(editorState, columnId));
  } else {
    const used = usedColumns(editorState);
    const available = columnRows.filter((column) => !used.has(column.id));
    $('field-column').replaceChildren(...available.map((column) => h('option', { value: column.id }, `${column.name} — ${kindLabel(column.kind)}`)));
    writeUse({ required: false, hidden: false, default: null, read_only: false, indexed: false, unique: false });
    $('save-field').disabled = available.length === 0;
  }
  showMessage($('field-message'), '');
  describeDefault();
  $('field-dialog').showModal();
  (editing ? $('field-required') : $('field-column')).focus();
}

function usedColumns(node, found = new Set()) {
  for (const field of node.fields) found.add(field.column);
  for (const group of node.groups) usedColumns(group, found);
  return found;
}

function findUse(node, columnId) {
  const field = node.fields.find((entry) => entry.column === columnId);
  if (field) return field;
  for (const group of node.groups) {
    const nested = findUse(group, columnId);
    if (nested) return nested;
  }
  return null;
}

function writeUse(use) {
  $('field-required').checked = Boolean(use?.required);
  $('field-hidden').checked = Boolean(use?.hidden);
  $('field-read-only').checked = Boolean(use?.read_only);
  $('field-indexed').checked = Boolean(use?.indexed);
  $('field-unique').checked = Boolean(use?.unique);
  fieldDefaultValue = structuredClone(use?.default ?? null);
  $('save-field').disabled = false;
  describeDefault();
}

function trackedDefault(element, eventName, read) {
  element._readDefault = read;
  element.addEventListener(eventName, () => {
    fieldDefaultValue = structuredClone(read());
  });
  return element;
}

function describeDefault() {
  const id = fieldTarget?.columnId ?? $('field-column').value;
  const kind = columnRows.find((column) => column.id === id)?.kind;
  if (!kind) return;
  const current = $('field-default');
  (current.closest('.list-search') ?? current).replaceWith(defaultControl(id, kind, fieldDefaultValue));
  if (kind.kind === 'number' || kind.kind === 'currency') $('field-default-note').textContent = 'Leave empty for no default. Decimals are kept as text so their value is exact.';
  else if (kind.kind === 'person' || kind.kind === 'lookup') $('field-default-note').textContent = 'Leave the chosen values empty for no default.';
  else $('field-default-note').textContent = 'Leave empty for no default.';
}

function defaultControl(columnId, kind, value) {
  if (kind.kind === 'text') {
    const element = kind.multiline
      ? h('textarea', { id: 'field-default', class: 'short', maxlength: kind.max_length }, value ?? '')
      : h('input', { id: 'field-default', type: 'text', maxlength: kind.max_length, value: value ?? '', autocomplete: 'off' });
    return trackedDefault(element, 'input', () => element.value === '' ? null : element.value);
  }
  if (kind.kind === 'number' || kind.kind === 'currency') {
    const element = h('input', { id: 'field-default', type: 'text', inputmode: 'decimal', value: value ?? '', autocomplete: 'off' });
    return trackedDefault(element, 'input', () => element.value.trim() || null);
  }
  if (kind.kind === 'date') {
    const timeZone = regionalSettings().timeZone;
    const initialValue = value;
    const initialInput = kind.time ? dateTimeInput(value, timeZone) : value ?? '';
    const element = h('input', { id: 'field-default', type: kind.time ? 'datetime-local' : 'date', value: initialInput, step: kind.time ? 1 : null });
    return trackedDefault(element, 'input', () => {
      if (!element.value) return null;
      if (!kind.time) return element.value;
      if (element.value === initialInput) return initialValue;
      return dateTimeValue(element.value, timeZone) ?? element.value;
    });
  }
  if (kind.kind === 'yes_no') {
    const element = h('select', { id: 'field-default' },
      h('option', { value: '' }, 'No default'),
      h('option', { value: 'true' }, 'Yes'),
      h('option', { value: 'false' }, 'No'));
    element.value = value === true ? 'true' : value === false ? 'false' : '';
    return trackedDefault(element, 'change', () => element.value === '' ? null : element.value === 'true');
  }
  if (kind.kind === 'choice' && kind.multiple) {
    const selected = new Set(Array.isArray(value) ? value : []);
    const element = h('fieldset', { id: 'field-default', class: 'choice-set compact' },
      h('legend', { class: 'visually-hidden' }, 'Default choices'),
      ...kind.choices.map((choice, index) => h('label', { class: 'check', for: `field-default-${index}` },
        h('input', { id: `field-default-${index}`, type: 'checkbox', value: choice.value, checked: selected.has(choice.value) }),
        h('span', {}, choice.value))));
    return trackedDefault(element, 'change', () => {
      const values = [...element.querySelectorAll('input:checked')].map((input) => input.value);
      return values.length ? values : null;
    });
  }
  if (kind.kind === 'choice') {
    const element = h('select', { id: 'field-default' }, h('option', { value: '' }, 'No default'),
      ...kind.choices.map((choice) => h('option', { value: choice.value }, choice.value)));
    element.value = value ?? '';
    return trackedDefault(element, 'change', () => element.value || null);
  }
  if (kind.kind === 'person' || kind.kind === 'lookup') return defaultSearchControl(columnId, kind, value);
  return h('input', { id: 'field-default', type: 'text', value: '', disabled: true });
}

function groupHasColumn(group, columnId) {
  return (group?.fields ?? []).some((field) => field.column?.id === columnId)
    || (group?.groups ?? []).some((nested) => groupHasColumn(nested, columnId));
}

function sourceListForColumn(columnId) {
  return lookupLists?.find((list) => groupHasColumn(list.resolved?.root, columnId)) ?? null;
}

function defaultSearchControl(columnId, kind, value) {
  if (lookupLists === null) loadLookupLists().then(() => {
    if ($('field-dialog').open) describeDefault();
  });
  const multiple = kind.kind === 'person' && kind.multiple;
  const shownKey = kind.kind === 'person' ? 'name' : 'shown';
  let selected = multiple ? (Array.isArray(value) ? structuredClone(value) : []) : value ? [structuredClone(value)] : [];
  const input = h('input', { id: 'field-default', type: 'search', role: 'combobox', 'aria-autocomplete': 'list', 'aria-expanded': 'false', autocomplete: 'off', placeholder: kind.kind === 'person' ? 'Search people' : 'Search items' });
  const listbox = h('ul', { class: 'combo-options list-search-options', role: 'listbox', hidden: true });
  const picked = h('ul', { class: 'list picked-values', 'aria-label': 'Chosen default values' });
  const read = () => multiple ? structuredClone(selected) : structuredClone(selected[0] ?? null);
  input._readDefault = read;
  function changed() {
    fieldDefaultValue = read();
  }
  function drawPicked() {
    picked.replaceChildren(...selected.map((entry, index) => {
      const remove = h('button', { type: 'button', class: 'ghost small', 'aria-label': `Remove ${entry[shownKey]}` }, 'Remove');
      remove.addEventListener('click', () => {
        selected.splice(index, 1);
        changed();
        drawPicked();
        input.focus();
      });
      return h('li', {}, h('span', { class: 'grow' }, entry[shownKey]), remove);
    }));
  }
  let searchNote = '';
  async function find(query) {
    searchNote = '';
    if (kind.kind === 'lookup') {
      // The target list's own query route: works before any list uses this column.
      const answer = await api('POST', `/lists/${seg(kind.list)}/query`, lookupDefaultQuery(kind, query));
      if (!answer.ok) {
        searchNote = answer.status === 404 || answer.status === 403
          ? 'You cannot search the list this lookup points to.'
          : messageFor(answer.error);
        return [];
      }
      return lookupDefaultMatches(answer.data, kind);
    }
    // There is no people search outside a list yet: borrow a list that uses this column.
    const source = sourceListForColumn(columnId);
    if (!source) {
      searchNote = lookupLists === null
        ? 'Loading…'
        : 'Add this type to a list before choosing a default person.';
      return [];
    }
    const answer = await api('GET', `/lists/${seg(source.id)}/people?q=${seg(query)}&column=${seg(columnId)}`);
    if (!answer.ok) {
      searchNote = answer.status === 403
        ? 'You cannot search people in the lists that use this column.'
        : messageFor(answer.error);
      return [];
    }
    return answer.data.people;
  }
  function drawOptions(options) {
    const chosen = new Set(selected.map((entry) => entry.id));
    const available = options.filter((entry) => !chosen.has(entry.id));
    if (searchNote) {
      listbox.replaceChildren(h('li', { class: 'combo-empty', role: 'presentation' }, searchNote));
      listbox.hidden = false;
      input.setAttribute('aria-expanded', 'true');
      return;
    }
    listbox.replaceChildren(...available.map((entry) => {
      const button = h('button', { type: 'button', role: 'option' }, entry[shownKey]);
      button.addEventListener('click', () => {
        selected = multiple ? [...selected, structuredClone(entry)] : [structuredClone(entry)];
        input.value = '';
        changed();
        drawPicked();
        listbox.hidden = true;
        input.setAttribute('aria-expanded', 'false');
        input.focus();
      });
      return h('li', { role: 'presentation' }, button);
    }), ...(available.length ? [] : [h('li', { class: 'combo-empty', role: 'presentation' }, 'No matches.') ]));
    listbox.hidden = false;
    input.setAttribute('aria-expanded', 'true');
  }
  const search = createPickerSearch({ find, draw: drawOptions });
  input.addEventListener('input', () => {
    search.debounce(input.value.trim());
  });
  input.addEventListener('focus', () => {
    search.now(input.value.trim());
  });
  input.addEventListener('keydown', (event) => {
    if (event.key === 'Escape') {
      search.cancel();
      listbox.hidden = true;
      input.setAttribute('aria-expanded', 'false');
    } else if (event.key === 'ArrowDown') {
      event.preventDefault();
      listbox.querySelector('button')?.focus();
    }
  });
  drawPicked();
  return h('div', { class: 'list-search' }, input, listbox, picked);
}

function readDefault() {
  return $('field-default')._readDefault?.() ?? null;
}

function finishField(event) {
  event.preventDefault();
  showMessage($('field-message'), '');
  const columnId = fieldTarget.columnId ?? $('field-column').value;
  if (!columnId) return showMessage($('field-message'), 'There are no unused columns to add.');
  let patch;
  try {
    patch = {
      required: $('field-required').checked,
      hidden: $('field-hidden').checked,
      default: readDefault(),
      read_only: $('field-read-only').checked,
      indexed: $('field-indexed').checked,
      unique: $('field-unique').checked,
    };
    if (fieldTarget.columnId === null) editorState = addField(editorState, fieldTarget.groupId, { id: columnId });
    editorState = setUse(editorState, columnId, patch);
  } catch (error) {
    return showMessage($('field-message'), error.message);
  }
  const settingsId = fieldTarget.columnId;
  $('field-dialog').close();
  editorDirty = true;
  drawTypeTree();
  if (settingsId) focusTreeAction(settingsId, 'settings');
}

function columnName(id) {
  return columnRows.find((column) => column.id === id)?.name ?? 'field';
}

async function saveType(event) {
  event.preventDefault();
  showMessage($('type-message'), '');
  $('reload-type').hidden = true;
  const name = $('type-name').value.trim();
  const description = $('type-description').value;
  const derived = Boolean(editorParentId);
  const structure = derived
    ? { fields: [], groups: [], changes: diffFromParent(editorParentTree, editorState) }
    : { fields: editorState.fields, groups: editorState.groups, changes: [] };
  // A derived type may match its parent exactly: the server accepts no changes, and drops a
  // stored change that went stale when its parent column left.
  let result;
  let id;
  if (editorRecord) {
    id = editorRecord.id;
    result = await api('PUT', `/types/${seg(id)}`, { version: editorRecord.version, name, description, ...structure });
  } else {
    id = crypto.randomUUID();
    result = await api('POST', `/types${levelQuery()}`, { id, name, description, parent: editorParentId, ...structure });
  }
  if (!result.ok) {
    if (result.error === 'type_changed') {
      $('reload-type').hidden = false;
      return showMessage($('type-message'), 'Someone else changed this content type. Reload their current version before making your change again.');
    }
    return showMessage($('type-message'), TYPE_ERRORS[result.error] ?? messageFor(result.error));
  }
  editorDirty = false;
  await loadTypes();
  await openType(id, { discard: false });
  showMessage($('status'), typeSavedMessage());
}

async function reloadType() {
  if (editorRecord) await openType(editorRecord.id);
}

async function closeTypeEditor() {
  if (!(await confirmDiscardChanges())) return;
  $('type-editor').hidden = true;
  editorRecord = null;
  editorState = null;
  editorParentTree = null;
  editorParentId = null;
  editorDirty = false;
  $('new-type').focus();
}

function markEditorDirty() {
  if (!editorLocked && !$('type-editor').hidden) editorDirty = true;
}

async function confirmDiscardChanges() {
  if (!editorDirty) return true;
  return confirmDialog('Discard the unsaved changes to this content type?', 'Discard changes');
}
