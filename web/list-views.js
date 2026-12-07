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

/** Builds one query while retaining the loaded saved view as the comparison baseline. */
export function queryBody(state, offset, timeZone) {
  return toQuery(state.view, offset, timeZone, state.saved);
}

/** Mirrors the server's item-level multi-value sorting restriction. */
export function columnCanSort(column) {
  const kind = column?.kind?.kind ?? column?.kind;
  return !((kind === 'choice' || kind === 'person') && column?.kind?.multiple);
}

const itemRecord = (row) => (row?.item && typeof row.item === 'object' ? row.item : row);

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

  function showError(result) {
    showMessage($('error'), messageFor(result.error));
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
      ...(selectedKind ? [actionButton(`Delete ${view.name}`, deleteSelected, 'danger')] : []),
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
    $('view-filters').replaceChildren(...filterChips(view, resolved, locale).map((chip) => {
      const remove = h('button', {
        type: 'button',
        class: 'ghost small',
        'aria-label': `Remove ${chip.text} filter`,
      }, 'Remove');
      remove.addEventListener('click', () => update(setFilter(view, chip.columnId, null)));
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
    const result = await api('POST', `/lists/${seg(listId)}/query`, queryBody({ view, saved }, offset, timeZone));
    if (!result.ok) {
      showError(result);
      return false;
    }
    total = Number(result.data?.total) || 0;
    const items = Array.isArray(result.data?.items) ? result.data.items : [];
    if (items.length === 0 && total > 0 && offset >= total) {
      offset = Math.floor((total - 1) / view.page_size) * view.page_size;
      return query({ focus });
    }
    if (total === 0) offset = 0;
    const reconciled = await reconcilePins(result.data);
    lastResult = { ...reconciled, total, offset, view: copy(view), focus };
    drawBar(Math.max(localDropped, Number(result.data?.dropped) || 0));
    onResults(lastResult);
    return true;
  }

  async function reconcilePins(data) {
    const wanted = new Set(view.pinned);
    const rows = [...(data?.pinned ?? []), ...(data?.items ?? [])];
    const known = new Map(rows.map((row) => [itemRecord(row)?.id, row]));
    const missing = view.pinned.filter((id) => !known.has(id));
    await Promise.all(missing.map(async (id) => {
      const result = await api('GET', `/lists/${seg(listId)}/items/${seg(id)}`);
      if (result.ok && result.data?.item) known.set(id, result.data.item);
    }));
    return {
      items: rows.filter((row) => !wanted.has(itemRecord(row)?.id)),
      pinned: view.pinned.flatMap((id) => known.has(id) ? [known.get(id)] : []),
      dropped: Number(data?.dropped) || 0,
    };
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
    if (!lastResult) return;
    reconcilePins(lastResult).then((reconciled) => {
      lastResult = { ...lastResult, ...reconciled, view: copy(view) };
      onResults(lastResult);
    });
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
    if (!result.ok) return showError(result);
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
    if (!result.ok) return showError(result);
    views.views_version = result.data.views_version;
    const at = views.shared.findIndex((entry) => entry.id === id);
    if (at === -1) views.shared.push(result.data.view);
    else views.shared[at] = result.data.view;
    if (makeDefault) {
      const changedDefault = await api('PUT', `/lists/${seg(listId)}/default-view`, {
        view: id,
        views_version: views.views_version,
      });
      if (!changedDefault.ok) return showError(changedDefault);
      views.views_version = changedDefault.data.views_version;
      views.default_view = id;
    }
    loadEntry({ kind: 'shared', view: result.data.view, version: null });
    rememberView(view.id);
    drawBar();
    await query();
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
    if (!result.ok) return showError(result);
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
        const check = h('input', { type: 'checkbox', checked: shown, 'aria-label': `Show ${field.column.name}` });
        check.addEventListener('change', () => {
          draft = toggleColumn(draft, columnId);
          draw();
          body.querySelectorAll('input[type=checkbox]')[availableFields.indexOf(field)]?.focus();
        });
        const up = h('button', { type: 'button', class: 'plain small', disabled: !shown || at === 0, 'aria-label': `Move ${field.column.name} up` }, 'Up');
        const down = h('button', { type: 'button', class: 'plain small', disabled: !shown || at === draft.columns.length - 1, 'aria-label': `Move ${field.column.name} down` }, 'Down');
        up.addEventListener('click', () => { draft = moveColumn(draft, columnId, -1); draw(); });
        down.addEventListener('click', () => { draft = moveColumn(draft, columnId, 1); draw(); });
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
        const fitButton = h('button', { type: 'button', class: 'plain small', disabled: !shown, 'aria-label': `Fit ${field.column.name} width` }, 'Fit');
        fitButton.addEventListener('click', () => {
          draft = setWidth(draft, columnId, fitWidth(columnId));
          draw();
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
    clear.addEventListener('click', () => { dialog.close(); update(setFilter(view, columnId, null)); });
    cancel.addEventListener('click', () => dialog.close());
    apply.addEventListener('click', () => { dialog.close(); update(setFilter(view, columnId, editor.read())); });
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
      const selected = [...ids].map((id) => byId.get(id) ?? { id, name: pickerLabels.get(id) ?? id });
      const rest = matches.filter((entry) => !ids.has(entry.id));
      list.replaceChildren(...[...selected, ...rest].map((entry) => {
        const check = h('input', { type: 'checkbox', checked: ids.has(entry.id), 'aria-label': `${ids.has(entry.id) ? 'Remove' : 'Add'} ${labelOf(entry)}` });
        check.addEventListener('change', () => {
          if (check.checked && ids.size < 200) ids.add(entry.id);
          else ids.delete(entry.id);
          draw();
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
    page,
    sort,
    pin,
    resize,
    fit,
    openFilter,
    view: () => copy(view),
  };
}
