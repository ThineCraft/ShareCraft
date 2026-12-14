// The panel at the right edge of the list page, in which items are made and edited. An item's history
// and the list's recycle bin open in it too. Rust decides which item is open and what it holds; this
// module draws what is around the form (field-form.js), and moves the focus in and out.
//
// Beside the table the panel is a region of the page, and the table stays usable. On a narrow screen it
// covers everything and is a dialog: the rest of the page can't be reached until it closes.

import { confirmDialog, h } from './common.js';
import { isEnter } from './dialog-fields.js';
import { isSave } from './field-controls.js';
import { create as createForm } from './field-form.js';
import { icon } from './table-icons.js';

/** The name in this browser's storage that says the panel is wide. */
const WIDE_KEY = 'sharecraft:panel-wide';

/** The width up to which the panel covers the page, as in style.css. */
const NARROW = '(max-width:700px)';

// What stays in reach while the panel covers the page: what lies over it, and what is read aloud.
const ABOVE = 'dialog, script, .toasts, .conn-banner, [aria-live]';

/** Asks whether unsaved changes may be lost. Resolves to the answer. */
const confirmDiscard = () => confirmDialog('Your changes have not been saved. Discard them?', 'Discard changes');

/**
 * Draws the panel in `root`, a child of `<body>`. `send(event, sending)` is the port's (table-port.js).
 * `format` writes values, `source` searches people and items, and `timeZone` is the viewer's. `typeName` is the name of
 * the list's content type and `can` holds the person's permissions. `history(parts)` and `bin(parts)`
 * make the two other views in the elements and with the functions given (list-history.js).
 *
 * `hooks.say(text)` shows a short message. `hooks.focusRow(row)` puts the focus on an item's row and
 * returns whether it could, and `hooks.focusRows()` puts it on the items as a whole. `storage` and
 * `narrow` are for tests.
 *
 * Returns `{ draw(screen), newItem(), openHistory(row), openBin(), focus(target), askDiscard(), unfinished() }`.
 * `focus` takes the target of a focus effect, and `askDiscard` answers Rust's question `discard`.
 * `unfinished` says whether a box holds text that Rust doesn't have yet, such as a date typed in part.
 */
export function create({
  root, send, format, source, timeZone, typeName, can, history, bin, hooks,
  storage = null, narrow = globalThis.matchMedia(NARROW),
}) {
  // Where the browser blocks storage, reading the property itself throws. This is called within a try.
  const stored = () => storage ?? globalThis.localStorage;

  // The parts.

  const button = (text, kind, run) => {
    const made = h('button', { type: 'button', class: kind }, text);
    made.addEventListener('click', run);
    return made;
  };
  const iconButton = (name, label, run) => {
    const made = h('button', { type: 'button', class: 'panel-icon', 'aria-label': label, title: label }, icon(name));
    made.addEventListener('click', run);
    return made;
  };

  const heading = h('h2', { tabindex: '-1' });
  const title = h('p', { class: 'panel-title' });
  const widen = iconButton('widen', '', () => setWide(!root.classList.contains('wide')));
  widen.classList.add('panel-widen');
  const save = button('Save', '', saveNow);
  const cancel = button('Cancel', 'plain', close);
  const toHistory = button('History', 'plain', showHistory);
  const remove = button('Delete', 'danger', () => act({ event: 'delete_panel_row' }));
  const message = h('p', { class: 'msg panel-message', role: 'alert' });
  const conflictText = h('span', { role: 'alert' });
  const conflict = h('div', { class: 'note conflict-note', hidden: true }, conflictText,
    button('Reload', 'plain small', () => act({ event: 'reload_panel' })));
  const loading = h('p', { class: 'meta', role: 'status' });
  const retry = button('Try again', 'plain', () => act({ event: 'reload_panel' }));
  const formRoot = h('div', { class: 'panel-form' });

  const versions = {
    list: h('ol', { class: 'list history-list' }),
    error: h('p', { class: 'msg', role: 'alert' }),
    more: button('More history', 'plain', () => {}),
  };
  const deleted = {
    list: h('ul', { class: 'list list-bin' }),
    error: h('p', { class: 'msg', role: 'alert' }),
    empty: h('p', { class: 'meta', hidden: true }, 'The recycle bin is empty.'),
    more: button('Show more', 'plain', () => {}),
  };

  // What each view shows: its buttons at the top, and its content that scrolls under them.
  const views = {
    form: [
      h('div', { class: 'panel-actions' }, save, cancel, toHistory, h('span', { class: 'spacer' }), remove),
      h('div', {}, message, conflict),
      h('div', { class: 'panel-body' }, loading, retry, formRoot),
    ],
    history: [
      h('div', { class: 'panel-actions' }, button('Back to item', 'plain', backToItem)),
      h('div', { class: 'panel-body' }, versions.error, versions.list, versions.more),
    ],
    bin: [
      h('div', { class: 'panel-actions' }, button('Close', 'plain', close)),
      h('div', { class: 'panel-body' }, deleted.error, deleted.list, deleted.empty, deleted.more),
    ],
  };
  const all = Object.values(views);
  root.classList.add('item-panel');
  root.hidden = true;
  root.replaceChildren(
    h('div', { class: 'panel-top' }, h('div', { class: 'panel-names' }, heading, title), widen, iconButton('close', 'Close the panel', close)),
    ...all.flatMap((parts) => parts.slice(0, -1)),
    ...all.map((parts) => parts.at(-1)),
  );

  // How often the person changed something in a form.
  let edits = 0;
  const form = createForm({
    root: formRoot,
    send(event) {
      edits += 1;
      send(event);
    },
    format,
    source,
    timeZone,
  });

  // The state.

  // The panel as Rust last gave it, or `null`.
  let panel = null;
  // 'form', 'history', 'bin', or `null` when nothing is shown.
  let view = null;
  // What the person asked for that has to wait for Rust: `{ view: 'form' }` for a new item,
  // `{ view: 'history', row }`, or `{ view: 'bin' }`.
  let wanted = null;
  // The same, for the moment after a save in which Rust may still ask about it.
  let waited = null;
  // The button or cell the person came from.
  let opener = null;
  // The version of the item whose history is shown.
  let versionShown = null;
  // Whether the person has already agreed to lose the changes in the form, when Rust asks now.
  let agreed = false;

  // Anything else the person does takes back what they asked for before.
  function act(event, sending) {
    wanted = null;
    send(event, sending);
  }

  // Sends what the person asked for. Rust may have to ask about changes first, or wait for a save. If
  // neither is so and it did not happen, it never will.
  function want(what, event) {
    wanted = what;
    send(event);
    const underway = panel && (panel.dirty || panel.saving || panel.row === what.row);
    if (wanted === what && !underway) wanted = null;
  }

  const atForm = () => !panel?.read_only && Boolean(panel?.form);

  function saveNow() {
    if (!atForm() || panel.saving) return;
    form.commit();
    act({ event: 'save_panel' });
  }

  function close() {
    if (view === 'bin') {
      show(null);
      return;
    }
    form.commit();
    act({ event: 'close_panel' });
  }

  // Showing a view.

  const focusInside = () => root.contains(document.activeElement);

  function show(next) {
    const had = view;
    if (next && !had) comeFrom(document.activeElement);
    // The focus leaves the page for a moment when its element goes, so this is asked first.
    const inside = focusInside() || document.activeElement === document.body;
    view = next;
    root.hidden = !next;
    drawFrame();
    if (next) heading.focus();
    else if (had && inside) goBack();
  }

  // Remembers where the focus goes when the panel closes.
  function comeFrom(element) {
    if (!root.contains(element)) opener = element.matches('button, td') ? element : null;
  }

  function goBack() {
    if (opener?.isConnected) opener.focus();
    if (!opener || document.activeElement !== opener) {
      if (!lastRow || !hooks.focusRow(lastRow)) hooks.focusRows();
    }
    opener = null;
  }

  function drawFrame() {
    for (const [name, parts] of Object.entries(views)) for (const part of parts) part.hidden = name !== view;
    if (!view) {
      cover(false);
      return;
    }
    const named = panel?.title || (panel ? panel.heading : '');
    const texts = {
      form: [typeName, named, `${panel?.heading}: ${[typeName, panel?.title].filter(Boolean).join(', ')}`],
      history: ['History', named, `History: ${named}`],
      bin: ['Recycle bin', '', 'Recycle bin'],
    }[view];
    [heading.textContent, title.textContent] = texts;
    root.setAttribute('aria-label', texts[2]);
    cover(narrow.matches);
    if (view === 'form') drawItem();
  }

  function setText(element, text) {
    // Writing the same text again would have it read aloud again.
    if (element.textContent !== text) element.textContent = text;
  }

  // Everything around the form.
  function drawItem() {
    const failed = !panel.form && panel.message !== null;
    save.hidden = panel.read_only || failed;
    save.setAttribute('aria-disabled', String(!panel.form || panel.saving));
    setText(save, panel.saving ? 'Saving…' : 'Save');
    setText(cancel, panel.read_only ? 'Close' : 'Cancel');
    toHistory.hidden = !panel.form || panel.row === null;
    remove.hidden = !panel.form || panel.row === null || !can.delete;
    setText(message, panel.message ?? '');
    setText(conflictText, panel.conflict ?? '');
    conflict.hidden = !panel.conflict;
    setText(loading, panel.form || failed ? '' : 'Loading…');
    retry.hidden = !failed;
  }

  // On a narrow screen nothing under the panel can be reached. Only what this made inert is freed.
  let covered = [];
  function cover(on) {
    root.setAttribute('role', on ? 'dialog' : 'region');
    if (on) root.setAttribute('aria-modal', 'true');
    else root.removeAttribute('aria-modal');
    document.body.classList.toggle('list-panel-open', on);
    if (on === covered.length > 0) return;
    covered = on ? [...document.body.children].filter((each) => each !== root && !each.inert && !each.matches(ABOVE)) : covered;
    for (const each of covered) each.inert = on;
    if (!on) covered = [];
  }

  // The width.

  function setWide(wide) {
    root.classList.toggle('wide', wide);
    const label = wide ? 'Narrow the panel' : 'Widen the panel';
    widen.setAttribute('aria-label', label);
    widen.title = label;
    widen.replaceChildren(icon(wide ? 'narrow' : 'widen'));
    try {
      if (wide) stored().setItem(WIDE_KEY, '1');
      else stored().removeItem(WIDE_KEY);
    } catch {
      // Only a convenience.
    }
  }
  function wasWide() {
    try {
      return stored().getItem(WIDE_KEY) !== null;
    } catch {
      return false;
    }
  }
  setWide(wasWide());
  narrow.addEventListener('change', () => {
    if (view) cover(narrow.matches);
    if (view && narrow.matches && !focusInside()) heading.focus();
  });

  // History and the recycle bin.

  const itemHistory = history({
    ...versions,
    current: () => ({ id: panel?.row ?? null, version: panel?.form?.version ?? null }),
    // While the answer is on its way the person can go on, so it is kept what the agreement was about.
    async mayRestore() {
      const asked = panel.dirty;
      const agreement = { row: panel.row, asked, edits };
      return (!asked || (await confirmDiscard())) && agreement;
    },
    restored: (_, agreement) => readAgain(agreement),
    conflict(data, agreement) {
      const by = data?.item?.modified?.by?.name ?? 'Someone';
      readAgain(agreement);
      hooks.say(`${by} saved the item meanwhile. No version was restored.`);
    },
    say: hooks.say,
  });
  const recycleBin = bin({
    ...deleted,
    async changed() {
      send({ event: 'refresh' }, { late: true });
    },
    focusPanel: () => heading.focus(),
    say: hooks.say,
  });

  function showHistory() {
    wanted = null;
    versionShown = panel.form.version;
    versions.more.hidden = true;
    show('history');
    itemHistory.open();
  }

  function backToItem() {
    wanted = null;
    show('form');
    toHistory.focus();
  }

  // The item `row` is another one on the server now. If it is still open here it is read again. Rust asks
  // before it drops changes, unless the person was asked for this restore and has changed nothing since.
  // They may be typing in a cell of the table by now, which goes on.
  function readAgain({ row, asked, edits: before }) {
    if (panel?.row === row) {
      if (view === 'history') show('form');
      form.commit();
      agreed = asked && edits === before;
      act({ event: 'reload_panel' }, { late: true });
      agreed = false;
    }
    send({ event: 'refresh' }, { late: true });
  }

  function showBin() {
    wanted = null;
    deleted.more.hidden = true;
    show('bin');
    recycleBin.open();
  }

  // Keys, anywhere on the page while the panel is open.

  const dialogOpen = () => Boolean(document.body.querySelector('dialog[open]'));

  root.addEventListener('keydown', (event) => {
    const { target } = event;
    if (view !== 'form' || event.key !== 'Enter' || event.defaultPrevented || event.isComposing) return;
    if (target.tagName !== 'INPUT' || target.getAttribute('type') === 'checkbox') return;
    event.preventDefault();
    if (isEnter(event)) saveNow();
  });

  // An Enter that closed the panel, or opened something over it, may still be held down, and would press
  // what has the focus then. Where it was pressed it goes on, as for new lines in the large text box.
  let enterFrom = null;
  document.addEventListener('keydown', (event) => {
    if (event.key !== 'Enter') return;
    if (!event.repeat) enterFrom = view === null ? null : event.target;
    else if (enterFrom && event.target !== enterFrom && !root.contains(event.target)) {
      event.preventDefault();
      event.stopPropagation();
    }
  }, true);
  document.addEventListener('keyup', (event) => {
    if (event.key === 'Enter') enterFrom = null;
  }, true);

  document.addEventListener('keydown', (event) => {
    if (!view) return;
    if (isSave(event)) {
      event.preventDefault();
      if (view === 'form' && !event.repeat && !dialogOpen()) saveNow();
    } else if (event.key === 'Escape' && !event.defaultPrevented && !event.isComposing && !dialogOpen()) {
      // What is open on the panel, such as a menu or a list of matches, has taken its own Escape.
      event.preventDefault();
      if (view === 'history') backToItem();
      else close();
    }
  });

  // Drawing.

  // The last stored item that was open, whose row takes the focus when the panel closes.
  let lastRow = null;

  // Whether `next` is another item than the one that was open. A new item that has been stored stays
  // the same item. A new item in place of another new item can only be told by its having been asked for.
  function isAnother(next) {
    if (!panel || (wanted?.view === 'form' && next.row === null && next.form && !next.dirty)) return true;
    return panel.row !== next.row && !(panel.row === null && next.form);
  }

  function draw(screen) {
    const next = screen.panel ?? null;
    if (!next) {
      const closed = panel !== null;
      panel = null;
      if (!closed) return;
      if (wanted?.view === 'bin') comeFrom(document.activeElement);
      form.clear();
      if (wanted?.view === 'bin') showBin();
      else show(null);
      return;
    }
    const another = isAnother(next);
    const { activeElement } = document;
    const inside = focusInside();
    const before = panel;
    panel = next;
    if (next.row !== null || another) lastRow = next.row;
    if (another) {
      form.clear();
      // The versions of the last item would stand under the name of this one until its own are here.
      itemHistory.clear();
      comeFrom(activeElement);
      // The history that was asked for shows its name while the item is on its way.
      const asHistory = wanted?.view === 'history' && wanted.row === next.row;
      if (!asHistory) wanted = null;
      show(asHistory ? 'history' : 'form');
    } else {
      // A save is over and the item still open, so Rust has dropped what waited for the save. Or it asks,
      // right after this drawing, about what was typed since.
      if (before.saving && !next.saving && wanted?.row !== next.row) {
        waited = wanted;
        wanted = null;
        queueMicrotask(() => {
          waited = null;
        });
      }
      drawFrame();
    }
    form.draw(next);

    if (view === 'history') followHistory();
    else if (next.form && !before?.form || another) {
      // The first field, unless the person went on to something else while the item was on its way.
      if (document.activeElement === heading || document.activeElement === document.body) form.focusFirst();
    }
    if (inside && (!focusInside() || document.activeElement.closest('[hidden]'))) heading.focus();
  }

  // The history is read once its item is here, and again when that has been saved.
  function followHistory() {
    if (!panel.form) {
      if (panel.message !== null) {
        wanted = null;
        show('form');
      }
      return;
    }
    if (wanted?.view === 'history') showHistory();
    else if (panel.form.version !== versionShown) {
      versionShown = panel.form.version;
      itemHistory.reload();
    }
  }

  return {
    draw,
    newItem() {
      want({ view: 'form' }, { event: 'new_row' });
    },
    openHistory(row) {
      if (panel?.row !== row) {
        want({ view: 'history', row }, { event: 'open_row', row });
      } else if (panel.form) {
        showHistory();
      } else {
        // Its item is on its way, or could not be read. The history follows once it is here.
        if (panel.message !== null) act({ event: 'reload_panel' });
        wanted = { view: 'history', row };
        show('history');
      }
    },
    openBin() {
      if (!panel) {
        showBin();
        return;
      }
      form.commit();
      want({ view: 'bin' }, { event: 'close_panel' });
    },
    focus(target) {
      if (!view) return;
      if (!target?.field) {
        heading.focus();
        return;
      }
      if (view !== 'form') show('form');
      form.focus(target.field);
    },
    async askDiscard() {
      if (agreed) return true;
      wanted ??= waited;
      const yes = await confirmDiscard();
      if (!yes) wanted = null;
      return yes;
    },
    unfinished: form.unfinished,
  };
}
