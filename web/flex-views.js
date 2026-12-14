// The view bar: the button with the open view's name and the menu of views, the view editor, the
// buttons for the view's mode, how far the saves are, and the notes above the items: when a shared view or
// the list's fields changed, and when its filters, sort or chips no longer fit. Rust says which
// commands the person has; the bar offers those and no others.

import { confirmDialog, h } from './common.js';
import { keyed } from './keyed.js';
import { menuItems, setupMenu } from './menu.js';
import { followView } from './same-view.js';
import { icon } from './table-icons.js';
import { speaks } from './table-port.js';
import { askViewName, editView } from './view-dialogs.js';

// How long the saves must rest before "Saved" is read aloud, so that it isn't after every change.
const QUIET_MS = 1200;
const SAVE_TEXT = { saved: 'Saved', waiting: 'Saving…', saving: 'Saving…', failed: 'Not saved' };
const NOT_LOADED = 'The views could not be loaded.';
const NOT_DONE = 'That could not be done. Check the view and try again.';
const NOT_SAVED = 'This view could not be saved. Try again.';
const OTHERS_SAVED = 'Your other changes were saved.';
const ANOTHER_VIEW = 'Another view is open now, so nothing was changed. Cancel, and open the view again.';
const COLUMNS_CHANGED = 'The columns of this view were changed while this was open. Save again to replace them with these.';
const MODES = { table: 'Table', chips: 'Chips', kanban: 'Kanban' };
const NOTES = {
  shared_changed: 'The shared view has changed. If you use the new one, your own changes to this view are removed.',
  fields_changed: 'This list’s fields have changed. If you use the new one, your own changes to this view are removed.',
};

/**
 * Whether the browser must warn before the page is left. `screen` is the last one drawn, `null` before
 * the first. `busy` says that the page itself knows of something that would be lost.
 */
export function shouldWarn(screen, busy = false) {
  return busy || Boolean(screen && (screen.panel?.dirty || screen.views.save === 'failed' || screen.views.cannot_finish));
}

/**
 * Draws the bar in `root`. `attempt` is the port's (table-port.js). `fields` are the item's own visible
 * fields as `{ id, name, kind }`, in the list's order. `hooks.say(text)` tells the person something.
 *
 * Returns `{ draw(screen), ask(question), edit(opener), focus() }`. `ask` puts Rust's question about the
 * open view to the person and resolves to whether they agreed; `edit` opens the view editor at the
 * settings of the view's mode, for the button `opener`; `focus` moves the focus to the bar.
 */
export function create({
  root,
  send,
  attempt,
  fields,
  hooks,
  setTimer = globalThis.setTimeout,
  clearTimer = globalThis.clearTimeout,
}) {
  let views = null;
  // The settings the chips are drawn with, which are Rust's own when the view names none.
  let drawnChips = null;
  const follow = followView();
  // Changes when another view is open.
  let opened = 0;

  // The bar.

  const title = h('span', { class: 'view-title' });
  const picker = h('button', { type: 'button', class: 'plain view-picker', id: 'view-picker', disabled: true }, title, icon('open'));
  const edit = h('button', { type: 'button', class: 'plain', disabled: true }, 'Edit view');
  const modes = h('div', { class: 'mode-switch', role: 'group', 'aria-label': 'View mode' },
    ...Object.entries(MODES).map(([mode, text]) => h('button', { type: 'button', class: 'plain', 'data-mode': mode, disabled: true }, text)));
  const group = (label) => h('ul', { class: 'menu-group', role: 'group', 'aria-label': label });
  const shared = group('Shared views');
  const own = group('My views');
  const actions = group('This view');
  const ownPart = h('li', { role: 'none' }, h('div', { class: 'menu-label', 'aria-hidden': 'true' }, 'My views'), own);
  const menu = h('ul', { class: 'menu view-menu', id: 'view-menu', 'aria-label': 'Views' },
    h('li', { role: 'none' }, h('div', { class: 'menu-label', 'aria-hidden': 'true' }, 'Shared views'), shared),
    ownPart,
    h('li', { class: 'menu-separator', role: 'separator' }),
    h('li', { role: 'none' }, actions));
  const saveText = h('span', { class: 'view-save-text' });
  const retry = h('button', { type: 'button', class: 'plain small unseen' }, 'Retry');
  const save = h('div', { class: 'view-save', role: 'group', 'aria-label': 'Saving', tabindex: '-1' }, saveText, retry);
  const live = h('p', { class: 'visually-hidden view-live', role: 'status' });
  const note = h('div', { class: 'view-note', role: 'status' });
  const lost = h('div', { class: 'view-lost', role: 'status' });
  root.replaceChildren(
    h('div', { class: 'view-bar' }, h('div', { class: 'menu-wrap' }, picker, menu), edit, modes, save, live),
    note,
    lost,
  );
  const menuControl = setupMenu(picker, menu);

  edit.addEventListener('click', () => openEditor(edit));
  modes.addEventListener('click', (event) => {
    const mode = event.target.closest('button')?.dataset.mode;
    if (mode && mode !== views.current.mode) send({ event: 'set_mode', mode });
  });
  retry.addEventListener('click', () => send({ event: 'retry_save' }));

  // The menu.

  const ACTIONS = {
    new_view: { text: () => 'New view…', run: nameNewView },
    reset_view: {
      text: () => (views.menu.shared.some(({ id, open }) => open && id === null) ? 'Reset All items' : 'Reset to the shared view'),
      run: () => send({ event: 'reset_view' }),
    },
    publish: { text: () => 'Update for everyone…', run: namePublished },
    save_as_shared: { text: () => 'Save as a shared view…', run: nameShared },
    make_default: { text: () => 'Make default', run: () => send({ event: 'make_default' }) },
    delete_view: { text: () => 'Delete view…', run: () => send({ event: 'delete_view' }), danger: true },
  };

  const menuEntry = (role, className = null) => h('li', { role: 'none' }, h('button', { type: 'button', role, class: className, tabindex: '-1' }));

  // What each entry shows. One that stays the same keeps its parts, as a click is lost when what was
  // pressed is replaced before it is let go.
  const drawnAs = new WeakMap();

  function drawViews(list, entries) {
    keyed(list, entries.map((view) => ({ key: view.id ?? 'all-items', view })), () => menuEntry('menuitemradio'), (li, { view }) => {
      const button = li.firstElementChild;
      button.setAttribute('aria-checked', String(view.open));
      const looks = JSON.stringify([view.name, view.changed, view.default]);
      if (drawnAs.get(li) === looks) return;
      drawnAs.set(li, looks);
      button.replaceChildren(
        h('span', { class: 'radio-dot', 'aria-hidden': 'true' }),
        h('span', { class: 'view-title' }, view.name),
        ...(view.changed ? [h('span', { 'aria-hidden': 'true' }, ' *'), h('span', { class: 'visually-hidden' }, ', changed')] : []),
        ...(view.default ? [h('span', { class: 'meta' }, ' (default)')] : []),
      );
    });
  }

  function drawMenu() {
    const inside = menu.contains(document.activeElement);
    drawViews(shared, views.menu.shared);
    drawViews(own, views.menu.own);
    ownPart.hidden = views.menu.own.length === 0;
    const offered = views.commands.filter((command) => ACTIONS[command]);
    keyed(
      actions,
      offered.map((key) => ({ key })),
      ({ key }) => menuEntry('menuitem', ACTIONS[key].danger ? 'danger' : null),
      (li, { key }) => {
        const text = ACTIONS[key].text();
        if (li.textContent !== text) li.firstElementChild.textContent = text;
      },
    );
    // The entry with the focus is gone.
    if (inside && !menu.contains(document.activeElement)) menuItems(menu)[0]?.focus();
  }

  for (const list of [shared, own]) {
    list.addEventListener('click', (event) => {
      const key = event.target.closest('li')?.dataset.key;
      const chosen = views.menu[list === shared ? 'shared' : 'own'].find(({ id }) => (id ?? 'all-items') === key);
      if (!chosen) return;
      menuControl.close(true);
      if (!chosen.open) send({ event: 'open_view', id: chosen.id });
    });
  }
  actions.addEventListener('click', (event) => ACTIONS[event.target.closest('li')?.dataset.key]?.run());

  // The save state.

  let quiet = null;
  let unsaved = false;

  function announce(text) {
    if (live.textContent !== text) live.textContent = text;
  }

  function drawSave() {
    const failed = views.state === 'failed' || views.save === 'failed';
    const loading = views.state === 'loading';
    saveText.textContent = views.state === 'failed' ? NOT_LOADED : loading ? '' : SAVE_TEXT[views.save];
    if (!failed && document.activeElement === retry) save.focus();
    retry.classList.toggle('unseen', !failed);

    const saved = !failed && !loading && views.save === 'saved';
    if (!saved && quiet !== null) {
      clearTimer(quiet);
      quiet = null;
    }
    if (failed) announce(saveText.textContent);
    else if (!saved) announce('');
    else if (unsaved) {
      quiet = setTimer(() => {
        quiet = null;
        announce(SAVE_TEXT.saved);
      }, QUIET_MS);
    }
    unsaved = !saved && !loading;
  }

  // The note.

  let noted = null;

  function drawNote() {
    if (views.note === noted) return;
    noted = views.note;
    const focused = note.contains(document.activeElement);
    if (noted) {
      const choice = (text, event) => {
        const button = h('button', { type: 'button', class: 'plain small' }, text);
        button.addEventListener('click', () => send({ event }));
        return button;
      };
      note.replaceChildren(h('div', { class: 'note' },
        h('span', {}, NOTES[noted]),
        h('span', { class: 'row' }, choice('Use the new one', 'reset_view'), choice('Keep mine', 'keep_mine'))));
    } else {
      note.replaceChildren();
    }
    if (focused) picker.focus();
  }

  // Rust counts the filters, sort keys and chip settings that no longer fit the list. A lost lane field
  // is not counted: the view shows as a table then.
  function drawLost() {
    const { dropped } = views;
    const text = dropped === 1
      ? '1 filter or other setting of this view no longer applies.'
      : `${dropped} filters or other settings of this view no longer apply.`;
    if (lost.textContent === (dropped ? text : '')) return;
    lost.replaceChildren(...(dropped ? [h('p', { class: 'note' }, text)] : []));
  }

  // What the dialogs ask of Rust.

  // Sends `event` if the dialog's view is still the open one. `judge` is as the port describes it, and
  // `silent` is the reason when it was refused without one.
  async function act(openedFor, event, judge, silent = NOT_DONE) {
    if (opened !== openedFor) return { ok: false, reason: ANOTHER_VIEW, question: null };
    const { ok, reason, question } = await attempt(event, judge);
    return { ok, reason: ok || question ? null : reason ?? silent, question };
  }

  // Judges an event that has a view stored under a name: refused at once, or else by the server. A new
  // view the server never answered about is open, and its failed save has a Retry.
  function storesView() {
    let sent = null;
    return (event, { effects }, isOwn) => {
      if (isOwn) {
        sent = effects.find(({ effect, request }) => effect === 'send' && request.view);
        return sent && !effects.some(speaks) ? undefined : false;
      }
      if (event.event !== 'answered' || event.number !== sent.number) return undefined;
      return (event.status >= 200 && event.status < 300) || views.current.id === sent.request.view.id;
    };
  }

  // Judges the editor's changes. They count at once, with two exceptions that wait for the server. It
  // refuses a name that is taken: the name then goes back, and the other changes are saved after it.
  // `othersSaved()` says whether they were. And after a failed save Rust sends nothing by itself, so
  // the changes try again.
  function changesView(nameBefore) {
    let id;
    // The request that is out for this view, and whether it reads the views again. `timed` while one
    // follows when the save timer ends, `retrying` until a failed save was tried again.
    let sent = null;
    let reading = false;
    let timed = false;
    let retrying = false;
    let refused = false;
    let othersSaved = false;

    function judge(event, { effects }, isOwn) {
      const told = effects.some(speaks);
      if (isOwn) {
        if (told) return false;
        id = views.current.id;
        timed = effects.some(({ effect }) => effect === 'start_save_timer');
        // With the timer running, the failed save is another view's.
        retrying = views.save === 'failed' && !timed;
        if (retrying) send({ event: 'retry_save' });
        else if (views.current.name === nameBefore) return true;
        return undefined;
      }
      const answered = event.event === 'answered';
      const retried = retrying && event.event === 'retry_save';
      // A view that was never stored gets a new identifier with every try.
      if (retried) id = views.current.id;
      if (sent !== null && !(answered && event.number === sent)) return undefined;
      // The views are read again when the server may already have this one under another name. A view
      // that was deleted is made again with another identifier, after the answer that said so.
      const next = effects.find(({ effect, request }) => effect === 'send'
        && (request.request === 'load_views' || (request.view && (sent !== null || request.view.id === id))));
      if (next) {
        sent = next.number;
        reading = next.request.request === 'load_views';
        if (!told) return undefined;
        refused = true;
        return 'keep';
      }
      if (sent !== null) {
        // The views can be read and this one still not be saved.
        const stored = event.status >= 200 && event.status < 300 && !(reading && views.save === 'failed');
        othersSaved = refused && stored;
        return stored && !refused && !told;
      }
      // It was another view's save that had failed.
      if (retried) return true;
      // The timer ended, or was stopped as the page is left, and there was nothing to send: the name
      // was changed back before it went out.
      const ended = timed && (event.event === 'save_timer' || effects.some(({ effect }) => effect === 'stop_save_timer'));
      if (ended) timed = false;
      // Otherwise only the answer to a save that was out before these changes decides.
      else if (!answered || timed) return undefined;
      if (views.save === 'failed') return false;
      return views.save === 'saved' ? true : undefined;
    }
    return { judge, othersSaved: () => othersSaved };
  }

  function nameView({ event, ...dialog }) {
    const openedFor = opened;
    return askViewName({
      opener: picker,
      late: hooks.say,
      submit: (name) => act(openedFor, { event, name }, storesView()),
      ...dialog,
    });
  }

  async function nameNewView() {
    const made = await nameView({
      event: 'new_view',
      title: 'New view',
      text: 'A view of your own, starting from the one that is open.',
      action: 'Create',
      value: '',
    });
    if (made && views.save !== 'failed') openEditor(picker);
  }

  function nameShared() {
    nameView({
      event: 'save_as_shared',
      title: 'Save as a shared view',
      text: 'Everyone who can open this list gets this view in their menu.',
      action: 'Share',
      // A shared view, or a copy of one, has a name that is taken.
      value: views.menu.own.some(({ open }) => open) ? views.title : '',
    });
  }

  function namePublished() {
    const openedFor = opened;
    // The shared view's name as the person last saw it here.
    let shownAs = views.title;
    nameView({
      title: 'Update for everyone',
      text: 'Your changes become the shared view that everyone sees.',
      action: 'Update for everyone',
      value: shownAs,
      async submit(typed, isOpen, rename) {
        let name = typed;
        let result = await act(openedFor, { event: 'publish', name }, storesView());
        while (result.question === 'publish_over') {
          // Whoever changed the view may have renamed it. That name stays, unless the person typed one.
          const untouched = name.trim() === shownAs;
          shownAs = views.title;
          if (untouched) {
            name = shownAs;
            rename(name);
          }
          if (!isOpen()) return { ok: false, reason: `“${shownAs}” was changed by someone else, so your changes were not shared.` };
          const called = name.trim() === shownAs ? '' : ` It will be called “${name.trim()}”.`;
          const agreed = await confirmDialog(`Someone else has changed the shared view “${shownAs}” since you made your changes. Replace it with yours?${called}`, 'Replace it');
          if (!agreed) return { ok: false, reason: null };
          result = await act(openedFor, { event: 'publish_anyway', name }, storesView());
        }
        return result;
      },
    });
  }

  function askToDelete() {
    const forAll = views.menu.shared.some(({ open }) => open);
    return confirmDialog(`Delete the view “${views.title}”${forAll ? ' for everyone' : ''}? This can’t be undone.`, 'Delete view');
  }

  // The editor.

  const shownFields = () => views.current.columns.map(({ column }) => column).filter((id) => fields.some((field) => field.id === id));

  async function openEditor(opener, atMode = false) {
    const openedFor = opened;
    const { commands, title: name, current } = views;
    const shown = shownFields();
    // The columns the draft started from, or that the person was told of.
    let known = shown.join();
    const rows = [...shown.map((id) => fields.find((field) => field.id === id)), ...fields.filter(({ id }) => !shown.includes(id))];

    await editView({
      name,
      canRename: commands.includes('rename'),
      columns: rows.map((field) => ({ id: field.id, name: field.name, shown: shown.includes(field.id) })),
      mode: { mode: current.mode, fields, chips: drawnChips ?? current.chips ?? null, kanban: current.kanban },
      atMode,
      opener,
      late: hooks.say,
      async submit(draft) {
        if (opened === openedFor && shownFields().join() !== known) {
          known = shownFields().join();
          return { ok: false, reason: COLUMNS_CHANGED };
        }
        const { judge, othersSaved } = changesView(views.current.name);
        const result = await act(openedFor, { event: 'edit_view', ...draft }, judge, NOT_SAVED);
        known = shownFields().join();
        return othersSaved() ? { ...result, reason: `${result.reason} ${OTHERS_SAVED}` } : result;
      },
      remove: commands.includes('delete_view') ? async (close) => {
        // Asked for here, so that the draft stays when the answer is no.
        const { question, reason } = await act(openedFor, { event: 'delete_view' }, () => false);
        if (question === 'delete_view' && await askToDelete()) {
          close();
          send({ event: 'confirmed', question });
        }
        return reason;
      } : null,
    });
    // The button that opened it can be gone once the mode has what it needed.
    if (document.activeElement === document.body) edit.focus();
  }

  return {
    draw(screen) {
      views = screen.views;
      drawnChips = screen.rows.chips;
      opened = follow(views.current);
      const ready = views.state === 'ready';
      const name = ready ? `${views.title}${views.changed ? ' *' : ''}` : 'Views';
      if (title.textContent !== name) title.textContent = name;
      if (ready) picker.setAttribute('aria-label', `View: ${views.title}${views.changed ? ', changed' : ''}`);
      else picker.removeAttribute('aria-label');
      picker.disabled = !ready;
      edit.disabled = !ready;
      for (const button of modes.children) {
        button.disabled = !ready;
        button.setAttribute('aria-pressed', String(ready && button.dataset.mode === views.current.mode));
      }
      drawMenu();
      drawSave();
      drawNote();
      drawLost();
    },
    ask: async (question) => question === 'delete_view' && askToDelete(),
    edit: (opener) => openEditor(opener, true),
    focus: () => picker.focus(),
  };
}
