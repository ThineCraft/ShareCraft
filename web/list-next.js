// The list page on the Rust table client. Reachable only by its address until it replaces list.html.
// This module loads the list and the WebAssembly, creates the parts that draw and send, and starts
// the client. The parts that come later (the view bar, chips, lanes, the item panel) hook in here.

import { api, confirmDialog, messageFor, queryId, regionalSettings, requireMe, seg, setupTopbar, showCrumbs, siteChrome } from './common.js';
import { hydrateResolved } from './list-page-model.js';
import { dateTimeInput, formatValue } from './list-values.js';
import { listSource, packageRefetch } from './list-source.js';
import { create as createTable } from './flex-table.js';
import { createPort } from './table-port.js';
import { loadTable } from './table-wasm.js';

const $ = (id) => document.getElementById(id);
const MISSING = 'This list does not exist, or you do not have access to it.';

// The questions Rust asks, and the words for each. A question not listed here is not asked.
const QUESTIONS = {
  discard: { text: 'Your changes have not been saved. Discard them?', label: 'Discard changes' },
  delete_row: { text: 'Delete this item? It moves to the recycle bin.', label: 'Delete item' },
};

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
  if (!answer.ok) return fail(answer.status === 404 ? MISSING : messageFor(answer.error));
  const listInfo = answer.data;
  await siteChrome(listInfo.site, { currentId: listId, footer: true });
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
      storage: sessionStorage,
    });
  } catch (error) {
    return fail(error.message, { reload: true });
  }
  const client = new wasm.TableClient(JSON.stringify(config));

  const format = {
    text: (column, value) => formatValue(column, value, settings.language, settings.timeZone),
    editText: (column, value) => {
      if (value === null || value === undefined) return '';
      return column.kind.kind === 'date' && column.kind.time
        ? dateTimeInput(value, settings.timeZone)
        : String(value);
    },
    number: (count) => new Intl.NumberFormat(settings.language).format(count),
  };
  const source = listSource({ listId, timeZone: settings.timeZone, api, fetch: globalThis.fetch.bind(globalThis) });

  let drawing = null;
  const port = createPort({
    client,
    source,
    draw: (screen) => drawing.draw(screen),
    unfinished: () => drawing.unfinished(),
    hooks: {
      ask: async (question) => {
        const asked = QUESTIONS[question];
        return asked ? confirmDialog(asked.text, asked.label) : false;
      },
      say: (text) => {
        $('status').textContent = text;
      },
      focus: (target) => drawing.focus(target),
      highlight: (row) => drawing.highlight(row),
    },
  });
  drawing = createTable({ root: $('table-root'), send: port.send, format });

  addEventListener('beforeunload', (event) => {
    if (!port.busy()) return;
    event.preventDefault();
    event.returnValue = '';
  });
  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'hidden') port.send({ event: 'leaving' });
  });
  port.send({ event: 'started', remembered: null });
}

function fail(text, { reload = false } = {}) {
  $('error').textContent = text;
  $('reload-page').hidden = !reload;
}

// Today's date in the viewer's time zone, written YYYY-MM-DD, as the client needs it.
function todayIn(timeZone) {
  return new Intl.DateTimeFormat('en-CA', { timeZone, year: 'numeric', month: '2-digit', day: '2-digit' }).format(new Date());
}
