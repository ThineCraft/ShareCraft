// Access requests (requests.html): the line above the list, its order and which requests have
// waited long. Pure and tested: `requestsSummary`, `requestsInOrder`, `waitedLong`.

/** A request waiting this many days or more is marked as waiting a while. */
export const LONG_WAIT_DAYS = 3;

const DAY = 86400000;

/** Whole days `request` has waited at `now`. */
export function waitedDays(request, now = Date.now()) {
  const at = Date.parse(request?.created_at ?? '');
  return Number.isNaN(at) ? 0 : Math.max(0, Math.floor((now - at) / DAY));
}

/** True when `request` has waited `LONG_WAIT_DAYS` or more. */
export function waitedLong(request, now = Date.now()) {
  return waitedDays(request, now) >= LONG_WAIT_DAYS;
}

/** The requests, the longest-waiting first (ties by the requester's name). */
export function requestsInOrder(requests) {
  return [...(Array.isArray(requests) ? requests : [])].sort((a, b) =>
    String(a.created_at ?? '').localeCompare(String(b.created_at ?? ''))
      || String(a.requester?.name ?? '').localeCompare(String(b.requester?.name ?? '')));
}

/**
 * The line above the list: "3 requests from 2 people; 1 has waited 3 days or more (the
 * longest, 6 days)", or '' when there are none.
 */
export function requestsSummary(requests, now = Date.now()) {
  const list = Array.isArray(requests) ? requests : [];
  if (list.length === 0) return '';
  const people = new Set(list.map((r) => r.requester?.id ?? r.requester?.name)).size;
  const long = list.filter((r) => waitedLong(r, now));
  const most = Math.max(...list.map((r) => waitedDays(r, now)));
  const head = `${list.length === 1 ? '1 request' : `${list.length} requests`} from ${people === 1 ? '1 person' : `${people} people`}`;
  if (long.length === 0) return `${head}.`;
  return `${head}; ${long.length === 1 ? '1 has' : `${long.length} have`} waited ${LONG_WAIT_DAYS} days or more (the longest, ${most} days).`;
}