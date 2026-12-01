// The "Import from CSV" dialog on People: choose a file, see what would happen row by row, add
// the people, then download each new person's password once. Nothing is made before the
// administrator says so; the passwords exist only in this page and the file it hands over.

import { api, h, messageFor } from './common.js';
import { countText } from './admin-shell.js';
import { generatePassword } from './people-view.js';
import { credentialsCsv, importPlan, parseCsv } from './people-import.js';

/** The largest file read, in bytes. */
const MAX_BYTES = 1024 * 1024;

/**
 * Opens the dialog. `existing()` gives the emails of the people there now; `done()` runs after
 * people were added, so the list can be fetched again.
 */
export function openImportDialog({ existing, done }) {
  const file = h('input', { type: 'file', id: 'import-file', accept: '.csv,text/csv,text/plain' });
  const note = h('p', { class: 'meta', id: 'import-help' },
    'One person per line: a header row naming "Email" (and "Name"), or name then email, or just addresses. Each new person gets a generated password, shown once at the end.');
  const error = h('p', { class: 'msg', role: 'alert' });
  const summary = h('p', { class: 'import-summary', role: 'status' });
  const table = h('div', { class: 'import-table scroll' });
  const cancel = h('button', { type: 'button', class: 'plain' }, 'Cancel');
  const go = h('button', { type: 'button', disabled: true }, 'Add people');
  const dialog = h('dialog', { class: 'import-dialog', 'aria-labelledby': 'import-title' },
    h('h2', { id: 'import-title' }, 'Import people from CSV'),
    note,
    h('div', { class: 'field' }, h('label', { for: 'import-file' }, 'CSV file'), file),
    error, summary, table,
    h('div', { class: 'row end' }, cancel, go));
  let plan = null;
  let made = [];
  /** After adding: what happened to each address, in words. */
  const outcome = new Map();

  file.setAttribute('aria-describedby', 'import-help');
  file.addEventListener('change', async () => {
    error.textContent = '';
    const chosen = file.files?.[0];
    if (!chosen) return;
    if (chosen.size > MAX_BYTES) {
      error.textContent = 'That file is over 1 MB: split it into smaller ones.';
      return;
    }
    plan = importPlan(parseCsv(await chosen.text()), existing());
    drawPlan();
  });

  function drawPlan() {
    const skipped = plan.rows.length - plan.adding;
    summary.textContent = plan.rows.length === 0
      ? 'The file has no rows.'
      : `${countText(plan.adding, ['person', 'people'])} to add${skipped ? `, ${skipped} left out` : ''}.`;
    go.disabled = plan.adding === 0;
    go.textContent = plan.adding ? `Add ${countText(plan.adding, ['person', 'people'])}` : 'Add people';
    table.replaceChildren(h('table', { class: 'import-rows' },
      h('thead', {}, h('tr', {}, h('th', { scope: 'col' }, 'Line'), h('th', { scope: 'col' }, 'Name'), h('th', { scope: 'col' }, 'Email'), h('th', { scope: 'col' }, 'What happens'))),
      h('tbody', {}, ...plan.rows.map((row) => h('tr', { class: row.status },
        h('td', {}, String(row.line)), h('td', {}, row.name), h('td', {}, row.email),
        h('td', {}, outcome.get(row.line) ?? (row.status === 'add' ? 'To be added' : `Left out: ${row.why}`)))))));
  }

  go.addEventListener('click', async () => {
    if (made.length) {
      download();
      return;
    }
    go.disabled = true;
    file.disabled = true;
    const failed = [];
    const adding = plan.rows.filter((row) => row.status === 'add');
    for (const [index, row] of adding.entries()) {
      summary.textContent = `Adding ${index + 1} of ${adding.length}…`;
      const password = generatePassword();
      const result = await api('POST', '/admin/users', { email: row.email, name: row.name, password, is_admin: false });
      if (result.ok) {
        made.push({ name: row.name, email: row.email, password });
        outcome.set(row.line, 'Added');
      } else {
        failed.push(`${row.email}: ${messageFor(result.error)}`);
        outcome.set(row.line, `Not added: ${messageFor(result.error)}`);
      }
    }
    drawPlan();
    summary.textContent = `${countText(made.length, ['person', 'people'])} added.${failed.length ? ` ${failed.length} could not be: ${failed.join('; ')}` : ''}`;
    if (made.length) {
      note.textContent = 'Download their passwords now and hand each person their own line: they are not shown again. Each can change theirs after signing in.';
      go.textContent = 'Download passwords (CSV)';
      go.disabled = false;
      cancel.textContent = 'Done';
      done?.();
    } else {
      go.disabled = true;
      cancel.textContent = 'Close';
    }
  });

  function download() {
    const blob = new Blob([credentialsCsv(made)], { type: 'text/csv;charset=utf-8' });
    const link = h('a', { href: URL.createObjectURL(blob), download: `sharecraft-new-people-${new Date().toISOString().slice(0, 10)}.csv` });
    document.body.append(link);
    link.click();
    link.remove();
    setTimeout(() => URL.revokeObjectURL(link.href), 1000);
  }

  cancel.addEventListener('click', () => dialog.close());
  dialog.addEventListener('close', () => {
    made = [];
    dialog.remove();
  });
  document.body.append(dialog);
  dialog.showModal();
  file.focus();
}
