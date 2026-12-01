// People, for administrators: a directory of every account (avatar, name, email, Administrator
// and Disabled marks) with search as you type, a count at the top and an Actions menu per person
// (Disable or Enable, Copy email address). "Add a person" opens a dialog that sends the existing
// create route; refusals are shown as sentences in the dialog, success as a toast.

import { api, confirmDialog, h, messageFor, organisationChrome, requireMe, seg, setupTopbar, showMessage } from './common.js';
import { avatarColour, initials } from './account.js';
import { setupMenu } from './menu.js';
import { listFilter, mountAdminShell, passwordCheck, peopleSummary, refreshBadges } from './admin-shell.js';
import { openPersonSheet } from './person-sheet.js';
import { generatePassword, lastSeenText, PEOPLE_SORTS, PEOPLE_VIEWS, peopleIn, sortOf, viewCounts, viewOf } from './people-view.js';
import { showToast } from './toast.js';
import { settleAll } from './skeleton.js';

const $ = (id) => document.getElementById(id);
const error = $('error');
const status = $('status');
const dialog = $('add-dialog');
const resetDialog = $('reset-dialog');
let resetting = null; // the person whose password the reset dialog sets

const passwordInput = $('password');
const toggle = $('password-toggle');

// The search field is in place from the start, so the list does not move when it comes.
const filter = listFilter({
  id: 'find-person',
  label: 'Find a person by name or email',
  nouns: ['person', 'people'],
  fields: ['name', 'email'],
  list: $('users'),
  empty: 'There is nobody here yet. Add the first person.',
});
$('users').before(filter.element);

let me;

// Quick views (Everyone, Administrators, Disabled, Never signed in, Inactive) with their counts,
// and the sort order; both kept in the address (?show=never&sort=recent).
const params = new URLSearchParams(location.search);
const view = { show: viewOf(params.get('show')).key, sort: sortOf(params.get('sort')).key, people: [] };
const viewChips = h('div', { class: 'chips people-views', role: 'group', 'aria-label': 'Show' });
const sortSelect = h('select', { id: 'people-sort' }, ...PEOPLE_SORTS.map((s) => h('option', { value: s.key }, s.label)));
sortSelect.value = view.sort;
sortSelect.addEventListener('change', () => setView({ sort: sortSelect.value }));
filter.element.after(h('div', { class: 'people-toolbar' }, viewChips, h('div', { class: 'field people-sort' }, h('label', { for: 'people-sort' }, 'Sort by'), sortSelect)));

try {
  me = await requireMe();
} catch (err) {
  settleAll();
  status.textContent = err.message;
  throw err;
}
setupTopbar(me, error);
mountAdminShell({ me, current: 'people' });
await organisationChrome();

if (!me.is_admin) {
  status.textContent = 'Only administrators can manage people.';
} else {
  $('content').hidden = false;
  $('add-button').hidden = false;
  $('add-button').addEventListener('click', openAdd);
  await showUsers();
}
settleAll(); // what could not be drawn is put back as it was (skeleton.js)

async function showUsers({ changed = false } = {}) {
  if (changed) refreshBadges(); // the Overview's counts (one administrator, never signed in) may have moved
  const result = await api('GET', '/admin/users');
  if (!result.ok) {
    showMessage(error, messageFor(result.error));
    return;
  }
  const people = [...result.data].sort((a, b) =>
    String(a.name || a.email).localeCompare(String(b.name || b.email), undefined, { sensitivity: 'base' }),
  );
  $('summary').textContent = peopleSummary(people);
  view.people = people;
  drawView();
}

function setView(patch) {
  Object.assign(view, patch);
  const next = new URLSearchParams(location.search);
  for (const [key, value, fallback] of [['show', view.show, 'all'], ['sort', view.sort, 'name']]) {
    if (value === fallback) next.delete(key);
    else next.set(key, value);
  }
  const search = next.toString();
  history.replaceState(null, '', search ? `?${search}` : location.pathname);
  drawView();
}

function drawView() {
  const counts = viewCounts(view.people);
  const shown = PEOPLE_VIEWS.filter((v) => v.key === 'all' || counts[v.key] > 0 || v.key === view.show);
  viewChips.replaceChildren(...shown.map((v) => {
    const chip = h('button', { type: 'button', class: 'chip chip-toggle', 'aria-pressed': String(v.key === view.show) },
      v.label, h('span', { class: 'chip-count' }, String(counts[v.key])));
    chip.addEventListener('click', () => setView({ show: v.key }));
    return chip;
  }));
  filter.set(peopleIn(view.people, { view: view.show, sort: view.sort }).map((person) => ({ row: person, element: personRow(person) })));
}

/** The round avatar of `person`, in the colour their id gives. */
function avatarOf(person) {
  const colour = avatarColour(person.id ?? person.email);
  const avatar = h('span', { class: 'avatar', 'aria-hidden': 'true' }, initials(person.name || person.email));
  avatar.style.setProperty('--avatar-light-bg', colour.light.bg);
  avatar.style.setProperty('--avatar-light-ink', colour.light.ink);
  avatar.style.setProperty('--avatar-dark-bg', colour.dark.bg);
  avatar.style.setProperty('--avatar-dark-ink', colour.dark.ink);
  return avatar;
}

function personRow(person) {
  const name = person.name || person.email;
  const menuId = `person-menu-${person.id}`;
  const button = h(
    'button',
    { type: 'button', class: 'plain menu-button dots', id: `person-actions-${person.id}`, 'aria-label': `Actions for ${name}` },
    h('span', { 'aria-hidden': 'true' }, '⋯'),
  );
  const toggle = h(
    'button',
    { type: 'button', role: 'menuitem', class: person.disabled ? null : 'danger' },
    person.disabled ? 'Enable' : 'Disable',
  );
  toggle.addEventListener('click', () => change(person, person.disabled ? 'enable' : 'disable'));
  const copy = h('button', { type: 'button', role: 'menuitem' }, 'Copy email address');
  copy.addEventListener('click', () => copyEmail(person));
  const reset = h('button', { type: 'button', role: 'menuitem' }, 'Set a new password…');
  reset.addEventListener('click', () => openReset(person));
  const signOut = h('button', { type: 'button', role: 'menuitem' }, 'Sign out everywhere');
  signOut.addEventListener('click', () => signOutEverywhere(person));
  const role = h('button', { type: 'button', role: 'menuitem' }, person.is_admin ? 'Remove as administrator' : 'Make administrator');
  role.addEventListener('click', () => setAdmin(person, !person.is_admin));
  const menu = h(
    'ul',
    { id: menuId, class: 'menu end', 'aria-label': `Actions for ${name}` },
    h('li', { role: 'none' }, role),
    h('li', { role: 'none' }, reset),
    h('li', { role: 'none' }, signOut),
    h('li', { role: 'none' }, toggle),
    h('li', { role: 'none' }, copy),
  );
  setupMenu(button, menu);
  return h(
    'li',
    { class: person.disabled ? 'person disabled' : 'person' },
    avatarOf(person),
    h(
      'span',
      { class: 'grow person-text' },
      personOpener(person, name),
      h('small', { class: 'person-email' }, person.email),
      h('small', { class: person.last_sign_in ? 'person-seen' : 'person-seen never', title: joinedTitle(person) }, lastSeenText(person)),
    ),
    h(
      'span',
      { class: 'person-marks' },
      person.id === me.id ? h('small', { class: 'mark' }, 'You') : null,
      person.is_admin ? h('small', { class: 'mark own' }, 'Administrator') : null,
      person.disabled ? h('small', { class: 'mark warn' }, 'Disabled') : null,
    ),
    h('span', { class: 'menu-wrap' }, button, menu),
  );
}

/** The person's name as a button that opens their sheet. */
function personOpener(person, name) {
  const open = h('button', { type: 'button', class: 'person-name person-open', 'aria-haspopup': 'dialog' }, name);
  open.addEventListener('click', () => openSheet(person));
  return open;
}

/** What can be done to `person`, for their sheet. */
function sheetActions(person) {
  return [
    { label: person.disabled ? 'Enable' : 'Disable', danger: !person.disabled, run: () => change(person, person.disabled ? 'enable' : 'disable') },
    { label: person.is_admin ? 'Remove as administrator' : 'Make administrator', run: () => setAdmin(person, !person.is_admin) },
    { label: 'Set a new password…', run: () => openReset(person) },
    { label: 'Sign out everywhere', run: () => signOutEverywhere(person) },
    { label: 'Copy email address', run: () => copyEmail(person) },
  ];
}

function openSheet(person) {
  openPersonSheet({ person, avatar: avatarOf(person), actions: sheetActions(person), me });
}

/** "Joined 3 Mar 2026", for the hover text of the last-seen line. */
function joinedTitle(person) {
  if (!person.created_at) return null;
  const joined = new Date(person.created_at);
  return Number.isNaN(joined.getTime()) ? null : `Joined ${joined.toLocaleDateString(undefined, { day: 'numeric', month: 'short', year: 'numeric' })}`;
}

/** Disables or enables `person`; the toast offers to turn it straight back. */
async function change(person, action, { undoing = false } = {}) {
  showMessage(error, '');
  const name = person.name || person.email;
  const result = await api('POST', `/admin/users/${seg(person.id)}/${action}`);
  if (!result.ok) {
    showToast(`Could not ${action} ${name}. ${messageFor(result.error)}`, { kind: 'error' });
    return;
  }
  await showUsers({ changed: true });
  const done = action === 'enable' ? `Enabled ${name}` : `Disabled ${name}. They are signed out everywhere.`;
  const back = action === 'enable' ? 'disable' : 'enable';
  showToast(done, undoing ? {} : { action: { label: 'Undo', run: () => change({ ...person, disabled: action === 'disable' }, back, { undoing: true }) } });
  // The row was drawn again: keep focus on this person's Actions button.
  document.getElementById(`person-actions-${person.id}`)?.focus();
}

/**
 * Makes `person` an administrator or takes it away, after asking: an administrator can manage
 * every person, site and setting. Removing yourself says so. The toast offers to undo it.
 */
async function setAdmin(person, isAdmin, { undoing = false } = {}) {
  const name = person.name || person.email;
  if (!undoing) {
    const text = isAdmin
      ? `Make ${name} an administrator? They will be able to manage every person, site and setting, and see the activity log.`
      : person.id === me.id
        ? 'Remove yourself as an administrator? You will lose access to the Admin centre at once, and another administrator would have to give it back.'
        : `Remove ${name} as an administrator? They keep their account and their own access to sites.`;
    if (!(await confirmDialog(text, isAdmin ? 'Make administrator' : 'Remove as administrator'))) return;
  }
  const result = await api('POST', `/admin/users/${seg(person.id)}/admin`, { is_admin: isAdmin });
  if (!result.ok) {
    showToast(`Could not change ${name}. ${messageFor(result.error)}`, { kind: 'error' });
    return;
  }
  if (!isAdmin && person.id === me.id) {
    location.href = '/';
    return;
  }
  await showUsers({ changed: true });
  const done = isAdmin ? `${name} is now an administrator` : `${name} is no longer an administrator`;
  showToast(done, undoing ? {} : { action: { label: 'Undo', run: () => setAdmin({ ...person, is_admin: isAdmin }, !isAdmin, { undoing: true }) } });
}

// ---- Account recovery: a new password, or signing someone out everywhere ----

function showResetHint() {
  const check = passwordCheck($('reset-password').value);
  $('reset-hint').textContent = check.text;
  $('reset-hint').classList.toggle('ok', check.ok);
}

function openReset(person) {
  resetting = person;
  $('reset').reset();
  $('reset-text').textContent = `For ${person.name || person.email} (${person.email}).`;
  $('reset-password').value = generatePassword();
  showResetHint();
  showMessage($('reset-error'), '');
  $('reset-submit').disabled = false;
  resetDialog.showModal();
  $('reset-password').select();
}

$('reset-password').addEventListener('input', showResetHint);
$('reset-generate').addEventListener('click', () => {
  $('reset-password').value = generatePassword();
  showResetHint();
  $('reset-password').select();
});
$('reset-copy').addEventListener('click', () => copyText($('reset-password').value, 'Copied the password'));
$('reset-cancel').addEventListener('click', () => resetDialog.close());
$('reset').addEventListener('submit', async (event) => {
  event.preventDefault();
  const person = resetting;
  if (!person) return;
  const check = passwordCheck($('reset-password').value);
  if (!check.ok) {
    showMessage($('reset-error'), `The password needs ${check.text.charAt(0).toLowerCase()}${check.text.slice(1)}`);
    $('reset-password').focus();
    return;
  }
  $('reset-submit').disabled = true;
  const result = await api('POST', `/admin/users/${seg(person.id)}/password`, { password: $('reset-password').value });
  $('reset-submit').disabled = false;
  if (!result.ok) {
    showMessage($('reset-error'), messageFor(result.error));
    return;
  }
  $('reset-password').value = '';
  resetDialog.close();
  await showUsers({ changed: true });
  showToast(`New password set for ${person.name || person.email}. ${signedOutText(result.data.sessions_ended)}`);
});

/** "Signed out of 2 sessions.", or that there was none. */
function signedOutText(count) {
  if (!count) return 'They were not signed in anywhere.';
  return `Signed out of ${count} ${count === 1 ? 'session' : 'sessions'}.`;
}

async function signOutEverywhere(person) {
  const name = person.name || person.email;
  const where = person.sessions ? `They are signed in on ${person.sessions} ${person.sessions === 1 ? 'device or browser' : 'devices or browsers'}.` : 'They are not signed in anywhere now.';
  if (!(await confirmDialog(`Sign ${name} out everywhere? ${where} Their password stays the same, so they can sign in again.`, 'Sign out everywhere'))) return;
  const result = await api('POST', `/admin/users/${seg(person.id)}/sign-out`);
  if (!result.ok) {
    showToast(`Could not sign ${name} out. ${messageFor(result.error)}`, { kind: 'error' });
    return;
  }
  await showUsers();
  showToast(`Signed ${name} out everywhere. ${signedOutText(result.data.sessions_ended)}`);
}

async function copyText(text, done) {
  try {
    await navigator.clipboard.writeText(text);
    showToast(done);
  } catch {
    showToast('Could not copy. Select the text and copy it instead.', { kind: 'error' });
  }
}

async function copyEmail(person) {
  try {
    await navigator.clipboard.writeText(person.email);
    showToast(`Copied ${person.email}`);
  } catch {
    showToast('Could not copy. Select the address and copy it instead.', { kind: 'error' });
  }
}

// ---- Add a person ----

function showHint() {
  const check = passwordCheck(passwordInput.value);
  $('password-hint').textContent = check.text;
  $('password-hint').classList.toggle('ok', check.ok);
}

function openAdd() {
  $('add').reset();
  passwordInput.type = 'password';
  toggle.textContent = 'Show';
  toggle.setAttribute('aria-pressed', 'false');
  toggle.setAttribute('aria-label', 'Show password');
  showHint();
  showMessage($('add-error'), '');
  $('add-submit').disabled = false;
  dialog.showModal();
  $('email').focus();
}

toggle.addEventListener('click', () => {
  const showing = passwordInput.type === 'text';
  passwordInput.type = showing ? 'password' : 'text';
  toggle.textContent = showing ? 'Show' : 'Hide';
  toggle.setAttribute('aria-pressed', String(!showing));
  toggle.setAttribute('aria-label', showing ? 'Show password' : 'Hide password');
});
passwordInput.addEventListener('input', showHint);
$('password-generate').addEventListener('click', () => {
  passwordInput.value = generatePassword();
  passwordInput.type = 'text';
  toggle.textContent = 'Hide';
  toggle.setAttribute('aria-pressed', 'true');
  toggle.setAttribute('aria-label', 'Hide password');
  showHint();
  passwordInput.select();
});

// The buttons act on their own click: a dialog's close event may never come in a hidden tab.
$('add-cancel').addEventListener('click', () => dialog.close());

$('add').addEventListener('submit', async (event) => {
  event.preventDefault();
  showMessage($('add-error'), '');
  const email = $('email').value.trim();
  const name = $('name').value.trim();
  const check = passwordCheck(passwordInput.value);
  const problem = !email
    ? ['email', 'Give the person’s email address.']
    : !name
      ? ['name', 'Give the person’s name.']
      : !check.ok
        ? ['password', `The password needs ${check.text.charAt(0).toLowerCase()}${check.text.slice(1)}`]
        : null;
  if (problem) {
    showMessage($('add-error'), problem[1]);
    $(problem[0]).focus();
    return;
  }
  $('add-submit').disabled = true;
  const result = await api('POST', '/admin/users', {
    email,
    name,
    password: passwordInput.value,
    is_admin: $('admin').checked,
  });
  $('add-submit').disabled = false;
  if (!result.ok) {
    showMessage($('add-error'), messageFor(result.error));
    const field = { email_taken: 'email', invalid_email: 'email', invalid_name: 'name', weak_password: 'password' }[result.error];
    if (field) $(field).focus();
    return;
  }
  passwordInput.value = '';
  dialog.close();
  await showUsers({ changed: true });
  showToast(`Added ${name}`);
});
