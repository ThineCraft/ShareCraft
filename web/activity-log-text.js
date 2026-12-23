// The Activity log's words: the filters (each a set of event-kind prefixes the server matches)
// and a plain sentence for each event. Pure and tested.

/** The filters, in the order shown. `kinds` are prefixes; an empty list is everything. */
export const ACTIVITY_FILTERS = Object.freeze([
  { key: 'all', label: 'Everything', kinds: [] },
  { key: 'sign_in', label: 'Sign-ins', kinds: ['session.', 'sign_in.'] },
  { key: 'people', label: 'People and groups', kinds: ['user.', 'account.', 'group.'] },
  { key: 'access', label: 'Sharing and access', kinds: ['access.', 'link.', 'request.', 'inheritance.'] },
  { key: 'content', label: 'Files and folders', kinds: ['node.', 'document.', 'upload.', 'content.'] },
  { key: 'lists', label: 'Lists', kinds: ['list.'] },
  { key: 'sites', label: 'Sites', kinds: ['site.', 'hub.', 'navigation.', 'template.', 'quota.', 'library.', 'tree.'] },
  { key: 'settings', label: 'Settings and brand', kinds: ['setting.', 'settings.', 'brand.', 'role.', 'graph_setup_client.'] },
  { key: 'storage', label: 'Connected storage', kinds: ['source.', 'sharepoint.'] },
]);

/** The filter named `key`, or Everything. */
export function filterOf(key) {
  return ACTIVITY_FILTERS.find((filter) => filter.key === key) ?? ACTIVITY_FILTERS[0];
}

const who = (party, fallback) => (party?.name ? party.name : fallback);

/** What the node an event is about is called: "“Budget.xlsx”", or '' for none. */
function nodeText(event) {
  return event.node?.name ? `“${event.node.name}”` : '';
}

/** The title a list-item event names: "“PO-1042”", or 'an item' when the item had none. */
function itemTitle(detail) {
  return detail?.title ? `“${detail.title}”` : 'an item';
}

/** A computer a person connected for sync: "the computer “Ann's laptop”", or 'a computer' (`article`
 * false: "computer “Ann's laptop”", or 'computer', for a sentence that supplies its own article). */
function deviceText(detail, article = true) {
  const name = detail?.device ? ` “${detail.device}”` : '';
  if (!article) return `computer${name}`;
  return name ? `the computer${name}` : 'a computer';
}

/**
 * A plain sentence for `event` ({ kind, actor, subject, node, detail }): who did what, to whom or
 * to which item. Kinds without their own sentence say what happened in words made from the kind.
 */
export function eventSentence(event) {
  const actor = who(event.actor, 'ShareCraft');
  const subject = who(event.subject, 'an account');
  const node = nodeText(event);
  const detail = event.detail ?? {};
  switch (event.kind) {
    case 'session.started':
      return `${subject} signed in`;
    case 'session.ended':
      return `${subject} signed out`;
    case 'sign_in.failed':
      return detail.reason === 'disabled'
        ? `${subject} tried to sign in, but the account is disabled`
        : `A sign-in as ${subject} was refused: wrong password`;
    case 'sign_in.locked':
      return detail.by === 'address'
        ? `Sign-ins from ${detail.address ?? 'an address'} were locked for a while after too many failures`
        : `Sign-ins as ${subject} were locked for a while after too many failures`;
    case 'user.created':
      // Nobody added an account that signing in with Microsoft made.
      return detail.via === 'microsoft'
        ? `${subject} was added by signing in with Microsoft`
        : `${actor} added ${subject}${detail.is_admin ? ' as an administrator' : ''}`;
    case 'sign_in.microsoft':
      return `${subject} signed in with Microsoft${MICROSOFT_ACCOUNT_WORDS[detail.account] ?? ''}`;
    case 'sign_in.microsoft_refused':
      return `A Microsoft sign-in from ${detail.address ?? 'an address'} was refused: ${MICROSOFT_REFUSAL_WORDS[detail.reason] ?? MICROSOFT_REFUSAL_WORDS.failed}`;
    case 'account.microsoft_linked':
      return `${subject}’s account was connected to Microsoft`;
    case 'account.microsoft_unlinked':
      return `${actor} removed the Microsoft link of ${subject}`;
    case 'account.microsoft_connect_next':
      return detail.on
        ? `${actor} set ${subject} to connect at the next Microsoft sign-in`
        : `${actor} stopped ${subject} connecting at the next Microsoft sign-in`;
    case 'account.microsoft_details_changed':
      return microsoftDetailsText(subject, detail);
    case 'settings.microsoft_signin':
      return `${actor} changed the Microsoft sign-in settings (sign-in ${detail.enabled ? 'on' : 'off'})`;
    case 'user.disabled':
      return `${actor} disabled ${subject}`;
    case 'user.enabled':
      return `${actor} enabled ${subject}`;
    case 'user.admin_granted':
      return `${actor} made ${subject} an administrator`;
    case 'user.admin_revoked':
      return `${actor} removed ${subject} as an administrator`;
    case 'user.renamed':
      return `${actor} changed the details of ${subject}`;
    case 'user.password_set':
      return `${actor} set a new password for ${subject}`;
    case 'user.signed_out':
      return `${actor} signed ${subject} out everywhere`;
    case 'device.added':
      return `${actor} connected ${deviceText(detail)}`;
    case 'device.removed':
      // The person's own computer, or an administrator removing someone else's.
      return event.actor?.id && event.subject?.id && event.actor.id !== event.subject.id
        ? `${actor} removed ${subject}’s ${deviceText(detail, false)}`
        : `${actor} removed their ${deviceText(detail, false)}`;
    case 'group.member_added':
      return `${actor} added ${subject} to a group`;
    case 'group.member_removed':
      return `${actor} removed ${subject} from a group`;
    case 'site.deleted':
      return `${actor} deleted the site ${node}`.trim();
    case 'site.restored':
      return `${actor} restored the site ${node}`.trim();
    case 'site.purged':
      return `${actor} purged a deleted site for good`;
    case 'setting.changed':
      return `${actor} changed ${settingName(detail.key)}`;
    case 'link.created':
      return `${actor} made a link to ${node || 'an item'}`;
    case 'link.revoked':
      return `${actor} revoked a link to ${node || 'an item'}`;
    case 'access.granted':
      return `${actor} gave ${detail.principal_name ?? 'someone'} access to ${node || 'an item'}`;
    case 'access.revoked':
      return `${actor} took away access to ${node || 'an item'}`;
    case 'request.created':
      return `${actor} asked for access to ${node || 'an item'}`;
    case 'request.approved':
      return `${actor} approved a request for access to ${node || 'an item'}`;
    case 'request.declined':
      return `${actor} declined a request for access to ${node || 'an item'}`;
    case 'node.created':
      return `${actor} created ${node || 'an item'}`;
    case 'node.renamed':
      return `${actor} renamed ${detail.from ? `“${detail.from}” to ` : ''}${node || 'an item'}`;
    case 'node.moved':
      return `${actor} moved ${node || 'an item'}`;
    case 'node.binned':
      return `${actor} put ${node || 'an item'} in the recycle bin`;
    case 'node.restored':
      return `${actor} restored ${node || 'an item'} from the recycle bin`;
    case 'node.purged':
      return `${actor} deleted ${node || 'an item'} for good`;
    case 'list.item.deleted':
      return `${actor} put ${itemTitle(detail)} of ${node || 'a list'} in the recycle bin`;
    case 'list.item.restored':
      return `${actor} restored ${itemTitle(detail)} of ${node || 'a list'} from the recycle bin`;
    case 'list.item.purged':
      return `${actor} deleted an item of ${node || 'a list'} for good`;
    case 'list.views.changed':
      return `${actor} changed the shared views of ${node || 'a list'} (${detail.views ?? 0} ${detail.views === 1 ? 'view' : 'views'})`;
    case 'upload.completed':
      return `${actor} uploaded ${node || 'a file'}`;
    case 'content.released':
      return `${actor} released content from the quarantine`;
    case 'content.deleted':
      return `${actor} deleted quarantined content`;
    case 'content.scanned':
      return `The scanner checked a file: ${detail.result ?? detail.state ?? 'done'}`;
    case 'source.connected':
      return `${actor} connected ${node || 'a library'} to ${STORAGE_WORDS[detail.kind] ?? (detail.repository ? `GitHub (${detail.repository})` : 'outside storage')}`;
    case 'source.changed':
      return `${actor} changed the connection of ${node || 'a library'}${Array.isArray(detail.fields) && detail.fields.length ? ` (${detail.fields.map((f) => String(f).replace(/_/g, ' ')).join(', ')})` : ''}`;
    case 'source.disconnected':
      return `${actor} disconnected ${node || 'a library'} from its storage`;
    case 'source.synced':
      return `${node || 'A library'} was brought in step with its storage: ${syncCounts(detail)}`;
    case 'source.failed':
      return `A sync of ${node || 'a library'} failed${detail.reason ? `: ${String(detail.reason).replace(/\.$/, '')}` : ''}`;
    case 'source.content_changed':
      return `A file of ${node || 'a library'} changed in its storage${detail.path ? `: ${detail.path}` : ''}`;
    case 'source.escape_refused':
      return `ShareCraft would not follow a link out of the folder of ${node || 'a library'}${detail.path ? ` (${detail.path})` : ''}`;
    case 'source.probe_left':
      return `A test file${detail.name ? ` (${detail.name})` : ''} could not be removed from the storage of ${node || 'a library'}`;
    case 'source.moved':
      return `${actor} moved ${detail.objects ? `${detail.objects} ${detail.objects === 1 ? 'object' : 'objects'}` : 'items'} in the storage of ${node || 'a library'}`;
    case 'source.held':
      return `${actor} put an item of ${node || 'a library'} in the recycle bin; its storage copy is kept until the bin is emptied`;
    case 'source.unheld':
      return `${actor} restored an item of ${node || 'a library'} to its storage`;
    case 'source.write_discarded':
      return `${actor} discarded ${Number(detail.count) > 1 ? `${detail.count} changes` : 'a change'} waiting to be written to ${node || 'a library'}`;
    case 'sharepoint.away':
      return `ShareCraft could not write to SharePoint for ${node || 'a library'}: ${AWAY_WORDS[detail.reason] ?? 'SharePoint refused'}`;
    case 'sharepoint.back':
      return `ShareCraft can write to SharePoint for ${node || 'a library'} again`;
    case 'sharepoint.write_failed':
      return `A change to ${node || 'a library'} could not be written to SharePoint`;
    case 'sharepoint.covered':
      return `ShareCraft kept the SharePoint copy of a file in ${node || 'a library'} before replacing it`;
    case 'sharepoint.restricted':
      return `An item of ${node || 'a library'} has SharePoint permissions of its own, so it is not shown`;
    case 'sharepoint.recreated':
      return `ShareCraft made an item of ${node || 'a library'} again in SharePoint`;
    case 'sharepoint.renamed_numbered':
      return `A file saved to ${node || 'a library'} took a numbered name in SharePoint, as its name was taken`;
    case 'sharepoint.version_restored':
      return `${actor} restored an earlier SharePoint version in ${node || 'a library'}`;    default: {
      const words = String(event.kind ?? '').replace(/[._]/g, ' ').trim();
      return `${actor}: ${words}${node ? ` (${node})` : ''}`;
    }
  }
}

/** What Microsoft's name and email did to an account (account.microsoft_details_changed). */
function microsoftDetailsText(subject, detail) {
  const changed = Array.isArray(detail.changed) ? detail.changed : [];
  if (changed.length === 0) {
    return `${subject} kept their email address, as another account has the one Microsoft gives`;
  }
  const kept = detail.email_kept ? '; their email address stayed, as another account has the new one' : '';
  return `Microsoft changed the ${changed.join(' and ')} of ${subject}${kept}`;
}

/** How a Microsoft sign-in came by the account (sign_in.microsoft), after the sentence. */
const MICROSOFT_ACCOUNT_WORDS = { created: ' for the first time', linked: ', connecting their account' };

/** Why a Microsoft sign-in was refused (sign_in.microsoft_refused), in words. */
const MICROSOFT_REFUSAL_WORDS = {
  not_allowed: 'not allowed to use this ShareCraft',
  expired: 'it took too long',
  account_exists: 'an account with that email already exists',
  disabled: 'the account is disabled',
  failed: 'it did not work',
};

/** The kinds of outside storage a library connects to, in words. */
const STORAGE_WORDS = { share: 'a file share', s3: 'S3 storage', sharepoint: 'SharePoint', github: 'GitHub' };

/** Why SharePoint stopped taking changes (sharepoint.away), in words. */
const AWAY_WORDS = {
  unreachable: 'SharePoint could not be reached',
  throttled: 'SharePoint asked it to slow down',
  sign_in: 'its sign-in to Microsoft 365 no longer works',
  forbidden: 'it is not allowed to write there',
  check_out: 'the library makes people check files out',
  approval: 'the library needs changes approved',
  minor_versions: 'the library keeps draft versions',
  required_columns: 'the library has required columns',
};

/** What a sync brought in, in words: "2 added, 1 changed" or "nothing changed". */
export function syncCounts(detail) {
  const d = detail ?? {};
  const parts = [['added', 'added'], ['changed', 'changed'], ['removed', 'removed'], ['moved', 'moved']]
    .filter(([key]) => Number(d[key]) > 0)
    .map(([key, word]) => `${d[key]} ${word}`);
  if (Number(d.hidden) > 0) parts.push(`${d.hidden} left out`);
  return parts.length ? parts.join(', ') : 'nothing changed';
}

const SETTING_NAMES = {
  anyone_links: 'whether links for anyone are allowed',
  anyone_link_max_days: 'the longest a link for anyone may last',
  desktop_sync: 'whether desktop sync (DriveCraft) is allowed',
  desktop_installer_url: 'where the desktop apps installer is downloaded from',
  blocked_file_types: 'the blocked file types',
  scanner_url: 'the malware scanner',
  default_language: 'the default language',
  default_time_zone: 'the default time zone',
  global_navigation: 'the global navigation',
};

/** A setting's key in words: "the blocked file types"; "a setting" for none. */
export function settingName(key) {
  if (!key) return 'a setting';
  return SETTING_NAMES[key] ?? `the setting “${String(key).replace(/_/g, ' ')}”`;
}

/** Which tone the log marks an event with: 'stop' for lock-outs, 'warn' for refusals, else ''. */
export function eventTone(kind) {
  if (kind === 'sign_in.locked' || kind === 'content.deleted' || kind === 'site.purged') return 'stop';
  if (kind === 'sign_in.failed' || kind === 'sign_in.microsoft_refused' || kind === 'user.disabled' || kind === 'user.admin_revoked') return 'warn';
  if (kind === 'source.failed' || kind === 'sharepoint.write_failed' || kind === 'source.probe_left') return 'stop';
  if (kind === 'sharepoint.away' || kind === 'source.escape_refused' || kind === 'source.write_discarded') return 'warn';
  return '';
}

/** The events as CSV (UTF-8, CRLF): time, kind, who, about, item, sentence. Cells are quoted. */
export function eventsCsv(events) {
  const cell = (value) => {
    let text = String(value ?? '');
    if (/^[=+\-@\t\r]/.test(text)) text = `'${text}`; // never a formula in a spreadsheet
    return `"${text.replace(/"/g, '""')}"`;
  };
  const rows = [['Time', 'Kind', 'By', 'About', 'Item', 'What happened']];
  for (const event of events) {
    rows.push([event.at, event.kind, event.actor?.name ?? '', event.subject?.name ?? '', event.node?.name ?? '', eventSentence(event)]);
  }
  return rows.map((row) => row.map(cell).join(',')).join('\r\n') + '\r\n';
}

/** The local calendar day of `date` as "YYYY-MM-DD". */
function localDay(date) {
  return `${date.getFullYear()}-${String(date.getMonth() + 1).padStart(2, '0')}-${String(date.getDate()).padStart(2, '0')}`;
}

/**
 * The events in runs of one local day each, newest first as they came: `[{ day, heading,
 * events }]`, the heading "Today", "Yesterday" or the date written out in `language`.
 */
export function groupByDay(events, now = new Date(), language = undefined) {
  const today = localDay(now);
  const yesterday = localDay(new Date(now.getFullYear(), now.getMonth(), now.getDate() - 1));
  const groups = [];
  for (const event of events) {
    const date = new Date(event.at);
    const day = Number.isNaN(date.getTime()) ? 'unknown' : localDay(date);
    let group = groups[groups.length - 1];
    if (!group || group.day !== day) {
      const heading = day === today ? 'Today' : day === yesterday ? 'Yesterday' : day === 'unknown' ? 'Unknown day'
        : new Intl.DateTimeFormat(language, { weekday: 'long', day: 'numeric', month: 'long', year: 'numeric' }).format(date);
      group = { day, heading, events: [] };
      groups.push(group);
    }
    group.events.push(event);
  }
  return groups;
}

/** The query string the page asks the server with, from its own state. */
export function eventsQuery({ filter, person, days, before, after, limit = 50 }) {
  const params = new URLSearchParams();
  const kinds = filterOf(filter).kinds;
  if (kinds.length > 0) params.set('kinds', kinds.join(','));
  if (person) params.set('person', person);
  if (days) params.set('days', String(days));
  if (before) params.set('before', String(before));
  if (after) params.set('after', String(after));
  params.set('limit', String(limit));
  return params.toString();
}

/** "old_value" or "oldValue" as "Old value". */
export function fieldLabel(key) {
  const words = String(key ?? '').replace(/([a-z0-9])([A-Z])/g, '$1 $2').replace(/[_.-]+/g, ' ').trim().toLowerCase();
  return words ? words[0].toUpperCase() + words.slice(1) : '';
}

/** A detail value in words: yes/no, lists joined, nested objects as compact JSON, none as "none". */
export function fieldValue(value) {
  if (value === null || value === undefined || value === '') return 'none';
  if (typeof value === 'boolean') return value ? 'yes' : 'no';
  if (Array.isArray(value)) return value.length === 0 ? 'none' : value.map(fieldValue).join(', ');
  if (typeof value === 'object') return JSON.stringify(value);
  return String(value);
}

/**
 * What an event's expanded view lists, `[{ label, value }]`: when exactly (`when`, already in
 * words), each field of its detail in order, then the event's number and kind.
 */
export function eventFacts(event, when = '') {
  const facts = [];
  if (when) facts.push({ label: 'When', value: when });
  const detail = event?.detail;
  if (detail && typeof detail === 'object' && !Array.isArray(detail)) {
    for (const [key, value] of Object.entries(detail)) facts.push({ label: fieldLabel(key), value: fieldValue(value) });
  } else if (detail !== null && detail !== undefined) {
    facts.push({ label: 'Detail', value: fieldValue(detail) });
  }
  if (event?.node?.name) facts.push({ label: event.node.kind === 'site' ? 'Site' : 'Item', value: event.node.name });
  facts.push({ label: 'Event', value: `#${event?.id ?? '?'} (${event?.kind ?? 'unknown'})` });
  return facts;
}

/** The Connected libraries sheet for a connected-storage event's library, or null for others. */
export function storageLink(event) {
  const kind = String(event?.kind ?? '');
  if (!(kind.startsWith('source.') || kind.startsWith('sharepoint.')) || !event.node?.id) return null;
  return `/storage.html?library=${encodeURIComponent(event.node.id)}`;
}
