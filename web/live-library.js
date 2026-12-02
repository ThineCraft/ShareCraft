// A library page that refreshes itself (D142). It holds the library's event stream open while the
// tab is visible, closes it when hidden, and asks `onChanged` to refresh the page when the server
// says something changed. The stream never says what changed: the page asks the normal routes.
//
// - A refresh waits while `isBusy()` (a rename typed, a dialog open, an upload running) and runs
//   once when that ends; the busy check repeats every 250 ms.
// - After a reconnect, and when the tab becomes visible again, the page refreshes once, since
//   events may have been missed. When the server ends the stream for good (signed out, access
//   lost) nothing loops here: EventSource's own reconnect is refused and the next `open`, if it
//   ever comes, refreshes once.
// - `updating` events pass through to `onUpdating(on)`.

const BUSY_RECHECK_MS = 250;

export function createLiveLibrary({
  libraryId,
  onChanged,
  onUpdating = () => {},
  isBusy = () => false,
  EventSourceImpl = globalThis.EventSource,
  doc = globalThis.document,
  setTimer = setTimeout,
  clearTimer = clearTimeout,
}) {
  let source = null;
  let stopped = false;
  let pending = false;
  let timer = null;

  function run() {
    timer = null;
    if (stopped || !pending) return;
    if (isBusy()) {
      timer = setTimer(run, BUSY_RECHECK_MS);
      return;
    }
    pending = false;
    try {
      Promise.resolve(onChanged()).catch(() => {});
    } catch {}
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
    });
    stream.addEventListener('open', () => {
      if (!reconnecting) return;
      reconnecting = false;
      want();
    });
  }

  function close() {
    source?.close();
    source = null;
  }

  function visibility() {
    if (stopped) return;
    if (doc.visibilityState === 'visible') {
      if (source) return;
      open();
      want();
    } else {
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