// A person's sheet on the People page: opened from their name, it slides in from the side with
// who they are (avatar, address, marks, when they joined and last signed in), what they can be
// done to (the same actions as their row's menu) and their recent activity from the event log,
// with a link to all of it in the Activity log. One sheet, refilled for each person.

import { api, h, messageFor, seg } from './common.js';
import { showComputers } from './computers-table.js';
import { eventSentence, eventTone } from './activity-log-text.js';
import { agoText, lastSeenText, microsoftMark } from './people-view.js';

const dateFormat = new Intl.DateTimeFormat(undefined, { day: 'numeric', month: 'short', year: 'numeric' });
const timeFormat = new Intl.DateTimeFormat(undefined, { day: 'numeric', month: 'short', hour: 'numeric', minute: '2-digit' });

let sheet;

function ensureSheet() {
  if (sheet) return sheet;
  sheet = h('dialog', { class: 'side-sheet', id: 'person-sheet', 'aria-labelledby': 'person-sheet-name' });
  sheet.addEventListener('click', (event) => {
    // A click on the backdrop (the dialog itself, outside its content) closes it.
    if (event.target === sheet) sheet.close();
  });
  document.body.append(sheet);
  return sheet;
}

/**
 * Opens the sheet for `person`. `avatar` is their avatar element, `actions` the buttons to offer
 * (each `{ label, run, danger }`), `me` the signed-in administrator.
 */
export async function openPersonSheet({ person, avatar, actions = [], me }) {
  const dialog = ensureSheet();
  const name = person.name || person.email;
  const close = h('button', { type: 'button', class: 'plain sheet-close', 'aria-label': 'Close' }, '✕');
  close.addEventListener('click', () => dialog.close());
  const marks = h('p', { class: 'person-marks sheet-marks' },
    person.id === me?.id ? h('small', { class: 'mark' }, 'You') : null,
    person.is_admin ? h('small', { class: 'mark own' }, 'Administrator') : null,
    person.disabled ? h('small', { class: 'mark warn' }, 'Disabled') : null,
    microsoftMark(person) ? h('small', { class: 'mark' }, microsoftMark(person)) : null);
  const facts = h('dl', { class: 'facts' },
    h('dt', {}, 'Email'), h('dd', {}, person.email),
    h('dt', {}, 'Joined'), h('dd', {}, person.created_at ? dateFormat.format(new Date(person.created_at)) : '—'),
    h('dt', {}, 'Last sign-in'), h('dd', {}, person.last_sign_in ? `${timeFormat.format(new Date(person.last_sign_in))} (${agoText(person.last_sign_in)})` : 'Never'),
    h('dt', {}, 'Signed in now'), h('dd', {}, !person.sessions ? 'Nowhere' : `On ${person.sessions} ${person.sessions === 1 ? 'device or browser' : 'devices or browsers'}`));
  const buttons = h('div', { class: 'row sheet-actions' }, ...actions.map((action) => {
    const button = h('button', { type: 'button', class: action.danger ? 'danger' : 'plain' }, action.label);
    button.addEventListener('click', () => {
      dialog.close();
      action.run();
    });
    return button;
  }));
  const activity = h('ol', { class: 'sheet-activity', 'aria-busy': 'true' }, h('li', { class: 'meta' }, 'Loading…'));
  // The PCs DriveCraft is signed in on as this person; an administrator may remove any of them.
  const computers = h('div', { class: 'sheet-computers' });
  const computersError = h('p', { role: 'alert', class: 'msg' });
  showComputers({ into: computers, base: `/users/${seg(person.id)}/devices`, error: computersError });
  const more = h('a', { href: `/activity-log.html?person=${encodeURIComponent(person.id)}&days=` }, 'All of their activity');
  dialog.replaceChildren(
    h('header', { class: 'sheet-head' }, avatar, h('div', { class: 'sheet-title' },
      h('h2', { id: 'person-sheet-name' }, name), h('p', { class: 'meta' }, lastSeenText(person))), close),
    marks,
    facts,
    buttons,
    h('h3', {}, 'Computers'),
    computers,
    computersError,
    h('h3', {}, 'Recent activity'),
    activity,
    h('p', {}, more),
  );
  if (!dialog.open) dialog.showModal();
  close.focus();

  const result = await api('GET', `/admin/events?person=${encodeURIComponent(person.id)}&limit=12`);
  activity.removeAttribute('aria-busy');
  if (!result.ok) {
    activity.replaceChildren(h('li', { class: 'msg' }, messageFor(result.error)));
    return;
  }
  const events = result.data.events;
  activity.replaceChildren(...(events.length === 0
    ? [h('li', { class: 'meta' }, 'Nothing recorded yet.')]
    : events.map((event) => h('li', { class: `sheet-event${eventTone(event.kind) ? ` ${eventTone(event.kind)}` : ''}` },
      h('span', {}, eventSentence(event)),
      h('time', { datetime: event.at, class: 'meta' }, agoText(event.at))))));
}
