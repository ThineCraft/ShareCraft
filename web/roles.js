// Roles, for administrators: the built-in ones are read-only; custom ones can be created,
// renamed, given other permissions and deleted. The server decides and refusals are sentences.

import {
  PERMS,
  api,
  confirmDialog,
  deleteRoleText,
  h,
  messageFor,
  permLabel,
  permsText,
  requireMe,
  seg,
  setupTopbar,
  showMessage,
  organisationChrome,
} from './common.js';
import { listFilter, mountAdminShell } from './admin-shell.js';
import { PERM_HELP, copyName, roleMatrix } from './roles-matrix.js';

const $ = (id) => document.getElementById(id);
const error = $('error');
const status = $('status');
let allRoles = [];

const me = await requireMe();
setupTopbar(me, error);
mountAdminShell({ me, current: 'roles' });
await organisationChrome();

const filter = listFilter({
  id: 'find-role',
  label: 'Find a role by name or permission',
  nouns: ['role', 'roles'],
  fields: ['name', (role) => permsText(role.perms), (role) => (role.builtin ? 'Built in' : 'Custom')],
  list: $('roles'),
  empty: 'There are no roles.',
});
$('roles').before(filter.element);

if (!me.is_admin) {
  status.textContent = 'Only administrators can manage roles.';
} else {
  $('content').hidden = false;
  $('new-perms').append(...permBoxes('new', ['view']));
  $('new-role').addEventListener('submit', create);
  await showRoles();
}

function note(text, isError) {
  error.classList.toggle('ok', !isError);
  showMessage(error, text);
}

/** The six check boxes for `held` permissions; `view` is always on and cannot be cleared. */
function permBoxes(prefix, held) {
  return PERMS.map((perm) => {
    const id = `${prefix}-${perm}`;
    const box = h('input', { type: 'checkbox', id, value: perm });
    box.checked = perm === 'view' || held.includes(perm);
    box.disabled = perm === 'view';
    return h('label', { class: 'check', for: id }, box, permLabel(perm));
  });
}

/** The permissions ticked in `scope` (an element holding permBoxes), `view` always among them. */
function ticked(scope) {
  const names = [...scope.querySelectorAll('input[type=checkbox]')]
    .filter((box) => box.checked)
    .map((box) => box.value);
  return names.includes('view') ? names : ['view', ...names];
}

async function showRoles() {
  const result = await api('GET', '/roles');
  if (!result.ok) return note(messageFor(result.error), true);
  allRoles = result.data;
  filter.set(result.data.map((role) => ({ row: role, element: roleRow(role) })));
  drawMatrix(result.data);
}

/** The roles against the permissions, as a table; a custom role's name leads to its editor. */
function drawMatrix(roles) {
  const head = h('tr', {}, h('th', { scope: 'col' }, 'Role'), ...PERMS.map((perm) => h('th', { scope: 'col', class: 'matrix-perm' },
    h('span', { class: 'matrix-perm-name' }, permLabel(perm)), h('span', { class: 'matrix-perm-help' }, PERM_HELP[perm]))));
  const rows = roleMatrix(roles, PERMS).map((row) => {
    let name = row.name;
    if (!row.builtin) {
      name = h('button', { type: 'button', class: 'linklike' }, row.name);
      name.addEventListener('click', () => {
        const field = $(`name-${row.id}`);
        if (!field) return;
        field.scrollIntoView({ block: 'center' });
        field.focus();
      });
    }
    return h('tr', {}, h('th', { scope: 'row' }, name, ' ', h('small', { class: 'mark' }, row.builtin ? 'Built in' : 'Custom')),
      ...row.held.map((held, index) => h('td', { class: held ? 'matrix-yes' : 'matrix-no' },
        h('span', { 'aria-hidden': 'true' }, held ? '✓' : '–'),
        h('span', { class: 'visually-hidden' }, `${held ? 'can' : 'cannot'} ${permLabel(PERMS[index])}`))));
  });
  $('matrix').replaceChildren(h('table', { class: 'role-matrix' }, h('caption', { class: 'visually-hidden' }, 'Permissions of each role'), h('thead', {}, head), h('tbody', {}, ...rows)));
}

function roleRow(role) {
  if (role.builtin) {
    return h(
      'li',
      {},
      h('span', { class: 'grow' }, role.name, h('br'), h('small', {}, `Can ${permsText(role.perms)}`)),
      h('small', { class: 'mark' }, 'Built in'),
      copyButton(role),
    );
  }
  const nameId = `name-${role.id}`;
  const name = h('input', { type: 'text', id: nameId, maxlength: 60, autocomplete: 'off', required: true, value: role.name });
  const boxes = h('fieldset', { class: 'perms' }, h('legend', {}, `Permissions of ${role.name}`), ...permBoxes(role.id, role.perms));
  const save = h('button', { type: 'submit' }, 'Save');
  const remove = h('button', { type: 'button', class: 'plain', 'aria-label': `Delete ${role.name}` }, 'Delete');
  const form = h(
    'form',
    { class: 'role-form' },
    h('div', { class: 'field' }, h('label', { for: nameId }, 'Name'), name),
    boxes,
    h('span', { class: 'actions' }, save, copyButton(role), remove),
  );
  form.addEventListener('submit', async (event) => {
    event.preventDefault();
    note('', false);
    const result = await api('PATCH', `/roles/${seg(role.id)}`, { name: name.value.trim(), perms: ticked(boxes) });
    note(result.ok ? `${result.data.name} was saved.` : messageFor(result.error), !result.ok);
    await showRoles();
  });
  remove.addEventListener('click', async () => {
    note('', false);
    if (!(await confirmDialog(deleteRoleText(role), 'Delete role'))) return;
    const result = await api('DELETE', `/roles/${seg(role.id)}`);
    note(result.ok ? `${role.name} was deleted.` : messageFor(result.error), !result.ok);
    await showRoles();
  });
  return h('li', { class: 'role' }, form);
}

async function create(event) {
  event.preventDefault();
  note('', false);
  const result = await api('POST', '/roles', {
    name: $('role-name').value.trim(),
    perms: ticked($('new-perms')),
  });
  if (!result.ok) return note(messageFor(result.error), true);
  $('role-name').value = '';
  note(`${result.data.name} was created.`, false);
  await showRoles();
}

/** Copy: fills the new-role form with this role's permissions and a free name, to adjust and create. */
function copyButton(role) {
  const button = h('button', { type: 'button', class: 'plain', 'aria-label': `Copy ${role.name} as a new role` }, 'Copy');
  button.addEventListener('click', () => {
    $('role-name').value = copyName(role.name, allRoles);
    for (const box of $('new-perms').querySelectorAll('input[type=checkbox]')) box.checked = box.value === 'view' || role.perms.includes(box.value);
    note(`The new role below starts with the permissions of ${role.name}. Change its name or permissions, then create it.`, false);
    $('role-name').scrollIntoView({ block: 'center' });
    $('role-name').focus();
    $('role-name').select();
  });
  return button;
}