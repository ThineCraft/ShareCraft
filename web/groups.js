// Groups and their members: the three groups of one site (`?site=`), one group (`?id=`) or every
// group the person may see. Only those who manage a group see or change its members; the server
// decides, and refusals are shown as sentences.

import {
  api,
  confirmDialog,
  groupLabel,
  h,
  messageFor,
  pageFor,
  queryId,
  removeMemberText,
  requireMe,
  seg,
  setupTopbar,
  showMessage,
  organisationChrome,
  siteChrome,
} from './common.js';
import { listFilter, mountAdminShell } from './admin-shell.js';
import { avatarColour, initials } from './account.js';
import { groupSummary } from './groups-view.js';

const $ = (id) => document.getElementById(id);
const error = $('error');

const me = await requireMe();
setupTopbar(me, error);
const siteId = queryId(location.search, 'site');
const groupId = queryId(location.search, 'id');
const MISSING = 'These groups do not exist, or you cannot see them.';
/** On the list of every group, the ones opened: kept while the list is drawn again. */
const openGroups = new Set();
// A site's own groups belong to that site, so its pages' chrome; every other view is the Admin centre.
if (siteId) {
  $('admin-nav').hidden = true;
  document.querySelector('.admin-layout')?.classList.add('no-nav');
  await siteChrome(siteId);
} else {
  mountAdminShell({ me, current: 'groups' });
  await organisationChrome();
}

const filter = listFilter({
  id: 'find-group',
  label: 'Find a group',
  nouns: ['group', 'groups'],
  fields: ['name', (group) => (group.site ? `site ${group.site.name}` : 'organisation group')],
  list: $('groups'),
  empty: 'There are no groups you can see.',
});
$('groups').before(filter.element);

$('new-group').hidden = !(me.is_admin && !siteId && !groupId);
$('new-group').addEventListener('submit', async (event) => {
  event.preventDefault();
  note('', false);
  const result = await api('POST', '/groups', { name: $('group-name').value.trim() });
  if (result.ok) $('group-name').value = '';
  note(result.ok ? 'The group was created.' : messageFor(result.error), !result.ok);
  await load();
});

await load();

function note(text, isError) {
  error.classList.toggle('ok', !isError);
  showMessage(error, text);
}

/** Loads and shows whatever the address asks for. */
async function load() {
  let list;
  if (siteId) {
    const result = await api('GET', `/sites/${seg(siteId)}/groups`);
    if (!result.ok) return failed(result);
    list = result.data;
    const site = list[0]?.site;
    $('title').textContent = site ? `Groups of ${site.name}` : 'Groups';
    document.title = `${$('title').textContent} — ShareCraft`;
    $('site-back').hidden = false;
    $('site-link').href = pageFor('site', siteId);
    $('site-link').textContent = site?.name ?? 'Site';
  } else if (groupId) {
    const result = await api('GET', `/groups/${seg(groupId)}`);
    if (!result.ok) return failed(result);
    list = [result.data];
    $('title').textContent = groupLabel(result.data);
    document.title = `${$('title').textContent} — ShareCraft`;
  } else {
    const result = await api('GET', '/groups');
    if (!result.ok) return failed(result);
    list = result.data;
  }
  // Each group's members are asked for at once, not one after another.
  const sections = await Promise.all(list.map(section));
  if (siteId || groupId) {
    // One site's three groups, or one group: nothing to search.
    filter.element.hidden = true;
    $('empty').hidden = list.length > 0;
    $('groups').hidden = false;
    $('groups').replaceChildren(...sections);
  } else {
    $('empty').hidden = true;
    filter.set(list.map((group, at) => ({ row: group, element: sections[at] })));
  }
}

function failed(result) {
  $('empty').hidden = true;
  filter.set([]);
  filter.element.hidden = true;
  document.querySelector('.empty-state').hidden = true;
  note(result.status === 404 ? MISSING : messageFor(result.error), true);
}

/** One group: its name, its members (for those who manage it), adding and removing them. */
async function section(group) {
  let members = group.members;
  if (members === undefined && group.can_manage) {
    const detail = await api('GET', `/groups/${seg(group.id)}`);
    members = detail.ok ? detail.data.members : [];
  }
  const count = `${group.member_count} ${group.member_count === 1 ? 'member' : 'members'}`;
  const heading = h(
    'h2',
    {},
    group.site || groupId ? group.name : h('a', { href: `/groups.html?id=${seg(group.id)}` }, group.name),
  );
  heading.append(' ', h('small', { class: 'meta' }, group.site ? `site: ${group.site.name}` : 'organisation group'));
  const parts = [heading, h('p', { class: 'meta' }, count)];
  if (!group.can_manage) {
    parts.push(h('p', { class: 'meta' }, 'Only people who manage this group can see or change its members.'));
  } else {
    parts.push(
      members.length
        ? h('ul', { class: 'list' }, ...members.map((member) => memberRow(group, member)))
        : h('p', { class: 'meta' }, 'There are no members yet.'),
      addForm(group),
    );
  }
  if (me.is_admin && !group.site) {
    const remove = h('button', { type: 'button', class: 'plain' }, `Delete ${group.name}`);
    remove.addEventListener('click', () => deleteGroup(group));
    parts.push(h('p', {}, remove));
  }
  if (siteId || groupId) return h('section', { 'aria-label': groupLabel(group) }, ...parts);
  // The list of every group: each folds to one line, opened as needed.
  const summary = groupSummary(group, group.can_manage ? members : undefined);
  const faces = h('span', { class: 'group-faces', 'aria-hidden': 'true' }, ...summary.faces.map(faceOf),
    summary.more ? h('span', { class: 'group-more' }, `+${summary.more}`) : null);
  const card = h('details', { class: `group-card${summary.empty ? ' empty' : ''}`, 'data-id': group.id },
    h('summary', { class: 'group-summary' },
      h('span', { class: 'group-title' }, h('strong', {}, group.name), h('span', { class: 'meta' }, `${summary.kind} · ${summary.count}`)),
      faces),
    h('div', { class: 'group-body' }, ...parts.slice(2)));
  card.open = openGroups.has(group.id) || group.id === location.hash.slice(1);
  card.addEventListener('toggle', () => {
    if (card.open) openGroups.add(group.id);
    else openGroups.delete(group.id);
  });
  return h('section', { 'aria-label': groupLabel(group) }, card);
}

/** A small round face with initials, coloured by the person. */
function faceOf(person) {
  const colour = avatarColour(person.id ?? person.email);
  const face = h('span', { class: 'avatar group-face', title: person.name || person.email }, initials(person.name || person.email));
  face.style.setProperty('--avatar-light-bg', colour.light.bg);
  face.style.setProperty('--avatar-light-ink', colour.light.ink);
  face.style.setProperty('--avatar-dark-bg', colour.dark.bg);
  face.style.setProperty('--avatar-dark-ink', colour.dark.ink);
  return face;
}

function memberRow(group, member) {
  const remove = h(
    'button',
    { type: 'button', class: 'plain', 'aria-label': `Remove ${member.name} from ${group.name}` },
    'Remove',
  );
  remove.addEventListener('click', async () => {
    note('', false);
    if (!(await confirmDialog(removeMemberText(member, group), 'Remove'))) return;
    const result = await api('DELETE', `/groups/${seg(group.id)}/members/${seg(member.id)}`);
    note(result.ok ? `${member.name} was removed.` : messageFor(result.error), !result.ok);
    await load();
  });
  return h('li', {}, h('span', { class: 'grow' }, member.name, h('br'), h('small', {}, member.email)), remove);
}

function addForm(group) {
  const id = `add-${group.id}`;
  const input = h('input', { type: 'email', id, autocomplete: 'off', required: true });
  const form = h(
    'form',
    { class: 'row' },
    h('div', { class: 'field' }, h('label', { for: id }, `Add a person to ${group.name} by email`), input),
    h('button', { type: 'submit' }, 'Add'),
  );
  form.addEventListener('submit', async (event) => {
    event.preventDefault();
    note('', false);
    const result = await api('POST', `/groups/${seg(group.id)}/members`, { email: input.value.trim() });
    note(result.ok ? 'Added.' : messageFor(result.error), !result.ok);
    await load();
  });
  return form;
}

async function deleteGroup(group) {
  note('', false);
  const result = await api('DELETE', `/groups/${seg(group.id)}`);
  if (!result.ok) return note(messageFor(result.error), true);
  if (groupId) location.assign('/groups.html');
  else {
    note(`${group.name} was deleted.`, false);
    await load();
  }
}
