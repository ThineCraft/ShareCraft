// Connected libraries (storage.html): every library kept in step with outside storage, across
// all sites, read from GET /api/admin/sources. This module says how each one is doing in plain
// words and sums them up. Pure and tested: `KINDS`, `sourceHealth`, `storageSummary`.

/** The kinds of outside storage, in the order shown. */
export const KINDS = Object.freeze([
  { key: 'share', label: 'File share', short: 'Share' },
  { key: 's3', label: 'S3 storage', short: 'S3' },
  { key: 'sharepoint', label: 'SharePoint', short: 'SharePoint' },
  { key: 'github', label: 'GitHub', short: 'GitHub' },
]);

/** The kind named `key`, or a plain stand-in. */
export function kindOf(key) {
  return KINDS.find((kind) => kind.key === key) ?? { key, label: String(key), short: String(key) };
}

const plural = (n, one, many) => `${n} ${n === 1 ? one : many}`;

/** A time as "14:05" on the same day, else a short date and time. */
function when(iso, now) {
  const at = new Date(iso);
  if (Number.isNaN(at.getTime())) return '';
  const same = new Date(now).toDateString() === at.toDateString();
  return same
    ? at.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' })
    : at.toLocaleString(undefined, { day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit' });
}

/**
 * How a connected library is doing: `{ tone, label, detail }`, `tone` one of 'stop' (it needs
 * someone), 'warn' (it will sort itself out, or works only partly), 'info' (in progress or
 * paused) and 'ok'. The worst thing wins: a refused connection, then a failed sync, then
 * changes that could not be written, then the rest.
 */
export function sourceHealth(row, now = Date.now()) {
  const r = row ?? {};
  if (r.site?.archived) return { tone: 'info', label: 'Paused', detail: 'Its site is archived, so it is not synced.' };
  if (r.state === 'not_connected') {
    return { tone: 'stop', label: 'Not connected', detail: r.last_error || 'The storage no longer accepts this connection. Change the connection to fix it.' };
  }
  if (r.state === 'failed') {
    const retry = r.retry_at ? ` Tries again at ${when(r.retry_at, now)}.` : '';
    return { tone: 'stop', label: 'Sync failed', detail: `${r.last_error || 'The last sync did not finish.'}${retry}` };
  }
  if (Number(r.writes_failed) > 0) {
    return { tone: 'stop', label: 'Changes not saved', detail: `${plural(Number(r.writes_failed), 'change', 'changes')} could not be written to the storage.` };
  }
  if (r.state === 'rate_limited') {
    return { tone: 'warn', label: 'Waiting', detail: `The storage asked ShareCraft to slow down.${r.retry_at ? ` Tries again at ${when(r.retry_at, now)}.` : ''}` };
  }
  if (r.write_state === 'away') return { tone: 'warn', label: 'Unreachable', detail: r.write_error || 'The storage cannot be reached; changes wait until it can.' };
  if (r.write_state === 'blocked') return { tone: 'warn', label: 'Read-only for now', detail: r.write_error || 'The storage does not accept changes at the moment.' };
  if (r.state === 'connecting') return { tone: 'info', label: 'Connecting', detail: 'Not read yet.' };
  if (r.state === 'syncing') return { tone: 'info', label: 'Syncing', detail: 'Reading the storage now.' };
  const synced = r.last_synced_at ? `Last in step at ${when(r.last_synced_at, now)}.` : '';
  const waiting = Number(r.writes_pending) > 0 ? ` ${plural(Number(r.writes_pending), 'change is', 'changes are')} on the way.` : '';
  return { tone: 'ok', label: 'In step', detail: `${synced}${waiting}`.trim() };
}

/**
 * The figures above the list: `{ total, bytes, files, problems, attention, writes, byKind:
 * { share: n, … } }`; `problems` counts 'stop', `attention` counts 'warn'.
 */
export function storageSummary(rows, now = Date.now()) {
  const list = Array.isArray(rows) ? rows : [];
  const byKind = Object.fromEntries(KINDS.map((kind) => [kind.key, 0]));
  let bytes = 0;
  let files = 0;
  let problems = 0;
  let attention = 0;
  let writes = 0;
  for (const row of list) {
    byKind[row.kind] = (byKind[row.kind] ?? 0) + 1;
    bytes += Number(row.bytes) || 0;
    files += Number(row.files) || 0;
    writes += Number(row.writes_pending) || 0;
    const { tone } = sourceHealth(row, now);
    if (tone === 'stop') problems += 1;
    if (tone === 'warn') attention += 1;
  }
  return { total: list.length, bytes, files, problems, attention, writes, byKind };
}
