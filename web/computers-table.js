// The table of a person's computers (the PCs DriveCraft is signed in on): name, when added, when
// last used, and a Remove button per row that asks first. Shared by the Computers page (one's
// own, `/me/devices`) and an administrator's view of another person (`/users/{id}/devices`).

import { api, confirmDialog, formatDate, h, messageFor, seg, showMessage } from './common.js';
import { removeDeviceText } from './connect-device-view.js';
import { showToast } from './toast.js';

/**
 * Fills `into` with the computers listed at `/api{base}` and keeps it up to date as they are
 * removed. `error` is the paragraph that shows a refusal. `base` is `/me/devices` or
 * `/users/{id}/devices`.
 */
export async function showComputers({ into, base, error }) {
  const result = await api('GET', base);
  if (!result.ok) {
    showMessage(error, messageFor(result.error));
    return;
  }
  draw({ into, base, error, computers: result.data });
}

function draw({ into, base, error, computers }) {
  if (computers.length === 0) {
    into.replaceChildren(
      h('p', { class: 'meta' }, 'No computers yet. DriveCraft appears here once it is signed in on a PC.'),
    );
    return;
  }
  const rows = computers.map((computer) => {
    const remove = h('button', { type: 'button', class: 'plain', 'aria-label': `Remove ${computer.device}` }, 'Remove');
    remove.addEventListener('click', async () => {
      showMessage(error, '');
      if (!(await confirmDialog(removeDeviceText(computer.device), 'Remove'))) return;
      remove.disabled = true;
      const result = await api('DELETE', `${base}/${seg(computer.id)}`);
      // Already gone (removed in another tab) counts as done: the list is simply read again.
      if (!result.ok && result.error !== 'not_found') {
        remove.disabled = false;
        showMessage(error, messageFor(result.error));
        return;
      }
      showToast(`Removed ${computer.device}.`);
      await showComputers({ into, base, error });
    });
    return h(
      'tr',
      {},
      h('td', {}, computer.device),
      h('td', {}, computer.created_at ? formatDate(computer.created_at) : '—'),
      h('td', {}, computer.last_used_at ? formatDate(computer.last_used_at) : 'Never'),
      h('td', {}, remove),
    );
  });
  into.replaceChildren(
    h(
      'div',
      { class: 'scroll' },
      h(
        'table',
        { class: 'banded' },
        h('caption', { class: 'sr' }, 'Computers DriveCraft is signed in on'),
        h(
          'thead',
          {},
          h('tr', {}, h('th', { scope: 'col' }, 'Name'), h('th', { scope: 'col' }, 'Added'), h('th', { scope: 'col' }, 'Last used'), h('th', { scope: 'col' }, h('span', { class: 'sr' }, 'Actions'))),
        ),
        h('tbody', {}, ...rows),
      ),
    ),
  );
}
