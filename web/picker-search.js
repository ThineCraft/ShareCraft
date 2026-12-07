const DEFAULT_DEBOUNCE_MS = 200;

export function createPickerSearch({
  find,
  draw,
  delay = DEFAULT_DEBOUNCE_MS,
  setTimer = setTimeout,
  clearTimer = clearTimeout,
}) {
  let latestRequest = 0;
  let timer = null;

  async function request(query, requestId) {
    const matches = await find(query);
    if (requestId === latestRequest) draw(matches);
  }

  function cancelTimer() {
    if (timer === null) return;
    clearTimer(timer);
    timer = null;
  }

  function now(query) {
    const requestId = ++latestRequest;
    cancelTimer();
    return request(query, requestId);
  }

  function debounce(query) {
    const requestId = ++latestRequest;
    cancelTimer();
    timer = setTimer(() => {
      timer = null;
      return request(query, requestId);
    }, delay);
  }

  function cancel() {
    latestRequest += 1;
    cancelTimer();
  }

  return { now, debounce, cancel };
}
