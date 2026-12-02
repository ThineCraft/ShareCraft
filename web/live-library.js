// A library page that refreshes itself (D142). It holds the library's event stream open while the
// tab is visible, closes it when hidden, and asks `onChanged` to refresh the page when the server
// says something changed. The stream never says what changed: the page asks the normal routes.
//
// - A refresh waits while `isBusy()` (a rename typed, a dialog open, an upload running) and runs
//   once when that ends; the busy check repeats every 250 ms.
// - After a reconnect, and when the tab becomes visible again, the page refreshes once, since
//   events may have been missed. When the server ends the stream for good (signed out, access
//   lost) nothing loops here: a probe of the library answering 401 or 404 ends the retries.
// - When the browser gives up on the stream for good (readyState CLOSED: a 502 or 521 while the
//   server restarts behind a proxy, which EventSource never retries), the stream is dropped and
//   reopened after 5 s, doubling to 60 s, by the same path as becoming visible (one refresh on
//   open). Before each reopen a probe `GET /api/libraries/{id}` runs: 401 or 404 stops the
//   retries (the session or the access is gone). A successful open resets the backoff.
// - `onChanged` never overlaps itself: a change that arrives while it runs makes it run once
//   more after it settles.
// - `updating` events pass through to `onUpdating(on)`.

const BUSY_RECHECK_MS = 250;
const RETRY_FIRST_MS = 5000;
const RETRY_MAX_MS = 60000;
const CLOSED = 2;

export function createLiveLibrary({
  libraryId,
  onChanged,
  onUpdating = () => {},
  isBusy = () => false,
  EventSourceImpl = globalThis.EventSource,
  doc = globalThis.document,
  setTimer = setTimeout,
  clearTimer = clearTimeout,
  fetchImpl = globalThis.fetch,
}) {
  let source = null;
  let stopped = false;
  let pending = false;
  let running = false;
  let timer = null;
  let retryTimer = null;
  let retryDelay = RETRY_FIRST_MS;

  function run() {
    timer = null;
    if (stopped || !pending || running) return;
    if (isBusy()) {
      timer = setTimer(run, BUSY_RECHECK_MS);
      return;
    }
    pending = false;
    running = true;
    let outcome;
    try {
      outcome = Promise.resolve(onChanged());
    } catch {
      outcome = Promise.resolve();
    }
    outcome
      .catch(() => {})
      .then(() => {
        running = false;
        if (!stopped && pending && timer === null) run();
      });
  }

  function want() {
    pending = true;
    if (timer === null) run();
  }

  function open() {
    if (source || stopped || !EventSourceImpl) return;
    const stream = new EventSourceImpl(`/api/libraries/${encodeURIComponent(libraryId)}/events`);
    let reconnecting = false;
    source = stream;
    stream.addEventListener('changed', () => want());
    stream.addEventListener('updating', (event) => {
      let data = null;
      try {
        data = JSON.parse(event.data);
      } catch {
        return;
      }
      onUpdating(data?.on === true);
    });
    stream.addEventListener('error', () => {
      reconnecting = true;
      if (stream.readyState === CLOSED && source === stream) {
        close();
        scheduleReopen();
      }
    });
    stream.addEventListener('open', () => {
      retryDelay = RETRY_FIRST_MS;
      if (!reconnecting) return;
      reconnecting = false;
      want();
    });
  }

  function close() {
    source?.close();
    source = null;
  }

  function cancelRetry() {
    if (retryTimer !== null) clearTimer(retryTimer);
    retryTimer = null;
  }

  // Reopens a stream the browser closed for good, after a backoff and a probe of the library.
  function scheduleReopen() {
    if (stopped || retryTimer !== null || doc.visibilityState !== 'visible') return;
    const delay = retryDelay;
    retryDelay = Math.min(retryDelay * 2, RETRY_MAX_MS);
    retryTimer = setTimer(async () => {
      retryTimer = null;
      if (stopped || source) return;
      try {
        const answer = await fetchImpl(`/api/libraries/${encodeURIComponent(libraryId)}`, {
          credentials: 'same-origin',
          cache: 'no-store',
        });
        if (answer.status === 401 || answer.status === 404) return;
      } catch {}
      if (stopped || source || retryTimer !== null) return;
      visibility();
    }, delay);
  }

  function visibility() {
    if (stopped) return;
    if (doc.visibilityState === 'visible') {
      if (source) return;
      open();
      want();
    } else {
      cancelRetry();
      close();
    }
  }

  doc.addEventListener('visibilitychange', visibility);
  if (doc.visibilityState === 'visible') open();

  return {
    stop() {
      stopped = true;
      pending = false;
      doc.removeEventListener('visibilitychange', visibility);
      cancelRetry();
      close();
      if (timer !== null) clearTimer(timer);
      timer = null;
    },
  };
}

// The glyph beside "Update now" (D151). `start()` begins an update and `end()` ends it, whichever
// signal says so (the click, an `updating` event, the source status). The glyph shows only once the
// update has run for `delay` ms, so a short one never flickers, and "Updating" is announced once
// when it shows. Overlapping starts are one update: the first end ends it.
export function createUpdatingIndicator({ show, hide, announce, setTimer = setTimeout, clearTimer = clearTimeout, delay = 500 }) {
  let active = false;
  let shown = false;
  let timer = null;
  return {
    start() {
      if (active) return;
      active = true;
      timer = setTimer(() => {
        timer = null;
        if (!active) return;
        shown = true;
        show();
        announce('Updating');
      }, delay);
    },
    end() {
      if (!active) return;
      active = false;
      if (timer !== null) clearTimer(timer);
      timer = null;
      if (shown) {
        shown = false;
        hide();
      }
    },
  };
}