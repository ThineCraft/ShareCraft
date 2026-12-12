// The dialogs of the view bar: the name of a view, and the view editor, in which columns are switched on
// and off and put in order. Both hold a draft. They close once what they handed over went well, and
// otherwise stay as they are with the reason.

import { h } from './common.js';
import { isEnter, labelled, reasonLine, textBox } from './dialog-fields.js';
import { dragOrder } from './drag-order.js';
import { dialogShell, openDialog } from './flex-dialog.js';
import { keyed } from './keyed.js';
import { icon } from './table-icons.js';

const plain = (text, kind = '') => h('button', { type: 'button', class: `plain ${kind}` }, text);

/**
 * Shows a dialog that hands its draft over once at a time. `submit(isOpen)` resolves to
 * `{ ok, reason }`; `refuse(reason)` shows a reason in the dialog. When the dialog was closed in the
 * meantime, the reason goes to `late(reason)`. `draft` are the elements that nobody can change while
 * the outcome is open. `name`, if there is one, is the field in which Enter is the same as `button`.
 * Resolves, when the dialog is closed, to whether it all went well.
 */
function runDialog({ dialog, opener, button, cancel, draft, name = null, submit, refuse, late }) {
  let open = true;
  let waiting = false;
  let done = false;

  // The focus waits on the button, as what is inert can't have it.
  function wait(on) {
    waiting = on;
    if (on) {
      button.setAttribute('aria-disabled', 'true');
      button.focus();
    } else {
      button.removeAttribute('aria-disabled');
    }
    for (const part of draft) part.inert = on;
  }

  async function finish() {
    if (waiting) return;
    const before = document.activeElement;
    wait(true);
    const { ok, reason } = await submit(() => open);
    wait(false);
    if (open && !ok && document.activeElement === button) before?.focus();
    if (!open) {
      if (!ok && reason) late(reason);
    } else if (ok) {
      done = true;
      dialog.close();
    } else {
      refuse(reason);
    }
  }

  button.addEventListener('click', finish);
  cancel.addEventListener('click', () => dialog.close());
  name?.control.addEventListener('keydown', (event) => {
    if (!isEnter(event)) return;
    event.preventDefault();
    finish();
  });
  return new Promise((resolve) => {
    openDialog(dialog, opener, null, () => {
      open = false;
      resolve(done);
    });
  });
}

/**
 * Asks for the name of a view. `title` is the dialog's, `text` says what will happen, and `action` is
 * on the button. `submit(name, isOpen, rename)` acts on it, and may put another name in the box with
 * `rename(name)`; for that and `late` see `runDialog`.
 */
export function askViewName({ title, text, action, value, opener, submit, late }) {
  const name = labelled('Name', textBox({}, value));
  const button = h('button', { type: 'button' }, action);
  const cancel = plain('Cancel');
  const dialog = dialogShell(title, h('p', {}, text), name.element, h('div', { class: 'row end' }, cancel, button));
  name.control.addEventListener('input', () => name.say(null));
  const closed = runDialog({
    dialog,
    opener,
    button,
    cancel,
    draft: [name.element],
    name,
    submit: (isOpen) => submit(name.read(), isOpen, (text) => {
      name.control.value = text;
    }),
    refuse(reason) {
      name.say(reason);
      name.focus();
    },
    late,
  });
  name.focus();
  return closed;
}

/**
 * The view editor. `name` is the view's name, in a box when it `canRename`. `columns` are
 * `{ id, name, shown }` in the order to show them. `submit({ name, columns })` gets the name, or `null`
 * when it can't be changed, and the identifiers of the shown columns in order. `remove`, if the
 * person may delete the view, gets a function that closes the editor, and resolves to why the view
 * can't be deleted, or to `null`. For `submit` and `late` see `runDialog`.
 */
export function editView({ name, canRename, columns, opener, submit, remove, late }) {
  const rows = [...columns];
  const box = canRename ? labelled('Name', textBox({}, name)) : null;
  const list = h('ul', { class: 'list view-columns', 'aria-label': 'Columns' });
  const hint = h('p', { class: 'meta', id: 'view-columns-hint' }, 'Switch on the columns to show. Drag a handle to move a column, or use the arrow keys, Home and End on it.');
  const { line, say } = reasonLine();
  // Read aloud from within the dialog, as the page behind it is not read.
  const live = h('p', { class: 'visually-hidden', role: 'status' });
  const button = h('button', { type: 'button' }, 'Save');
  const cancel = plain('Cancel');
  const removal = remove ? plain('Delete view', 'danger') : null;
  const dialog = dialogShell(
    'Edit view',
    box?.element ?? h('p', { class: 'view-name' }, name),
    hint,
    list,
    line,
    live,
    h('div', { class: 'row end view-editor-buttons' }, removal, cancel, button),
  );

  function makeRow({ column }) {
    const shown = h('input', { type: 'checkbox', role: 'switch' });
    shown.checked = column.shown;
    shown.addEventListener('change', () => {
      column.shown = shown.checked;
      say(null);
    });
    return h('li', { class: 'view-column' },
      h('button', { type: 'button', class: 'drag-handle', 'aria-label': column.name, 'aria-describedby': hint.id, title: 'Move' }, icon('drag')),
      h('label', { class: 'check switch' }, shown, h('span', {}, column.name)));
  }
  const draw = () => keyed(list, rows.map((column) => ({ key: column.id, column })), makeRow, () => {});
  draw();
  dragOrder(list, {
    handle: '.drag-handle',
    item: '.view-column',
    onMove(from, to) {
      rows.splice(to, 0, ...rows.splice(from, 1));
      say(null);
      draw();
    },
    announce: (text) => {
      live.textContent = text;
    },
  });

  box?.control.addEventListener('input', () => box.say(null));
  removal?.addEventListener('click', async () => say(await remove(() => dialog.close())));
  // Whether the name on its way is a new one: a refusal is then about the name.
  let renaming = false;
  const closed = runDialog({
    dialog,
    opener,
    button,
    cancel,
    draft: [box?.element, list, removal].filter(Boolean),
    name: box,
    submit() {
      say(null);
      renaming = Boolean(box) && box.read().trim() !== name;
      return submit({ name: box?.read() ?? null, columns: rows.filter((column) => column.shown).map((column) => column.id) });
    },
    refuse(reason) {
      if (!renaming) {
        say(reason);
        return;
      }
      box.say(reason);
      box.focus();
    },
    late,
  });
  (box?.control ?? list.querySelector('.drag-handle') ?? cancel).focus();
  return closed;
}
