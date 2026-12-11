import {
  api,
  confirmDialog,
  h,
  messageFor,
  seg,
  showMessage,
} from './common.js';
import { setupMenu } from './menu.js';
import { createPickerSearch } from './picker-search.js';
import { dragToClose, phoneShellNow } from './sheet.js';
import {
  RELATIVE_PERIODS,
  cycleSort,
  defaultView,
  filterChips,
  fitToType,
  harvestLabels,
  moveColumn,
  resetToParent,
  setFilter,
  setWidth,
  toQuery,
  toggleColumn,
  togglePin,
} from './view-model.js';

const copy = (value) => structuredClone(value);

/** Discards personal parent links whose shared view no longer exists. */
export function normaliseViewsAnswer(answer) {
  const next = copy(answer);
  next.shared = Array.isArray(next.shared) ? next.shared : [];
  next.personal = Array.isArray(next.personal) ? next.personal : [];
  const sharedIds = new Set(next.shared.map((view) => view.id));
  for (const personal of next.personal) {
    if (!sharedIds.has(personal.view.parent)) personal.view.parent = null;
  }
  return next;
}

/** Chooses a remembered visible view, then the list's live shared default. */
export function initialViewId(answer, remembered) {
  const ids = new Set([
    ...answer.shared.map((view) => view.id),
    ...answer.personal.map(({ view }) => view.id),
  ]);
  if (ids.has(remembered)) return remembered;
  if (ids.has(answer.default_view)) return answer.default_view;
  return null;
}

/** Builds one query while retaining the loaded saved view (as the server fits it) as the comparison baseline. */
export function queryBody(state, offset, timeZone) {
  return toQuery(state.view, offset, timeZone, state.saved, state.resolved ?? null);
}

const fieldName = (resolved, columnId) => {
  const walk = (group) => {
    for (const field of group?.fields ?? []) {
      if (field.column?.id === columnId) return field.column.name;
    }
    for (const child of group?.groups ?? []) {
      const found = walk(child);
      if (found) return found;
    }
    return null;
  };
  return walk(resolved?.root);
};

/**
 * The sentence for a refused list or view request. `saving` says a view was being saved (a
 * refusal without a column is then about its name or shape rather than the query);
 * `savedView` says the request named a saved view, so a 404 means the view is gone.
 */
export function viewErrorMessage(result, resolved, { saving = false, savedView = false } = {}) {
  const data = result?.data ?? {};
  switch (result?.error) {
    case 'views_changed':
      return 'Someone else changed the shared views. Your change was not saved; check it and save again.';
    case 'view_changed':
      return 'This view was changed in another tab or window. Your change was not saved; save again to replace it.';
    case 'invalid_view': {
      if (data.column) {
        const name = fieldName(resolved, data.column);
        return name
          ? `The view’s setting for ${name} cannot be used. Change or remove it and try again.`
          : 'One of the view’s fields is no longer in this list. Change the view and try again.';
      }
      return saving
        ? 'That view name or one of its settings cannot be used. Choose a different name and check the filters.'
        : 'This view’s filters or sort cannot be used. Change them and try again.';
    }
    case 'invalid_value':
      return typeof data.reason === 'string' && data.reason ? data.reason : 'Check this value and try again.';
    case 'type_broken':
      return 'This list’s content type cannot be read, so the list cannot be used until an administrator repairs the type.';
    case 'structure_pending':
      return 'This list’s structure is being updated. Try again in a moment.';
    case 'not_found':
      return saving || savedView
        ? 'This view no longer exists. Choose another view.'
        : messageFor(result.error);
    default:
      return messageFor(result?.error);
  }
}

/**
 * The views after a `409 views_changed`: the answer's shared views, default and version replace
 * the stale ones, while this person's own views are kept.
 */
export function adoptViewsConflict(views, data) {
  return normaliseViewsAnswer({
    ...copy(views),
    shared: Array.isArray(data?.shared) ? data.shared : views?.shared ?? [],
    default_view: data?.default_view ?? null,
    views_version: data?.views_version ?? views?.views_version,
  });
}

/** The views after a `409 view_changed` on one personal view: its stored version is adopted. */
export function adoptViewConflict(views, viewId, version) {
  const next = copy(views);
  for (const entry of next.personal ?? []) {
    if (entry.view.id === viewId) entry.version = version;
  }
  return next;
}

/** Loads one table page or every Kanban row in the query route's largest windows. */
export async function loadQueryPages(request, state, offset, timeZone) {
  const kanban = state.view.mode === 'kanban';
  const limit = kanban ? 200 : state.view.page_size;
  let nextOffset = kanban ? 0 : offset;
  let first = null;
  const items = [];
  while (true) {
    const result = await request({ ...queryBody(state, nextOffset, timeZone), limit });
    if (!result.ok) return result;
    const data = result.data ?? {};
    first ??= data;
    const page = Array.isArray(data.items) ? data.items : [];
    items.push(...page);
    const total = Number(data.total) || 0;
    if (!kanban || items.length >= total || page.length === 0) {
      return { ...result, data: { ...first, items, total } };
    }
    nextOffset += page.length;
  }
}

/** Mirrors the server's item-level multi-value sorting restriction. */
export function columnCanSort(column) {
  const kind = column?.kind?.kind ?? column?.kind;
  return !((kind === 'choice' || kind === 'person') && column?.kind?.multiple);
}

const itemRecord = (row) => (row?.item && typeof row.item === 'object' ? row.item : row);

/** Runs asynchronous work while allowing only the newest request to update the page. */
export function createLatestRequest() {
  let latestRequest = 0;
  return {
    async run(work, accept) {
      const requestId = ++latestRequest;
      const answer = await work();
      if (requestId !== latestRequest) return false;
      return accept(answer);
    },
  };
}

/** Whether the selected view may be deleted by the current viewer. */
export function canDeleteView(kind, canManage) {
  return kind === 'personal' || (kind === 'shared' && canManage);
}

/** Focuses a newly drawn control with the same stable kind and id. */
export function focusControl(root, kind, id, fallback = null) {
  const controls = root?.querySelectorAll?.('[data-focus-kind][data-focus-id]') ?? [];
  const matching = [...controls].find((control) => control.dataset.focusKind === kind && control.dataset.focusId === id);
  (matching ?? fallback)?.focus?.();
  return Boolean(matching);
}

/** Reconciles saved server pins with the working view without repeating an unpinned row on later pages. */
export function reconcilePinRows(data, currentPinned, savedPinned, queryOffset, extraRows = []) {
  const wanted = new Set(Array.isArray(currentPinned) ? currentPinned : []);
  const saved = new Set(Array.isArray(savedPinned) ? savedPinned : []);
  const serverPinned = Array.isArray(data?.pinned) ? data.pinned : [];
  const pageItems = Array.isArray(data?.items) ? data.items : [];
  const known = new Map([...serverPinned, ...pageItems, ...extraRows]
    .map((row) => [itemRecord(row)?.id, row])
    .filter(([id]) => id));
  const restored = serverPinned.filter((row) => {
    const id = itemRecord(row)?.id;
    return saved.has(id) && !wanted.has(id);
  });
  const shownItems = queryOffset === 0 ? [...restored, ...pageItems] : pageItems;
  return {
    items: shownItems.filter((row) => !wanted.has(itemRecord(row)?.id)),
    pinned: [...wanted].flatMap((id) => known.has(id) ? [known.get(id)] : []),
    total: (Number(data?.total) || 0) + restored.length,
    offset: queryOffset + (queryOffset > 0 ? restored.length : 0),
    dropped: Number(data?.dropped) || 0,
    missing: [...wanted].filter((id) => !known.has(id)),
  };
}

/** The results drawn after a refused query: no rows, no pages, marked as failed. */
export function failedResult(view, focus = null) {
  return {
    items: [],
    pinned: [],
    total: 0,
    serverTotal: 0,
    offset: 0,
    dropped: 0,
    hasNext: false,
    failed: true,
    view: copy(view),
    focus,
  };
}

/** Gives the inclusive first and last item numbers represented by the drawn rows. */
export function pagerRange(count, total, offset) {
  if (count === 0) return { first: 0, last: 0 };
  return { first: offset + 1, last: Math.min(offset + count, total) };
}

/** Whether the server has another unpinned page, independent of restored display-only rows. */
export function hasNextPage(offset, pageSize, serverTotal) {
  return offset + pageSize < serverTotal;
}

const sameView = (left, right) => JSON.stringify(left) === JSON.stringify(right);

const fieldList = (resolved) => (resolved?.root?.fields ?? [])
  .filter((field) => field.column && typeof field.column === 'object' && !field.uses?.hidden);

const newId = () => {
  if (globalThis.crypto?.randomUUID) return globalThis.crypto.randomUUID();
  const tail = `${Date.now().toString(16)}${Math.floor(Math.random() * 0x10000).toString(16)}`
    .padStart(12, '0')
    .slice(-12);
  return `00000000-0000-4000-8000-${tail}`;
};

/** Wires the list page's saved views, filters, columns, sorting, pins and query paging. */
export function createListViews({
  listId,
  resolved,
  locale,
  timeZone,
  onResults,
  fitWidth,
}) {
  const $ = (id) => document.getElementById(id);
  const storageKey = `sharecraft:list:${listId}:view`;
  const availableFields = fieldList(resolved);
  const fieldsById = new Map(availableFields.map((field) => [field.column.id, field]));
  const viewMenu = setupMenu($('view-picker'), $('view-menu'));
  const saveMenu = setupMenu($('save-view'), $('save-view-menu'));
  const pickerLabels = new Map();
  let views = null;
  let view = defaultView(resolved);
  let saved = null;
  let selectedKind = null;
  let selectedVersion = null;
  let offset = 0;
  let total = 0;
  let localDropped = 0;
  let lastResult = null;
  const latestQuery = createLatestRequest();

  function rememberedView() {
    try {
      return localStorage.getItem(storageKey);
    } catch {
      return null;
    }
  }

  function rememberView(id) {
    try {
      if (id) localStorage.setItem(storageKey, id);
      else localStorage.removeItem(storageKey);
    } catch {
      // Storage can be unavailable in a private or locked-down browser.
    }
  }

  function entries() {
    return [
      ...(views?.shared ?? []).map((entry) => ({ kind: 'shared', view: entry, version: null })),
      ...(views?.personal ?? []).map((entry) => ({ kind: 'personal', ...entry })),
    ];
  }

  function selectedEntry(id) {
    return entries().find((entry) => entry.view.id === id) ?? null;
  }

  function baseline() {
    return saved ? fitToType(saved, resolved).view : defaultView(resolved);
  }

  function changed() {
    return !sameView(view, baseline());
  }

  function showError(result, options = {}) {
    showMessage($('error'), viewErrorMessage(result, resolved, options));
  }

  /**
   * Shows why a view save, default change or delete was refused. After a conflict the answer's
   * current shared views (or this view's stored version) are adopted and the bar is redrawn, so
   * the next attempt can succeed without a reload; the working view is kept.
   */
  function refuseSave(result) {
    if (result.status === 409 && result.error === 'views_changed' && views) {
      views = adoptViewsConflict(views, result.data);
      if (selectedKind === 'shared') {
        const current = views.shared.find((entry) => entry.id === view.id);
        if (current) saved = copy(current);
        else {
          // The shared view was deleted meanwhile: keep the working settings as an unsaved view.
          view = { ...view, id: null, parent: null };
          saved = null;
          selectedKind = null;
          selectedVersion = null;
          rememberView(null);
        }
      }
      if (selectedKind === 'personal' && view.parent && !views.shared.some((entry) => entry.id === view.parent)) {
        view = { ...view, parent: null };
      }
    } else if (result.status === 409 && result.error === 'view_changed' && views && selectedKind === 'personal') {
      const version = result.data?.version ?? null;
      views = adoptViewConflict(views, view.id, version);
      selectedVersion = version;
    }
    drawBar();
    showError(result, { saving: true });
  }

  function drawMenus() {
    const all = menuButton('All items', view.id === null, () => select(null));
    const shared = (views?.shared ?? []).map((entry) => menuButton(
      `${entry.name}${views.default_view === entry.id ? ' (default)' : ''}`,
      view.id === entry.id,
      () => select(entry.id),
    ));
    const personal = (views?.personal ?? []).map(({ view: entry }) => menuButton(
      entry.name,
      view.id === entry.id,
      () => select(entry.id),
    ));
    $('view-menu').replaceChildren(
      h('li', { role: 'none', class: 'menu-label' }, 'Shared views'),
      h('li', { role: 'none' }, all),
      ...shared.map((button) => h('li', { role: 'none' }, button)),
      h('li', { role: 'separator' }),
      h('li', { role: 'none', class: 'menu-label' }, 'My views'),
      ...(personal.length
        ? personal.map((button) => h('li', { role: 'none' }, button))
        : [h('li', { role: 'none', class: 'meta' }, 'No personal views')]),
    );

    const actions = [
      actionButton('Save as new personal view', () => savePersonal(false)),
      ...(selectedKind === 'personal' ? [actionButton('Update this personal view', () => savePersonal(true))] : []),
      ...(views?.can_manage ? [actionButton('Save as new shared view', () => saveShared(false, false))] : []),
      ...(views?.can_manage && selectedKind === 'shared'
        ? [actionButton('Update this shared view', () => saveShared(true, false))]
        : []),
      ...(views?.can_manage ? [actionButton('Save as list default', () => saveAsDefault())] : []),
      ...(canDeleteView(selectedKind, Boolean(views?.can_manage))
        ? [actionButton(`Delete ${view.name}`, deleteSelected, 'danger')]
        : []),
    ];
    $('save-view-menu').replaceChildren(...actions.map((button) => h('li', { role: 'none' }, button)));
  }

  function menuButton(label, current, activate) {
    const button = h('button', {
      type: 'button',
      role: 'menuitem',
      class: 'plain',
      'aria-current': current ? 'true' : null,
    }, label);
    button.addEventListener('click', activate);
    return button;
  }

  function actionButton(label, activate, className = 'plain') {
    const button = h('button', { type: 'button', role: 'menuitem', class: className }, label);
    button.addEventListener('click', activate);
    return button;
  }

  function drawBar(dropped = localDropped) {
    $('view-picker').textContent = view.name;
    $('view-changed').hidden = !changed();
    $('view-dropped').hidden = dropped <= 0;
    $('view-dropped').textContent = dropped === 1
      ? '1 filter no longer applies'
      : `${dropped} filters no longer apply`;
    const parent = selectedKind === 'personal' ? selectedEntry(view.parent) : null;
    $('reset-view').hidden = !parent || parent.kind !== 'shared';
    const chips = filterChips(view, resolved, locale, pickerLabels);
    $('view-filters').replaceChildren(...chips.map((chip, index) => {
      const remove = h('button', {
        type: 'button',
        class: 'ghost small',
        'aria-label': `Remove ${chip.text} filter`,
        'data-focus-kind': 'filter-chip',
        'data-focus-id': chip.columnId,
      }, 'Remove');
      remove.addEventListener('click', async () => {
        const nextId = chips[index + 1]?.columnId ?? null;
        if (await update(setFilter(view, chip.columnId, null))) {
          focusControl(document, 'filter-chip', nextId, $('view-picker'));
        }
      });
      return h('span', { class: 'chip' }, h('span', {}, chip.text), remove);
    }));
    drawMenus();
  }

  function loadEntry(entry) {
    if (!entry) {
      view = defaultView(resolved);
      saved = null;
      selectedKind = null;
      selectedVersion = null;
      localDropped = 0;
      return;
    }
    saved = copy(entry.view);
    const fitted = fitToType(saved, resolved);
    view = fitted.view;
    selectedKind = entry.kind;
    selectedVersion = entry.version;
    localDropped = fitted.dropped;
  }

  async function select(id, { remember = true } = {}) {
    viewMenu.close(false);
    loadEntry(id ? selectedEntry(id) : null);
    offset = 0;
    if (remember) rememberView(view.id);
    drawBar();
    await query();
  }

  async function load() {
    const result = await api('GET', `/lists/${seg(listId)}/views`);
    if (!result.ok) {
      showError(result);
      return false;
    }
    views = normaliseViewsAnswer(result.data);
    await select(initialViewId(views, rememberedView()), { remember: false });
    return true;
  }

  async function query({ focus = null } = {}) {
    showMessage($('error'), '');
    const requestedView = copy(view);
    const requestedSaved = copy(saved);
    const requestedOffset = offset;
    return latestQuery.run(async () => {
      const result = await loadQueryPages(
        (body) => api('POST', `/lists/${seg(listId)}/query`, body),
        { view: requestedView, saved: requestedSaved, resolved },
        requestedOffset,
        timeZone,
      );
      if (!result.ok) return { result };
      const queryTotal = Number(result.data?.total) || 0;
      const reconciled = await reconcilePins(result.data, requestedView, requestedSaved, requestedOffset);
      return { result, queryTotal, reconciled };
    }, async ({ result, queryTotal, reconciled }) => {
      if (!result.ok) {
        // Never leave the previous rows under the new chips: show no rows and say why.
        total = 0;
        offset = 0;
        lastResult = failedResult(view, focus);
        drawBar();
        onResults(lastResult);
        showError(result, { savedView: Boolean(requestedView.id) });
        return false;
      }
      harvestLabels([...reconciled.items, ...reconciled.pinned], pickerLabels);
      const items = Array.isArray(result.data?.items) ? result.data.items : [];
      if (items.length === 0 && queryTotal > 0 && requestedOffset >= queryTotal) {
        offset = Math.floor((queryTotal - 1) / requestedView.page_size) * requestedView.page_size;
        return query({ focus });
      }
      total = queryTotal;
      offset = queryTotal === 0 ? 0 : requestedOffset;
      lastResult = {
        ...reconciled,
        serverTotal: queryTotal,
        hasNext: hasNextPage(requestedOffset, requestedView.page_size, queryTotal),
        view: copy(view),
        focus,
      };
      drawBar(Math.max(localDropped, Number(result.data?.dropped) || 0));
      onResults(lastResult);
      return true;
    });
  }

  async function reconcilePins(data, workingView, savedView, queryOffset) {
    const first = reconcilePinRows(data, workingView.pinned, savedView?.pinned, queryOffset);
    const extraRows = [];
    await Promise.all(first.missing.map(async (id) => {
      const result = await api('GET', `/lists/${seg(listId)}/items/${seg(id)}`);
      if (result.ok && result.data?.item) extraRows.push(result.data.item);
    }));
    const reconciled = reconcilePinRows(data, workingView.pinned, savedView?.pinned, queryOffset, extraRows);
    delete reconciled.missing;
    return reconciled;
  }

  function redraw() {
    if (!lastResult) return;
    onResults({ ...lastResult, view: copy(view) });
  }

  function update(next, { reload = true } = {}) {
    view = next;
    offset = 0;
    drawBar();
    if (reload) return query();
    redraw();
    return Promise.resolve(true);
  }

  async function page(direction) {
    const next = Math.max(0, offset + direction * view.page_size);
    if (next === offset || next >= Math.max(total, 1)) return;
    offset = next;
    if (await query()) $('items').querySelector('button')?.focus();
  }

  function sort(columnId, additive) {
    return update(cycleSort(view, columnId, additive));
  }

  function pin(itemId) {
    view = togglePin(view, itemId);
    drawBar();
    return query();
  }

  function resize(columnId, width) {
    view = setWidth(view, columnId, width);
    drawBar();
    if (lastResult) lastResult = { ...lastResult, view: copy(view) };
    return view.columns.find((entry) => entry.column === columnId)?.width ?? null;
  }

  function fit(columnId) {
    return resize(columnId, fitWidth(columnId));
  }

  async function savePersonal(overwrite) {
    saveMenu.close(false);
    const name = overwrite ? view.name : await askName('Save personal view', view.name === 'All items' ? '' : view.name);
    if (!name) return;
    const pathId = overwrite ? view.id : newId();
    const next = {
      ...copy(view),
      id: pathId,
      name,
      parent: overwrite ? view.parent : selectedKind === 'shared' ? view.id : view.parent,
    };
    const result = await api('PUT', `/lists/${seg(listId)}/views/personal/${seg(pathId)}`, {
      view: next,
      version: overwrite ? selectedVersion : null,
    });
    if (!result.ok) return refuseSave(result);
    const entry = { view: result.data.view, version: result.data.version };
    const at = views.personal.findIndex(({ view: current }) => current.id === entry.view.id);
    if (at === -1) views.personal.push(entry);
    else views.personal[at] = entry;
    loadEntry({ kind: 'personal', ...entry });
    rememberView(view.id);
    drawBar();
    await query();
    showMessage($('status'), 'The personal view was saved.');
  }

  async function saveShared(overwrite, makeDefault) {
    saveMenu.close(false);
    const name = overwrite ? view.name : await askName(
      makeDefault ? 'Save list default' : 'Save shared view',
      view.name === 'All items' ? '' : view.name,
    );
    if (!name) return;
    const id = overwrite ? view.id : newId();
    const next = { ...copy(view), id, name, parent: null };
    const result = await api('PUT', `/lists/${seg(listId)}/views/shared/${seg(id)}`, {
      view: next,
      views_version: views.views_version,
    });
    if (!result.ok) return refuseSave(result);
    views.views_version = result.data.views_version;
    const at = views.shared.findIndex((entry) => entry.id === id);
    if (at === -1) views.shared.push(result.data.view);
    else views.shared[at] = result.data.view;
    let defaultRefusal = null;
    if (makeDefault) {
      const changedDefault = await api('PUT', `/lists/${seg(listId)}/default-view`, {
        view: id,
        views_version: views.views_version,
      });
      if (changedDefault.ok) {
        views.views_version = changedDefault.data.views_version;
        views.default_view = id;
      } else defaultRefusal = changedDefault;
    }
    // The shared view is saved either way: show it, then say if the default was refused.
    loadEntry({ kind: 'shared', view: result.data.view, version: null });
    rememberView(view.id);
    drawBar();
    await query();
    if (defaultRefusal) {
      refuseSave(defaultRefusal);
      showMessage($('status'), 'The shared view was saved, but it was not made the list default.');
      return;
    }
    showMessage($('status'), makeDefault ? 'The list default view was saved.' : 'The shared view was saved.');
  }

  function saveAsDefault() {
    return selectedKind === 'shared' ? saveShared(true, true) : saveShared(false, true);
  }

  async function deleteSelected() {
    saveMenu.close(false);
    if (!selectedKind) return;
    if (!(await confirmDialog(`Delete the view ${view.name}?`, 'Delete view'))) return;
    const path = selectedKind === 'shared'
      ? `/lists/${seg(listId)}/views/shared/${seg(view.id)}?views_version=${seg(views.views_version)}`
      : `/lists/${seg(listId)}/views/personal/${seg(view.id)}`;
    const result = await api('DELETE', path);
    if (!result.ok) return refuseSave(result);
    const refreshed = await api('GET', `/lists/${seg(listId)}/views`);
    if (!refreshed.ok) return showError(refreshed);
    views = normaliseViewsAnswer(refreshed.data);
    rememberView(null);
    await select(initialViewId(views, null), { remember: false });
    showMessage($('status'), 'The view was deleted.');
  }

  async function reset() {
    const parent = selectedEntry(view.parent);
    if (selectedKind !== 'personal' || parent?.kind !== 'shared') return;
    view = resetToParent(view, parent.view);
    drawBar();
    await savePersonal(true);
  }

  function openColumns(opener) {
    let draft = copy(view);
    const body = h('div', { class: 'list-column-settings' });
    const dialog = dialogShell('Columns', body);
    const cancel = h('button', { type: 'button', class: 'plain' }, 'Cancel');
    const done = h('button', { type: 'button' }, 'Done');
    dialog.append(h('div', { class: 'row end' }, cancel, done));

    function draw() {
      body.replaceChildren(...availableFields.map((field) => {
        const columnId = field.column.id;
        const at = draft.columns.findIndex((entry) => entry.column === columnId);
        const shown = at !== -1;
        const check = h('input', {
          type: 'checkbox', checked: shown, 'aria-label': `Show ${field.column.name}`,
          'data-focus-kind': 'column-check', 'data-focus-id': columnId,
        });
        check.addEventListener('change', () => {
          draft = toggleColumn(draft, columnId);
          draw();
          focusControl(body, 'column-check', columnId);
        });
        const up = h('button', {
          type: 'button', class: 'plain small', disabled: !shown || at === 0, 'aria-label': `Move ${field.column.name} up`,
          'data-focus-kind': 'column-up', 'data-focus-id': columnId,
        }, 'Up');
        const down = h('button', {
          type: 'button', class: 'plain small', disabled: !shown || at === draft.columns.length - 1, 'aria-label': `Move ${field.column.name} down`,
          'data-focus-kind': 'column-down', 'data-focus-id': columnId,
        }, 'Down');
        up.addEventListener('click', () => {
          draft = moveColumn(draft, columnId, -1);
          draw();
          focusControl(body, 'column-up', columnId);
        });
        down.addEventListener('click', () => {
          draft = moveColumn(draft, columnId, 1);
          draw();
          focusControl(body, 'column-down', columnId);
        });
        const width = h('input', {
          type: 'number', min: 60, max: 800, step: 1,
          value: shown ? draft.columns[at].width ?? '' : '',
          disabled: !shown,
          'aria-label': `${field.column.name} width in pixels`,
          placeholder: 'Auto',
        });
        width.addEventListener('change', () => {
          if (width.value !== '') draft = setWidth(draft, columnId, Number(width.value));
        });
        const fitButton = h('button', {
          type: 'button', class: 'plain small', disabled: !shown, 'aria-label': `Fit ${field.column.name} width`,
          'data-focus-kind': 'column-fit', 'data-focus-id': columnId,
        }, 'Fit');
        fitButton.addEventListener('click', () => {
          draft = setWidth(draft, columnId, fitWidth(columnId));
          draw();
          focusControl(body, 'column-fit', columnId);
        });
        return h('div', { class: 'row' }, h('label', { class: 'check grow' }, check, h('span', {}, field.column.name)), up, down, width, fitButton);
      }));
    }

    cancel.addEventListener('click', () => dialog.close());
    done.addEventListener('click', () => {
      dialog.close();
      update(draft);
    });
    draw();
    openDialog(dialog, opener, null, () => opener.focus());
  }

  function openFilter(columnId, opener) {
    const field = fieldsById.get(columnId);
    if (!field) return;
    const current = view.filters.find((filter) => filter.column === columnId)?.condition ?? null;
    const editor = filterEditor(field.column, current);
    const dialog = dialogShell(`Filter ${field.column.name}`, editor.element);
    const clear = h('button', { type: 'button', class: 'plain' }, 'Clear');
    const cancel = h('button', { type: 'button', class: 'plain' }, 'Cancel');
    const apply = h('button', { type: 'button' }, 'Apply');
    dialog.append(h('div', { class: 'row end' }, clear, cancel, apply));
    clear.addEventListener('click', async () => {
      dialog.close();
      if (await update(setFilter(view, columnId, null))) focusControl(document, 'filter', columnId);
    });
    cancel.addEventListener('click', () => dialog.close());
    apply.addEventListener('click', async () => {
      dialog.close();
      if (await update(setFilter(view, columnId, editor.read()))) focusControl(document, 'filter', columnId);
    });
    openDialog(dialog, opener, editor.cancel, () => opener.focus());
    editor.focus?.focus();
  }

  function filterEditor(column, condition) {
    const kind = column.kind?.kind ?? column.kind;
    if (kind === 'text') {
      const input = h('input', { type: 'text', value: condition?.op === 'contains' ? condition.text : '', 'aria-label': `${column.name} contains` });
      return editor(h('label', { class: 'field' }, h('span', {}, 'Contains'), input), input, () => {
        const text = input.value;
        return text === '' ? null : { op: 'contains', text };
      });
    }
    if (kind === 'number' || kind === 'currency') {
      const minimum = h('input', { type: 'text', inputmode: 'decimal', value: condition?.op === 'range' ? condition.min ?? '' : '', 'aria-label': `${column.name} minimum` });
      const maximum = h('input', { type: 'text', inputmode: 'decimal', value: condition?.op === 'range' ? condition.max ?? '' : '', 'aria-label': `${column.name} maximum` });
      return editor(h('div', { class: 'row' }, h('label', { class: 'field' }, h('span', {}, 'Minimum'), minimum), h('label', { class: 'field' }, h('span', {}, 'Maximum'), maximum)), minimum, () => {
        const min = minimum.value.trim();
        const max = maximum.value.trim();
        return min === '' && max === '' ? null : { op: 'range', min: min || null, max: max || null };
      });
    }
    if (kind === 'date') return dateEditor(column, condition);
    if (kind === 'yes_no') {
      const select = h('select', { 'aria-label': `${column.name} value` },
        h('option', { value: '' }, 'Any'), h('option', { value: 'yes' }, 'Yes'), h('option', { value: 'no' }, 'No'));
      select.value = condition?.op === 'is' ? condition.value ? 'yes' : 'no' : '';
      return editor(select, select, () => select.value === '' ? null : { op: 'is', value: select.value === 'yes' });
    }
    if (kind === 'choice') {
      const selected = new Set(condition?.op === 'any_of' ? condition.values : []);
      const checks = (column.kind.choices ?? []).map((choice, index) => {
        const input = h('input', { type: 'checkbox', value: choice.value, checked: selected.has(choice.value), id: `view-choice-${column.id}-${index}` });
        return h('label', { class: 'check', for: input.id }, input, h('span', {}, choice.value));
      });
      const set = h('fieldset', { class: 'choice-set compact' }, h('legend', {}, column.name), ...checks);
      return editor(set, checks[0]?.querySelector('input') ?? set, () => {
        const values = [...set.querySelectorAll('input:checked')].map((input) => input.value);
        return values.length ? { op: 'any_of', values } : null;
      });
    }
    if (kind === 'person' || kind === 'lookup') return pickerEditor(column, condition, kind);
    return editor(h('p', { class: 'meta' }, 'This column cannot be filtered.'), null, () => null);
  }

  function editor(element, focus, read, cancel = null) {
    return { element, focus, read, cancel };
  }

  function dateEditor(column, condition) {
    const mode = h('select', { 'aria-label': `${column.name} date filter` }, h('option', { value: 'between' }, 'From and to'), h('option', { value: 'relative' }, 'Relative period'));
    mode.value = condition?.op === 'relative' ? 'relative' : 'between';
    const from = h('input', { type: 'date', value: condition?.op === 'between' ? condition.from ?? '' : '', 'aria-label': `${column.name} from` });
    const to = h('input', { type: 'date', value: condition?.op === 'between' ? condition.to ?? '' : '', 'aria-label': `${column.name} to` });
    const period = h('select', { 'aria-label': `${column.name} relative period` }, ...RELATIVE_PERIODS.map(({ id, label }) => h('option', { value: id }, label)));
    period.value = condition?.op === 'relative' ? condition.period : 'today';
    const bounds = h('div', { class: 'row' }, h('label', { class: 'field' }, h('span', {}, 'From'), from), h('label', { class: 'field' }, h('span', {}, 'To'), to));
    const relative = h('label', { class: 'field' }, h('span', {}, 'Period'), period);
    const sync = () => {
      bounds.hidden = mode.value !== 'between';
      relative.hidden = mode.value !== 'relative';
    };
    mode.addEventListener('change', sync);
    sync();
    return editor(h('div', {}, h('label', { class: 'field' }, h('span', {}, 'Kind'), mode), bounds, relative), mode, () => {
      if (mode.value === 'relative') return { op: 'relative', period: period.value };
      const start = from.value;
      const end = to.value;
      return start === '' && end === '' ? null : { op: 'between', from: start || null, to: end || null };
    });
  }

  function pickerEditor(column, condition, kind) {
    const ids = new Set(condition?.op === 'any_of_ids' ? condition.ids : []);
    const input = h('input', { type: 'search', role: 'combobox', 'aria-autocomplete': 'list', 'aria-expanded': 'true', autocomplete: 'off', placeholder: kind === 'person' ? 'Search people' : 'Search items', 'aria-label': `Search ${column.name}` });
    const list = h('ul', { class: 'list list-search-options view-picker-options', role: 'listbox' });
    let matches = [];

    function labelOf(entry) {
      return entry.name ?? entry.shown ?? entry.id;
    }

    function draw(found = matches) {
      matches = found.slice(0, 100);
      for (const entry of matches) pickerLabels.set(entry.id, labelOf(entry));
      const byId = new Map(matches.map((entry) => [entry.id, entry]));
      const unnamed = kind === 'person' ? 'A person not shown on this page' : 'An item not shown on this page';
      const selected = [...ids].map((id) => byId.get(id) ?? { id, name: pickerLabels.get(id) ?? unnamed });
      const rest = matches.filter((entry) => !ids.has(entry.id));
      list.replaceChildren(...[...selected, ...rest].map((entry) => {
        const check = h('input', {
          type: 'checkbox', checked: ids.has(entry.id), 'aria-label': `${ids.has(entry.id) ? 'Remove' : 'Add'} ${labelOf(entry)}`,
          'data-focus-kind': 'picker-tick', 'data-focus-id': entry.id,
        });
        check.addEventListener('change', () => {
          if (check.checked && ids.size < 200) ids.add(entry.id);
          else ids.delete(entry.id);
          draw();
          focusControl(list, 'picker-tick', entry.id);
        });
        return h('li', { role: 'option', 'aria-selected': ids.has(entry.id) ? 'true' : 'false' }, h('label', { class: 'check' }, check, h('span', {}, labelOf(entry))));
      }), ...(selected.length || rest.length ? [] : [h('li', { class: 'meta', role: 'presentation' }, 'No matches.') ]));
    }

    async function find(text) {
      const path = kind === 'person'
        ? `/lists/${seg(listId)}/people?q=${seg(text)}&column=${seg(column.id)}`
        : `/lists/${seg(listId)}/lookup/${seg(column.id)}?q=${seg(text)}`;
      const result = await api('GET', path);
      if (!result.ok) return [];
      return kind === 'person' ? result.data.people : result.data.items;
    }

    const search = createPickerSearch({ find, draw });
    input.addEventListener('input', () => search.debounce(input.value.trim()));
    search.now('');
    return editor(h('div', { class: 'list-search' }, input, list), input, () => ids.size ? { op: 'any_of_ids', ids: [...ids] } : null, () => search.cancel());
  }

  function dialogShell(title, ...contents) {
    return h('dialog', { class: 'list-view-dialog', 'aria-label': title },
      h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
      h('div', { class: 'sheet-head' }, h('h2', {}, title)),
      ...contents);
  }

  function openDialog(dialog, opener, cancelWork = null, afterClose = null) {
    document.body.append(dialog);
    const phone = phoneShellNow();
    dialog.classList.toggle('shell-sheet', phone);
    dialog.showModal();
    const stopDrag = phone ? dragToClose(dialog, () => dialog.close(), { handle: dialog.querySelector('.sheet-handle') }) : null;
    dialog.addEventListener('close', () => {
      cancelWork?.();
      stopDrag?.();
      dialog.remove();
      afterClose?.();
    }, { once: true });
    opener?.setAttribute('aria-expanded', 'true');
    dialog.addEventListener('close', () => opener?.setAttribute('aria-expanded', 'false'), { once: true });
  }

  function askName(title, initial) {
    return new Promise((resolve) => {
      const input = h('input', { type: 'text', value: initial, maxlength: 255, required: true, 'aria-label': 'View name' });
      const cancel = h('button', { type: 'button', class: 'plain' }, 'Cancel');
      const saveButton = h('button', { type: 'button' }, 'Save');
      const dialog = dialogShell(title, h('label', { class: 'field' }, h('span', {}, 'View name'), input), h('div', { class: 'row end' }, cancel, saveButton));
      let answer = null;
      cancel.addEventListener('click', () => dialog.close());
      saveButton.addEventListener('click', () => {
        const value = input.value.trim();
        if (!value) return input.focus();
        answer = value;
        dialog.close();
      });
      input.addEventListener('keydown', (event) => {
        if (event.key === 'Enter') {
          event.preventDefault();
          saveButton.click();
        }
      });
      openDialog(dialog, $('save-view'), null, () => resolve(answer));
      input.focus();
    });
  }

  $('columns-button').addEventListener('click', (event) => openColumns(event.currentTarget));
  $('reset-view').addEventListener('click', reset);

  return {
    load,
    query,
    update,
    page,
    sort,
    pin,
    resize,
    fit,
    openFilter,
    view: () => copy(view),
  };
}
