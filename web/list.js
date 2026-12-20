// The list page. This module loads the list and the WebAssembly, creates the parts that draw and send,
// and starts the Rust client, which decides what the page shows.

import { api, confirmDialog, messageFor, queryId, regionalSettings, requireMe, seg, setupTopbar, showCrumbs, siteChrome } from './common.js';
import { connection } from './connection.js';
import { create as createPanel } from './item-panel.js';
import { createReadAgain } from './list-connection.js';
import { collectColumns, hydrateResolved, visibleRootFields } from './list-fields.js';
import { createBin, createHistory, createStructureWatcher, groupName, listErrorMessage } from './list-history.js';
import { formatValue } from './list-values.js';
import { listSource, packageRefetch } from './list-source.js';
import { create as createStrip } from './filter-strip.js';
import { create as createCards } from './flex-cards.js';
import { createStructureEditor } from './list-structure.js';
import { structureStatusText } from './structure-progress.js';
import { create as createPager } from './flex-pager.js';
import { create as createTable } from './flex-table.js';
import { create as createViewBar, shouldWarn } from './flex-views.js';
import { createPort } from './table-port.js';
import { loadTable, tabStorage } from './table-wasm.js';
import { showToast } from './toast.js';

const $ = (id) => document.getElementById(id);
const MISSING = 'This list does not exist, or you do not have access to it.';

// An identifier, as Rust reads it. Anything else in this browser's storage is not passed on.
const AN_ID = /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;

await boot();

async function boot() {
  $('reload-page').addEventListener('click', () => location.reload());
  const me = await requireMe();
  setupTopbar(me, $('error'));
  const listId = queryId(location.search);
  if (!listId) return fail(MISSING);
  const here = await showCrumbs($('crumbs'), listId, { linkLast: false });
  if (!here) return fail(MISSING);
  const answer = await api('GET', `/lists/${seg(listId)}`);
  if (!answer.ok) return fail(answer.status === 404 ? MISSING : listErrorMessage(answer));
  const listInfo = answer.data;
  // Only the items that need correcting, when the chip of the filter strip is pressed.
  let flaggedOnly = false;
  // Tells the strip how many items need correcting; set once the strip is there.
  let showFlagged = () => {};
  // After a change of the list's type, the server brings the stored items up to date in the background.
  // Columns that are being converted show how far they are.
  const structure = createStructureWatcher(async () => {
    const { ok, data } = await api('GET', `/lists/${seg(listId)}`);
    return { ok, pending: data?.structure_pending, migrations: data?.migrations, flagged: data?.flagged };
  }, (pending, details) => {
    const text = structureStatusText({ pending, migrations: details?.migrations }, regionalSettings().language);
    $('structure-status').textContent = text;
    $('structure-status').hidden = text === '';
    if (details && 'flagged' in details) showFlagged(details.flagged);
  });
  structure.apply(listInfo.structure_pending, listInfo);
  const chrome = await siteChrome(listInfo.site, { currentId: listId, footer: true });
  const columnAnswer = await api('GET', `/columns?site=${seg(listInfo.site)}`);
  if (!columnAnswer.ok) return fail(messageFor(columnAnswer.error));
  const columns = new Map(columnAnswer.data.map((column) => [column.id, column]));
  $('title').textContent = listInfo.name;
  $('type-name').textContent = listInfo.type.name;
  document.title = `${listInfo.name} — ShareCraft`;

  const settings = regionalSettings();
  const config = {
    resolved: hydrateResolved(listInfo.resolved, columns),
    can: listInfo.can,
    today: todayIn(settings.timeZone),
  };

  let wasm;
  try {
    wasm = await loadTable({
      importPackage: async () => {
        const module = await import('./pkg/table_client.js');
        await module.default();
        return module;
      },
      refetch: packageRefetch({ fetch: globalThis.fetch.bind(globalThis) }),
      reload: () => location.reload(),
      storage: tabStorage,
    });
  } catch (error) {
    return fail(error.message, { reload: true });
  }
  let client;
  try {
    client = new wasm.TableClient(JSON.stringify(config));
  } catch {
    // The reason is for developers: the list's description can't be read.
    return fail('This list could not be opened. Reload the page to try again.', { reload: true });
  }

  const format = {
    text: (column, value) => formatValue(column, value, settings.language, settings.timeZone),
    number: (count) => new Intl.NumberFormat(settings.language).format(count),
  };
  const source = listSource({
    listId,
    timeZone: settings.timeZone,
    api,
    fetch: globalThis.fetch.bind(globalThis),
    flagged: () => flaggedOnly,
  });

  // The parts send through the port, which draws them.
  const send = (event, sending) => port.send(event, sending);
  // A toast lies over the page, so nothing moves, and is read aloud once. Several in a row show as one.
  const say = (text) => showToast(text, { replace: true });
  // The items are in the table, or in its place on chips or cards.
  const focusItems = (target) => cards.focus(target) || table.focus(target);
  const ownFields = visibleRootFields(config.resolved).map(({ column }) => column);
  const everyColumn = collectColumns(config.resolved.root, new Map());
  const bar = createViewBar({
    root: $('views-root'),
    send,
    attempt: (event, judge) => port.attempt(event, judge),
    fields: ownFields,
    hooks: { say },
  });
  const strip = createStrip({
    root: $('filters-root'),
    send,
    columns: everyColumn,
    source,
    wasm,
    locale: settings.language,
    today: () => todayIn(settings.timeZone),
    hooks: { say, rows: () => focusItems('rows') },
    flagged: {
      active: () => flaggedOnly,
      set(on) {
        flaggedOnly = on;
        send({ event: 'refresh' });
      },
    },
  });
  showFlagged = strip.setFlagged;
  showFlagged(listInfo.flagged ?? 0);
  const pager = createPager({ root: $('pager-root'), send, format });
  const table = createTable({
    root: $('table-root'),
    problem: $('problem-root'),
    send,
    format,
    groups: config.resolved.root.groups,
    hooks: { filter: strip.open, history: (row) => panel.openHistory(row), rows: () => cards.focus('rows') },
  });
  const cards = createCards({
    root: $('cards-root'),
    send,
    format,
    columns: everyColumn,
    fields: ownFields,
    // Rust takes an item's title from the first text field, whether it is hidden or not.
    titleColumn: config.resolved.root.fields.find(({ column }) => column?.kind.kind === 'text')?.column.id,
    hooks: {
      filter: strip.open,
      history: (row) => panel.openHistory(row),
      edit: bar.edit,
      rows: () => table.focus('rows'),
    },
  });
  const asking = { request: api, listId: () => listId };
  const panel = createPanel({
    root: $('panel-root'),
    send,
    format,
    source,
    timeZone: settings.timeZone,
    typeName: listInfo.type.name,
    can: listInfo.can,
    history: (parts) => createHistory({
      ...asking,
      canEdit: () => listInfo.can.edit,
      nameOf: (id) => columns.get(id)?.name ?? groupName(config.resolved.root.groups, id),
      ...parts,
    }),
    bin: (parts) => createBin({ ...asking, can: () => listInfo.can, ...parts }),
    hooks: {
      say,
      focusRow: (row) => cards.focusRow(row) || table.focusRow(row),
      focusRows() {
        focusItems('rows');
        // There is nothing to take it.
        if (document.activeElement === document.body) bar.focus();
      },
    },
  });
  $('new-item').hidden = !listInfo.can.add;
  $('new-item').addEventListener('click', panel.newItem);
  $('open-bin').hidden = false;
  $('open-bin').addEventListener('click', panel.openBin);
  // Whoever manages the site changes the list's columns. The page is read again once that is saved: its
  // fields, views and items come from the new type.
  $('edit-columns').hidden = !listInfo.can.manage;
  if (listInfo.can.manage) {
    const editor = createStructureEditor({
      listId,
      listInfo,
      columns,
      siteName: chrome.site?.name ?? '',
      hooks: { say, saved: () => location.reload() },
    });
    $('edit-columns').addEventListener('click', () => editor.open($('edit-columns')));
  }
  const readAgain = createReadAgain({ link: connection(), refresh: () => send({ event: 'refresh' }) });
  const remembered = rememberedView(listId);
  let shown = null;
  const port = createPort({
    client,
    source: {
      async send(request, options) {
        const result = await source.send(request, options);
        if (request.request === 'save_row' && result.status >= 200 && result.status < 300) structure.refresh();
        return result;
      },
    },
    draw: (screen) => {
      shown = screen;
      bar.draw(screen);
      strip.draw(screen);
      pager.draw(screen);
      table.draw(screen);
      cards.draw(screen);
      panel.draw(screen);
      readAgain.draw(screen);
    },
    cell: table.cell,
    hooks: {
      // The other questions are about views.
      ask: async (question) => {
        if (question === 'discard') return panel.askDiscard();
        if (question === 'delete_row') return confirmDialog('Delete this item? It moves to the recycle bin.', 'Delete item');
        return bar.ask(question);
      },
      say,
      focus(target) {
        if (target === 'views') bar.focus();
        else if (target === 'panel' || target?.field) panel.focus(target);
        else focusItems(target);
      },
      highlight(row) {
        table.highlight(row);
        cards.highlight(row);
      },
      remember: remembered.set,
      broken: (text) => fail(text, { reload: true }),
    },
  });

  addEventListener('beforeunload', (event) => {
    if (!shouldWarn(shown, port.busy() || panel.unfinished())) return;
    event.preventDefault();
    event.returnValue = '';
  });
  // A page that is left is not always hidden first. Nothing is sent twice.
  addEventListener('pagehide', () => send({ event: 'leaving' }));
  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'hidden') send({ event: 'leaving' });
  });
  send({ event: 'started', remembered: remembered.get() });
}

// The view this browser showed last on a list. Without storage, the list's default view opens.
function rememberedView(listId) {
  const key = `sharecraft:list:${listId}:view`;
  return {
    get() {
      try {
        const id = localStorage.getItem(key);
        return AN_ID.test(id) ? id : null;
      } catch {
        return null;
      }
    },
    set(id) {
      try {
        if (id) localStorage.setItem(key, id);
        else localStorage.removeItem(key);
      } catch {
        // Only a convenience.
      }
    },
  };
}

function fail(text, { reload = false } = {}) {
  $('error').textContent = text;
  $('reload-page').hidden = !reload;
}

// Today's date in the viewer's time zone, written YYYY-MM-DD, as the client needs it.
function todayIn(timeZone) {
  return new Intl.DateTimeFormat('en-CA', { timeZone, year: 'numeric', month: '2-digit', day: '2-digit' }).format(new Date());
}
