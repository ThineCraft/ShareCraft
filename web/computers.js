// Computers: the PCs DriveCraft is signed in on as the signed-in person, with Remove for each.
// The table itself is shared with an administrator's view of someone else (computers-table.js).

import { organisationChrome, requireMe, setupTopbar } from './common.js';
import { showComputers } from './computers-table.js';
import { settleAll } from './skeleton.js';

const $ = (id) => document.getElementById(id);

try {
  const me = await requireMe();
  setupTopbar(me, $('error'));
  await organisationChrome();
  await showComputers({ into: $('computers'), base: '/me/devices', error: $('error') });
} catch (err) {
  $('status').textContent = err.message;
}
settleAll();
