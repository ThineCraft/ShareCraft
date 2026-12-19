// Who last changed each organisation setting, and when: a line under each heading of Sharing
// settings ("Last changed by Ann Tester 3 days ago · History"), from the event log's
// setting.changed events. Pure and tested: `lastChanges`, `changedLine`.

import { agoText } from './people-view.js';

/** The headings of Sharing settings and the setting keys under each. */
export const SETTING_SECTIONS = Object.freeze([
  { heading: 'sharing-heading', keys: ['anyone_links', 'anyone_link_max_days', 'desktop_sync', 'desktop_installer_url'] },
  { heading: 'regional-heading', keys: ['default_language', 'default_time_zone'] },
  { heading: 'files-heading', keys: ['blocked_file_types'] },
  { heading: 'scanner-heading', keys: ['scanner_url', 'scanner_timeout_seconds', 'scanner_max_bytes', 'scanner_unavailable', 'scanner_too_large'] },
  { heading: 'global-heading', keys: ['global_navigation'] },
]);

/**
 * The newest change of each setting key among `events` (any order): Map key → `{ who, at }`,
 * `who` the person's name (or email, or "someone").
 */
export function lastChanges(events) {
  const latest = new Map();
  for (const event of Array.isArray(events) ? events : []) {
    const key = event?.detail?.key;
    if (event?.kind !== 'setting.changed' || !key) continue;
    const known = latest.get(key);
    if (known && Date.parse(known.at) >= Date.parse(event.at)) continue;
    latest.set(key, { who: event.actor?.name || event.actor?.email || 'someone', at: event.at });
  }
  return latest;
}

/** The newest change among `keys` in words: "Last changed by Ann 3 days ago", or '' for never. */
export function changedLine(changes, keys, now = Date.now()) {
  let newest = null;
  for (const key of keys) {
    const change = changes.get(key);
    if (change && (!newest || Date.parse(change.at) > Date.parse(newest.at))) newest = change;
  }
  if (!newest) return '';
  const ago = agoText(newest.at, now);
  return `Last changed by ${newest.who}${ago ? ` ${ago}` : ''}`;
}
