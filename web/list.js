// One list: saved views over its items, with the item form, History and the list's own bin.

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
import { addButtonName, addEntry, entryLabel, formModel, moveEntry, removeEntry, toInput } from './list-form.js';
import { editable, finishEdit, primarySortAria, startEdit } from './grid-model.js';
import { drop, dropRefusal, kanbanColumns, lanes, replaceItem } from './kanban-model.js';
import {
  conflictReloadOptions,
  createBinPager,
  createStructureWatcher,
  expandedNeedsFetch,
  hydrateResolved,
  shouldCloseItemOnEscape,
  visibleRootFields,
} from './list-page-model.js';
import { dateTimeInput, dateTimeValue, formatValue, parseInput } from './list-values.js';
import {
  columnCanSort,
  createListViews,
  focusControl,
  hasNextPage,
  pagerRange,
  viewErrorMessage,
} from './list-views.js';
import { createPickerSearch } from './picker-search.js';

const $ = (id) => document.getElementById(id);
const MISSING = 'This list does not exist, or you do not have access to it.';
const cellFocusId = (itemId, columnId) => `${itemId}:${columnId}`;

let me;
let listId;
let listInfo;
let resolved;
let columns = new Map();
let visibleFields = [];
let viewBar;
let editorModel = null;
let editorItemId = null;
let editorVersion = null;
let editorDirty = false;
let fieldReaders = [];
let controlNumber = 0;
let historyBefore = null;
let historyLoadGeneration = 0;
let returnFocus = null;
let conflictItem = null;
let queryState = null;
const expandedItems = new Map();
const expandedVersions = new Map();
const expandedRows = new Set();
let draggedCardId = null;
let binPager = null;
let structureWatcher = null;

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
  if (!answer.ok) return fail(answer.status === 404 ? MISSING : viewErrorMessage(answer, null));
  listInfo = answer.data;
  structureWatcher = createStructureWatcher(async () => {
    const current = await api('GET', `/lists/${seg(listId)}`);
    if (current.ok) listInfo.structure_pending = Boolean(current.data.structure_pending);
    return { ok: current.ok, pending: current.data?.structure_pending };
  }, (pending) => {
    const notice = $('structure-status');
    notice.textContent = pending ? 'Updating structure' : '';
    notice.hidden = !pending;
  });
  structureWatcher.apply(listInfo.structure_pending);
  await siteChrome(listInfo.site, { currentId: listId, footer: true });
  const columnAnswer = await api('GET', `/columns?site=${seg(listInfo.site)}`);
  if (!columnAnswer.ok) return fail(messageFor(columnAnswer.error));
  columns = new Map(columnAnswer.data.map((column) => [column.id, column]));
  resolved = hydrateResolved(listInfo.resolved, columns);
  visibleFields = visibleRootFields(resolved);
  $('title').textContent = listInfo.name;
  $('type-name').textContent = listInfo.type.name;
  document.title = `${listInfo.name} — ShareCraft`;
  $('new-item').hidden = !listInfo.can.add;
  viewBar = createListViews({
    listId,
    resolved,
    locale: regionalSettings().language,
    timeZone: regionalSettings().timeZone,
    onResults: drawQuery,
    fitWidth: fittedColumnWidth,
  });
  await viewBar.load();
}

function wirePage() {
  $('new-item').addEventListener('click', (event) => openNewItem(event.currentTarget));
  $('open-bin').addEventListener('click', (event) => openBin(event.currentTarget));
  $('previous-page').addEventListener('click', () => viewBar?.page(-1));
  $('next-page').addEventListener('click', () => viewBar?.page(1));
  $('table-mode').addEventListener('click', () => setPresentation('table'));
  $('kanban-mode').addEventListener('click', () => setPresentation('kanban'));
  $('kanban-field').addEventListener('change', () => setPresentation('kanban', $('kanban-field').value));
  $('close-item').addEventListener('click', closeItem);
  $('item-form').addEventListener('submit', saveItem);
  $('delete-item').addEventListener('click', deleteItem);
  $('item-history').addEventListener('click', openHistory);
  $('close-history').addEventListener('click', () => showPanel('item-panel'));
  $('more-history').addEventListener('click', () => loadHistory(false));
  $('more-bin').addEventListener('click', () => loadBin(false));
  $('close-bin').addEventListener('click', closeBin);
  $('reload-item').addEventListener('click', reloadItem);
  addEventListener('keydown', (event) => {
    if (!shouldCloseItemOnEscape(event, {
      panelHidden: $('item-panel').hidden,
      dialogOpen: Boolean(document.querySelector('dialog[open]')),
    })) return;
    event.preventDefault();
    closeItem();
  });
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
  return viewBar?.query({ focus });
}

function itemRecord(row) {
  return row?.item && typeof row.item === 'object' ? row.item : row;
}

function drawQuery({ items, pinned, total, offset, view, serverTotal = total, hasNext = hasNextPage(offset, view.page_size, serverTotal), focus, failed = false }) {
  queryState = { items, pinned, total, serverTotal, hasNext, offset, view, focus: null, failed };
  $('items-empty').textContent = failed ? 'The items could not be shown for this view.' : 'No items have been added yet.';
  const fields = view.columns.flatMap((entry) => {
    const field = visibleFields.find((candidate) => candidate.column.id === entry.column);
    return field ? [{ field, setting: entry }] : [];
  });
  syncPresentation(view);
  if (view.mode === 'kanban') drawKanban(items, pinned, fields, view);
  else drawTable(items, pinned, fields, view);
  drawPager(items.length, pinned.length, total, offset, hasNext);
  if (focus && panels().every((panel) => panel.hidden)) {
    if (typeof focus === 'object') focusControl(document, focus.kind, focus.id);
    else findItemButton(focus)?.focus();
  }
}

function drawTable(rows, pinned, fields, view) {
  $('table-panel').hidden = false;
  $('kanban-panel').hidden = true;
  const pinHeading = h('th', { scope: 'col', class: 'list-pin-column' }, h('span', { class: 'visually-hidden' }, 'Pinned'));
  const headers = fields.map(({ field, setting }) => columnHeading(field, setting, view));
  if (headers.length === 0) headers.push(h('th', { scope: 'col' }, 'Item'));
  $('item-head').replaceChildren(pinHeading, ...headers);
  $('items').replaceChildren(
    ...pinned.flatMap((row) => itemRows(row, fields, true)),
    ...rows.flatMap((row) => itemRows(row, fields, false)),
  );
  const empty = rows.length === 0 && pinned.length === 0;
  $('items-empty').hidden = !empty;
  document.querySelector('.list-table').hidden = empty;
}

function columnHeading(field, setting, view) {
  const columnId = field.column.id;
  const sortable = columnCanSort(field.column);
  const key = view.sort.findIndex((entry) => entry.column === columnId);
  const direction = key === -1 ? '' : view.sort[key].descending ? 'descending' : 'ascending';
  const priority = key === -1 ? '' : `, priority ${key + 1}`;
  const sort = h('button', {
    type: 'button',
    class: 'plain list-sort',
    'data-fit-column': columnId,
    'data-focus-kind': 'sort',
    'data-focus-id': columnId,
    disabled: !sortable,
    'aria-label': sortable
      ? `Sort by ${field.column.name}${direction ? `, ${direction}${priority}` : ''}`
      : `${field.column.name} cannot be sorted because it has multiple values`,
  }, field.column.name, direction ? ` ${view.sort[key].descending ? '↓' : '↑'} ${key + 1}` : '');
  const applySort = async (additive) => {
    if (await viewBar.sort(columnId, additive)) focusControl(document, 'sort', columnId);
  };
  sort.addEventListener('click', (event) => applySort(event.shiftKey));
  sort.addEventListener('keydown', (event) => {
    if (event.key !== 'Enter' || !event.shiftKey) return;
    event.preventDefault();
    applySort(true);
  });
  const filter = h('button', {
    type: 'button',
    class: 'ghost small',
    'aria-label': `Filter ${field.column.name}`,
    'aria-pressed': view.filters.some((entry) => entry.column === columnId) ? 'true' : 'false',
    'data-focus-kind': 'filter',
    'data-focus-id': columnId,
  }, 'Filter');
  filter.addEventListener('click', (event) => viewBar.openFilter(columnId, event.currentTarget));
  const handle = h('button', {
    type: 'button',
    class: 'ghost small list-column-handle',
    'aria-label': `Resize ${field.column.name} column. Double-click to fit.`,
  }, 'Resize');
  const width = setting.width ? `width:${setting.width}px;min-width:${setting.width}px;max-width:${setting.width}px` : null;
  const heading = h('th', {
    scope: 'col',
    'aria-sort': primarySortAria(view, columnId),
    'data-column-id': columnId,
    style: width,
  }, h('span', { class: 'row' }, sort, filter, handle));
  wireResize(handle, heading, columnId);
  return heading;
}

function wireResize(handle, heading, columnId) {
  handle.addEventListener('dblclick', (event) => {
    event.preventDefault();
    event.stopPropagation();
    applyColumnWidth(columnId, viewBar.fit(columnId));
  });
  handle.addEventListener('pointerdown', (event) => {
    if (event.button !== 0) return;
    event.preventDefault();
    const start = event.clientX;
    const width = heading.getBoundingClientRect().width;
    handle.setPointerCapture?.(event.pointerId);
    const move = (moved) => applyColumnWidth(columnId, viewBar.resize(columnId, width + moved.clientX - start));
    const stop = () => {
      handle.removeEventListener('pointermove', move);
      handle.removeEventListener('pointerup', stop);
      handle.removeEventListener('pointercancel', stop);
    };
    handle.addEventListener('pointermove', move);
    handle.addEventListener('pointerup', stop);
    handle.addEventListener('pointercancel', stop);
  });
}

function applyColumnWidth(columnId, width) {
  if (!width) return;
  for (const cell of document.querySelectorAll('[data-column-id]')) {
    if (cell.dataset.columnId !== columnId) continue;
    cell.style.width = `${width}px`;
    cell.style.minWidth = `${width}px`;
    cell.style.maxWidth = `${width}px`;
  }
}

function fittedColumnWidth(columnId) {
  const cells = [...document.querySelectorAll('td[data-column-id]')]
    .filter((cell) => cell.dataset.columnId === columnId);
  const header = [...document.querySelectorAll('[data-fit-column]')]
    .find((button) => button.dataset.fitColumn === columnId);
  return Math.max(60, header ? header.scrollWidth + 32 : 0, ...cells.map((cell) => cell.scrollWidth + 24));
}

function itemRows(row, fields, pinned) {
  const item = itemRecord(row);
  const shown = fields.length ? fields : [{ field: null, setting: null }];
  const titleField = resolved?.root?.fields?.find((field) => (field.column.kind?.kind ?? field.column.kind) === 'text');
  const title = titleField ? item.values?.[titleField.column.id] : null;
  const itemTitle = typeof title === 'string' && title.trim() ? title : 'Untitled item';
  const pin = h('button', {
    type: 'button',
    class: 'ghost small',
    'aria-label': `${pinned ? 'Unpin' : 'Pin'} ${itemTitle}`,
    'aria-pressed': pinned ? 'true' : 'false',
    'data-focus-kind': 'pin',
    'data-focus-id': item.id,
  }, pinned ? 'Unpin' : 'Pin');
  pin.addEventListener('click', async () => {
    if (await viewBar.pin(item.id)) focusControl(document, 'pin', item.id);
  });
  const actions = h('td', { class: 'list-pin-column' });
  if (typeHasRepeatingGroups(resolved?.root)) {
    const expand = h('button', {
      type: 'button',
      class: 'ghost small list-expand',
      'aria-label': `${expandedRows.has(item.id) ? 'Collapse' : 'Expand'} ${itemTitle}`,
      'aria-expanded': expandedRows.has(item.id) ? 'true' : 'false',
      'data-focus-kind': 'expand',
      'data-focus-id': item.id,
    }, expandedRows.has(item.id) ? 'Collapse' : 'Expand');
    expand.addEventListener('click', () => toggleExpanded(row, expand));
    actions.append(expand);
  }
  actions.append(pin);
  const ordinary = h('tr', { class: pinned ? 'list-pinned-row' : null, 'data-row-id': item.id }, actions, ...shown.map(({ field, setting }, index) => {
    const text = field ? formatValue(field.column, item.values?.[field.column.id], regionalSettings().language, regionalSettings().timeZone) : 'Open item';
    const attributes = field ? {
      'data-column-id': field.column.id,
      'data-focus-kind': 'cell',
      'data-focus-id': cellFocusId(item.id, field.column.id),
      tabindex: listInfo.can.edit && editable(field) ? '0' : null,
      style: setting.width ? `width:${setting.width}px;min-width:${setting.width}px;max-width:${setting.width}px` : null,
    } : {};
    const cell = h('td', attributes);
    if (field && listInfo.can.edit && editable(field)) {
      cell.addEventListener('keydown', (event) => {
        if ((event.key !== 'Enter' && event.key !== 'F2') || event.target !== cell) return;
        event.preventDefault();
        beginGridEdit(cell, row, field);
      });
      cell.addEventListener('dblclick', (event) => {
        if (event.target === cell) beginGridEdit(cell, row, field);
      });
    }
    if (index !== 0) {
      cell.append(text);
      return cell;
    }
    const button = h('button', {
      type: 'button',
      class: 'list-item-open',
      'data-item-id': item.id,
      'data-focus-kind': 'item',
      'data-focus-id': item.id,
      'aria-label': `Open ${text || 'item'}`,
    }, text || 'Untitled item');
    button.addEventListener('click', () => openItem(item.id, button));
    cell.append(button);
    return cell;
  }));
  const expanded = expandedRows.has(item.id) && expandedItems.has(item.id)
    ? expandedItemRow(expandedItems.get(item.id), shown.length + 1)
    : null;
  return expanded ? [ordinary, expanded] : [ordinary];
}

function rowVersion(row) {
  return row?.version ?? itemRecord(row)?.version ?? null;
}

async function ensureCurrentRow(row) {
  if (rowVersion(row)) return row;
  const item = itemRecord(row);
  const result = await api('GET', `/lists/${seg(listId)}/items/${seg(item.id)}`);
  if (!result.ok) {
    showMessage($('error'), viewErrorMessage(result, resolved));
    return null;
  }
  replaceQueryRow(result.data);
  return { item: result.data.item, version: result.data.version };
}

function replaceQueryRow(answer) {
  if (!queryState || !answer?.item) return;
  queryState.items = replaceItem(queryState.items, answer);
  queryState.pinned = replaceItem(queryState.pinned, answer);
  if (expandedItems.has(answer.item.id)) {
    expandedItems.set(answer.item.id, answer.item);
    expandedVersions.set(answer.item.id, answer.version ?? null);
  }
}

/** Keeps an expanded row's groups in step with an item the form saved, restored or reloaded. */
function refreshExpanded(answer) {
  if (!answer?.item?.id) return;
  if (queryState) replaceQueryRow(answer);
  else if (expandedItems.has(answer.item.id)) {
    expandedItems.set(answer.item.id, answer.item);
    expandedVersions.set(answer.item.id, answer.version ?? null);
  }
}

function redrawQuery(focus = null) {
  if (!queryState) return;
  drawQuery({ ...queryState, focus });
}

function gridInput(edit) {
  const kind = edit.field.column.kind;
  if (kind.kind === 'choice') {
    const select = h('select', { 'aria-label': `Edit ${edit.field.column.name}` },
      h('option', { value: '' }, 'No value'),
      ...(kind.choices ?? []).map((choice) => h('option', { value: choice.value }, choice.value)));
    select.value = edit.text;
    return select;
  }
  if (kind.kind === 'yes_no') {
    const select = h('select', { 'aria-label': `Edit ${edit.field.column.name}` },
      h('option', { value: '' }, 'No value'),
      h('option', { value: 'true' }, 'Yes'),
      h('option', { value: 'false' }, 'No'));
    select.value = edit.text;
    return select;
  }
  const type = kind.kind === 'date' && !kind.time ? 'date' : 'text';
  return h('input', {
    type,
    inputmode: kind.kind === 'number' || kind.kind === 'currency' ? 'decimal' : null,
    value: edit.text,
    'aria-label': `Edit ${edit.field.column.name}`,
  });
}

async function beginGridEdit(cell, row, field) {
  if (cell.dataset.editing === 'true') return;
  const current = await ensureCurrentRow(row);
  if (!current) return;
  const edit = startEdit(current, field);
  const input = gridInput(edit);
  const error = h('p', { class: 'field-error', role: 'alert', hidden: true });
  cell.dataset.editing = 'true';
  cell.replaceChildren(input, error);
  input.focus();
  input.select?.();

  input.addEventListener('keydown', async (event) => {
    if (event.key === 'Escape') {
      event.preventDefault();
      redrawQuery({ kind: 'cell', id: cellFocusId(edit.itemId, edit.columnId) });
      return;
    }
    if (event.key !== 'Enter') return;
    event.preventDefault();
    const finished = finishEdit(edit, input.value);
    if (!finished.ok) {
      error.textContent = finished.reason;
      error.hidden = false;
      return;
    }
    input.disabled = true;
    const result = await api('PATCH', `/lists/${seg(listId)}/items/${seg(edit.itemId)}`, finished.patch);
    input.disabled = false;
    if (!result.ok) {
      if (result.status === 409 && result.error === 'item_changed' && result.data?.item) {
        replaceQueryRow(result.data);
        redrawQuery({ kind: 'cell', id: cellFocusId(edit.itemId, edit.columnId) });
        showMessage($('status'), `${savedByName(result.data) || 'Someone'} saved this item meanwhile. Their value is shown.`);
        return;
      }
      if (result.error === 'invalid_value' && result.data?.column === edit.columnId) {
        error.textContent = result.data.reason || 'Check this value.';
        error.hidden = false;
        input.focus();
        return;
      }
      showMessage($('error'), viewErrorMessage(result, resolved));
      input.focus();
      return;
    }
    replaceQueryRow(result.data);
    redrawQuery({ kind: 'cell', id: cellFocusId(edit.itemId, edit.columnId) });
    showMessage($('status'), 'The field was saved.');
  });
}

function typeHasRepeatingGroups(group) {
  return (group?.groups ?? []).some((child) => child.repeating || typeHasRepeatingGroups(child));
}

async function toggleExpanded(row, button) {
  const item = itemRecord(row);
  if (expandedRows.has(item.id)) {
    expandedRows.delete(item.id);
    redrawQuery({ kind: 'expand', id: item.id });
    return;
  }
  button.disabled = true;
  if (expandedNeedsFetch(expandedItems.has(item.id), expandedVersions.get(item.id), rowVersion(row))) {
    const result = await api('GET', `/lists/${seg(listId)}/items/${seg(item.id)}`);
    button.disabled = false;
    if (!result.ok) return showMessage($('error'), viewErrorMessage(result, resolved));
    expandedItems.set(item.id, result.data.item);
    expandedVersions.set(item.id, result.data.version ?? null);
    replaceQueryRow(result.data);
  }
  expandedRows.add(item.id);
  redrawQuery({ kind: 'expand', id: item.id });
}

function expandedItemRow(item, columnCount) {
  const contents = (resolved?.root?.groups ?? []).map((group) => readOnlyGroup(group, item.groups ?? {}));
  return h('tr', { class: 'list-expanded-row' },
    h('td', { colspan: columnCount }, h('div', { class: 'list-expanded-content' }, ...contents)));
}

function readOnlyGroup(group, storedGroups) {
  const entries = Array.isArray(storedGroups?.[group.id]) ? storedGroups[group.id] : [];
  const visible = (group.fields ?? []).filter((field) => field.column && !field.uses?.hidden);
  const hasNested = (group.groups ?? []).length > 0;
  const headings = visible.map((field) => h('th', { scope: 'col' }, field.column.name));
  if (hasNested) headings.push(h('th', { scope: 'col' }, 'Groups'));
  const rows = entries.map((entry) => {
    const cells = visible.map((field) => h('td', {}, formatValue(
      field.column,
      entry.values?.[field.column.id],
      regionalSettings().language,
      regionalSettings().timeZone,
    )));
    if (hasNested) {
      cells.push(h('td', { class: 'list-nested-groups' },
        ...group.groups.map((nested) => readOnlyGroup(nested, entry.groups ?? {}))));
    }
    if (cells.length === 0) cells.push(h('td', { class: 'meta' }, 'Entry'));
    return h('tr', {}, ...cells);
  });
  if (rows.length === 0) {
    rows.push(h('tr', {}, h('td', { colspan: Math.max(1, headings.length), class: 'meta' }, `No ${group.name.toLowerCase()}.`)));
  }
  return h('section', { class: 'list-expanded-group' },
    h('h3', {}, group.name),
    h('div', { class: 'scroll' }, h('table', { class: 'banded list-nested-table' },
      h('thead', {}, h('tr', {}, ...(headings.length ? headings : [h('th', { scope: 'col' }, group.name)]))),
      h('tbody', {}, ...rows))));
}

function findItemButton(id) {
  return [...$('items').querySelectorAll('[data-item-id]')].find((button) => button.dataset.itemId === id);
}

function syncPresentation(view) {
  const available = kanbanColumns(resolved);
  const selected = available.find((field) => field.column.id === view.kanban?.column) ?? null;
  $('table-mode').setAttribute('aria-pressed', view.mode === 'table' ? 'true' : 'false');
  $('kanban-mode').setAttribute('aria-pressed', view.mode === 'kanban' ? 'true' : 'false');
  $('kanban-field-label').hidden = view.mode !== 'kanban';
  $('kanban-field').replaceChildren(
    h('option', { value: '' }, 'Choose a field'),
    ...available.map((field) => h('option', { value: field.column.id }, field.column.name)),
  );
  $('kanban-field').value = selected?.column.id ?? '';
}

async function setPresentation(mode, columnId = null) {
  if (!viewBar) return;
  const current = viewBar.view();
  const available = kanbanColumns(resolved);
  const chosen = available.find((field) => field.column.id === columnId)
    ?? available.find((field) => field.column.id === current.kanban?.column)
    ?? available[0]
    ?? null;
  const next = {
    ...current,
    mode,
    kanban: chosen ? {
      column: chosen.column.id,
      order: current.kanban?.column === chosen.column.id ? current.kanban.order ?? [] : [],
    } : null,
  };
  const reload = current.mode !== mode;
  await viewBar.update(next, { reload });
  if (!reload && queryState) {
    queryState.view = next;
    redrawQuery({ kind: 'mode', id: mode });
  }
  (mode === 'kanban' ? $('kanban-mode') : $('table-mode')).focus();
}

function drawKanban(rows, pinned, fields, view) {
  $('table-panel').hidden = true;
  $('kanban-panel').hidden = false;
  const field = kanbanColumns(resolved).find((candidate) => candidate.column.id === view.kanban?.column) ?? null;
  $('kanban-empty').hidden = Boolean(field);
  if (!field) {
    $('kanban-board').replaceChildren();
    return;
  }
  const unique = new Map();
  for (const row of [...pinned, ...rows]) unique.set(itemRecord(row)?.id, row);
  const boardLanes = lanes(view, field, [...unique.values()]);
  $('kanban-board').replaceChildren(...boardLanes.map((lane) => kanbanLane(lane, boardLanes, field, fields)));
}

function kanbanLane(lane, boardLanes, field, fields) {
  const section = h('section', {
    class: 'list-kanban-lane',
    'data-lane-value': lane.value ?? '',
  });
  if (lane.colour) section.style.setProperty('--lane-colour', lane.colour);
  const count = h('span', { class: 'mark' }, String(lane.items.length));
  const body = h('div', { class: 'list-kanban-cards' });
  let shown = 50;
  const draw = () => {
    const cards = lane.items.slice(0, shown).map((row) => kanbanCard(row, boardLanes, field, fields));
    const more = lane.items.length > shown
      ? h('button', { type: 'button', class: 'plain' }, `Show more (${lane.items.length - shown})`)
      : null;
    more?.addEventListener('click', () => {
      shown += 50;
      draw();
    });
    body.replaceChildren(...cards, ...(more ? [more] : []));
  };
  section.addEventListener('dragover', (event) => {
    event.preventDefault();
    section.classList.add('drag-over');
  });
  section.addEventListener('dragleave', () => section.classList.remove('drag-over'));
  section.addEventListener('drop', (event) => {
    event.preventDefault();
    section.classList.remove('drag-over');
    const id = event.dataTransfer?.getData('text/plain') || draggedCardId;
    const row = findQueryRow(id);
    if (row) moveCard(row, field, lane.value);
  });
  draw();
  section.append(h('h3', {}, h('span', {}, lane.label), count), body);
  return section;
}

function kanbanCard(row, boardLanes, field, fields) {
  const item = itemRecord(row);
  const titleField = resolved?.root?.fields?.find((candidate) => (candidate.column?.kind?.kind ?? candidate.column?.kind) === 'text');
  const rawTitle = titleField ? item.values?.[titleField.column.id] : null;
  const title = typeof rawTitle === 'string' && rawTitle.trim() ? rawTitle : 'Untitled item';
  const details = fields
    .filter(({ field: visible }) => visible.column.id !== titleField?.column.id)
    .slice(0, 3);
  const article = h('article', {
    class: 'card list-kanban-card',
    draggable: 'true',
    tabindex: '-1',
    'data-focus-kind': 'card',
    'data-focus-id': item.id,
  });
  article.addEventListener('dragstart', (event) => {
    draggedCardId = item.id;
    event.dataTransfer?.setData('text/plain', item.id);
    if (event.dataTransfer) event.dataTransfer.effectAllowed = 'move';
  });
  article.addEventListener('dragend', () => { draggedCardId = null; });
  const open = h('button', {
    type: 'button',
    class: 'plain list-kanban-open',
    'data-item-id': item.id,
    'data-focus-kind': 'item',
    'data-focus-id': item.id,
  }, title);
  open.addEventListener('click', () => openItem(item.id, open));
  const values = details.map(({ field: visible }) => h('p', { class: 'meta' },
    h('strong', {}, `${visible.column.name}: `),
    formatValue(visible.column, item.values?.[visible.column.id], regionalSettings().language, regionalSettings().timeZone) || '\u2014'));
  const move = h('details', { class: 'list-card-move' }, h('summary', {}, 'Move to'),
    h('div', { class: 'toolbar' }, ...boardLanes
      .filter((lane) => lane.value !== (item.values?.[field.column.id] ?? null))
      .map((lane) => {
        const button = h('button', { type: 'button', class: 'ghost small' }, lane.label);
        button.addEventListener('click', () => moveCard(row, field, lane.value));
        return button;
      })));
  article.append(open, ...values, move);
  return article;
}

function findQueryRow(id) {
  return [...(queryState?.pinned ?? []), ...(queryState?.items ?? [])]
    .find((row) => itemRecord(row)?.id === id) ?? null;
}

async function moveCard(row, field, laneValue) {
  const current = await ensureCurrentRow(row);
  if (!current) return;
  const item = itemRecord(current);
  const patch = drop(current, field, laneValue);
  if (!patch) {
    focusControl(document, 'card', item.id);
    return;
  }
  const result = await api('PATCH', `/lists/${seg(listId)}/items/${seg(item.id)}`, patch);
  if (!result.ok) {
    if (result.status === 409 && result.error === 'item_changed' && result.data?.item) {
      replaceQueryRow(result.data);
      redrawQuery({ kind: 'card', id: item.id });
      showMessage($('status'), `${savedByName(result.data) || 'Someone'} saved this item meanwhile. The card was returned to its current lane.`);
      return;
    }
    // A refused drop says the server's reason (a required value, say), not a generic sentence.
    showMessage($('error'), dropRefusal(result, (id) => columns.get(id)?.name)
      ?? viewErrorMessage(result, resolved));
    focusControl(document, 'card', item.id);
    return;
  }
  replaceQueryRow(result.data);
  redrawQuery({ kind: 'card', id: item.id });
  showMessage($('status'), 'The card was moved.');
}

function drawPager(count, pinned, total, offset, hasNext) {
  const { first, last } = pagerRange(count, total, offset);
  const pinText = pinned ? ` · ${pinned} pinned` : '';
  $('page-status').textContent = `${first}–${last} of ${total}${pinText}`;
  $('previous-page').disabled = offset === 0;
  $('next-page').disabled = !hasNext;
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
  if (!result.ok) return showMessage($('error'), viewErrorMessage(result, resolved));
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
    }, addButtonName(group.name));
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
    const label = entryLabel(group.name, index);
    const actions = h('div', { class: 'entry-actions' }, h('strong', {}, label));
    const up = entryButton('Up', `Move ${label} up`, entry, 'up', index === 0, () => moveGroupEntry(entry.key, -1, 'up'));
    const down = entryButton('Down', `Move ${label} down`, entry, 'down', index === group.entries.length - 1, () => moveGroupEntry(entry.key, 1, 'down'));
    const remove = entryButton('Remove', `Remove ${label}`, entry, 'remove', false, () => removeGroupEntry(group, entry, index));
    actions.append(h('span', { class: 'spacer' }), up, down, remove);
    article.append(actions);
  }
  article.append(renderFieldSet(entry.fields, `${group.name} ${index + 1}`));
  for (const nested of entry.groups) {
    const nestedSection = renderGroup(nested, depth + 1);
    if (nested.repeating) {
      const add = nestedSection.querySelector('[data-group-add]');
      add.replaceWith(nestedAddButton(nested, entry, group.name, index));
    }
    article.append(nestedSection);
  }
  return article;
}

function nestedAddButton(group, parentEntry, parentGroupName, parentIndex) {
  const button = h('button', {
    type: 'button',
    class: 'plain small',
    'data-group-add': group.id,
    'data-group-parent-key': parentEntry.key,
  }, addButtonName(group.name, parentGroupName, parentIndex));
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
  if (kind.kind === 'person') return searchControl(field, id, errorId, (query) => personOptions(field.column.id, query), 'Search people', 'name', Boolean(kind.multiple));
  if (kind.kind === 'lookup') return searchControl(field, id, errorId, (query) => lookupOptions(field.column.id, kind, query), 'Search items', 'shown', false);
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
  function drawOptions(options) {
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
  const search = createPickerSearch({ find, draw: drawOptions });
  function hideOptions() {
    search.cancel();
    listbox.hidden = true;
    input.setAttribute('aria-expanded', 'false');
  }
  input.addEventListener('input', () => {
    search.debounce(input.value.trim());
  });
  input.addEventListener('focus', () => {
    search.now(input.value.trim());
  });
  input.addEventListener('keydown', (event) => {
    if (event.key === 'Escape') {
      event.stopPropagation();
      hideOptions();
    }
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
      event.stopPropagation();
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

async function personOptions(column, query) {
  const result = await api('GET', `/lists/${seg(listId)}/people?q=${seg(query)}&column=${seg(column)}`);
  return result.ok ? result.data.people : [];
}

async function lookupOptions(column, kind, query) {
  const result = await api('GET', `/lists/${seg(listId)}/lookup/${seg(column)}?q=${seg(query)}`);
  return result.ok ? result.data.items.map((entry) => ({ ...entry, list: kind.list })) : [];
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
    else showMessage($('item-error'), viewErrorMessage(result, resolved));
    return;
  }
  editorItemId = result.data.item.id;
  editorVersion = result.data.version;
  editorModel = formModel(resolved, { ...result.data.item, version: editorVersion });
  editorDirty = false;
  refreshExpanded(result.data);
  drawItemForm();
  await structureWatcher?.refresh();
  if (!$('history-panel').hidden) {
    historyBefore = null;
    await loadHistory(true);
  }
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
    refreshExpanded(current);
    redrawQuery();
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
    return showMessage($('item-error'), viewErrorMessage(result, resolved));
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
  const kind = returnFocus?.dataset?.focusKind;
  const id = returnFocus?.dataset?.focusId;
  if (kind && id) focusControl(document, kind, id, returnFocus?.isConnected ? returnFocus : null);
  else returnFocus?.isConnected && returnFocus.focus();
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
  const generation = ++historyLoadGeneration;
  showMessage($('history-error'), '');
  const before = historyBefore ? `&before=${seg(historyBefore)}` : '';
  const result = await api('GET', `/lists/${seg(listId)}/items/${seg(editorItemId)}/history?limit=50${before}`);
  if (generation !== historyLoadGeneration) return;
  if (!result.ok) return showMessage($('history-error'), viewErrorMessage(result, resolved));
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
    return showMessage($('history-error'), viewErrorMessage(result, resolved));
  }
  editorVersion = result.data.version;
  editorModel = formModel(resolved, { ...result.data.item, version: editorVersion });
  editorDirty = false;
  refreshExpanded(result.data);
  drawItemForm();
  showPanel('item-panel');
  await loadItems({ focus: editorItemId });
  showMessage(
    $('status'),
    result.data.unchanged
      ? 'Already the same as this version'
      : 'That version was restored as a new version.',
  );
}

async function openBin(trigger) {
  if (!(await confirmDiscardChanges())) return;
  returnFocus = trigger;
  editorDirty = false;
  showPanel('bin-panel');
  await loadBin();
}

async function loadBin(reset = true) {
  showMessage($('bin-error'), '');
  const first = reset || !binPager;
  if (first) {
    binPager = createBinPager(listInfo.can.manage ? [1, 2] : [1], (stage, before) => {
      const cursor = before ? `&before=${seg(before)}` : '';
      return api('GET', `/lists/${seg(listId)}/bin?stage=${stage}${cursor}`);
    });
  }
  $('more-bin').disabled = true;
  const result = await (first ? binPager.reset() : binPager.more());
  $('more-bin').disabled = false;
  if (!result.ok) return showMessage($('bin-error'), viewErrorMessage(result, resolved));
  $('bin-list').replaceChildren(...result.entries.map(binRow));
  $('bin-empty').hidden = result.entries.length !== 0;
  $('more-bin').hidden = !result.more;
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
      h('strong', {}, entry.damaged ? '(damaged)' : (entry.title || 'Untitled item')),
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
  if (!result.ok) return showMessage($('bin-error'), viewErrorMessage(result, resolved));
  await Promise.all([loadBin(), loadItems()]);
  showMessage($('status'), 'The item was restored.');
}

async function moveToSecondStage(entry, button) {
  button.disabled = true;
  const result = await api('POST', `/lists/${seg(listId)}/bin/${seg(entry.item)}/second-stage`);
  button.disabled = false;
  if (!result.ok) return showMessage($('bin-error'), viewErrorMessage(result, resolved));
  await loadBin();
  showMessage($('status'), 'The item was moved to the second recycle-bin stage.');
}

async function purgeFromBin(entry, button) {
  if (!(await confirmDialog(`Purge ${entry.title || 'this item'}? Its row will be removed, while Git keeps its history.`, 'Purge item'))) return button.focus();
  button.disabled = true;
  const result = await api('POST', `/lists/${seg(listId)}/bin/${seg(entry.item)}/purge`);
  button.disabled = false;
  if (!result.ok) return showMessage($('bin-error'), viewErrorMessage(result, resolved));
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
