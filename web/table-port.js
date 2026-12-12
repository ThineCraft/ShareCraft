// The page's link to the Rust client: events go in, updates come out. This is the one place that
// sends events, so it is the one place that gives each event its identifier, and the one place
// that finishes an open cell before anything else happens. Events are handled one at a time, in
// the order they were sent; an event sent while another is being handled waits its turn.
//
// `client` is the WebAssembly `TableClient`. `source` is `listSource` from list-source.js.
// `draw(screen)` draws a screen. `unfinished()` returns `{ row, column, value }` for a cell that
// is open and not being saved, with the value as typed, or `null`. `hooks` holds the parts that
// show things: `ask(question)` resolves to whether the person agreed, `say(text)`, `focus(target)`,
// `highlight(row)`, and `remember(view)` when a later task needs it. A missing hook does nothing.

/**
 * Returns `{ send(event), busy() }`. `send` queues an event; `busy()` says whether a request is out
 * or a cell has unfinished text, which is what leaving the page would lose.
 */
export function createPort({
  client,
  source,
  draw,
  unfinished = () => null,
  hooks = {},
  newId = () => globalThis.crypto.randomUUID(),
  setTimer = globalThis.setTimeout,
  clearTimer = globalThis.clearTimeout,
}) {
  const queue = [];
  let running = false;
  let outstanding = 0;
  let saveTimer = null;

  const stamp = (event) => ({ ...event, new_id: newId() });

  function send(event) {
    queue.push(stamp(event));
    drain();
  }

  // Handles what is queued, one event after another. Nothing here is awaited, so an event that
  // arrives meanwhile is only queued and runs when the current one is done.
  function drain() {
    if (running) return;
    running = true;
    try {
      while (queue.length > 0) {
        const event = queue.shift();
        const open = unfinished();
        if (open && leavesCell(event, open)) {
          apply(stamp({ event: 'finish_cell', value: open.value, by: 'leave' }));
        }
        apply(event);
      }
    } finally {
      running = false;
    }
  }

  function apply(event) {
    const update = JSON.parse(client.handle(JSON.stringify(event)));
    if (update.screen) draw(update.screen);
    for (const effect of update.effects ?? []) run(effect);
  }

  function run(effect) {
    switch (effect.effect) {
      case 'send':
        sendRequest(effect);
        break;
      case 'start_save_timer':
        stopSaveTimer();
        saveTimer = setTimer(() => {
          saveTimer = null;
          send({ event: 'save_timer' });
        }, effect.ms);
        break;
      case 'stop_save_timer':
        stopSaveTimer();
        break;
      case 'ask':
        askQuestion(effect.question);
        break;
      case 'focus':
        hooks.focus?.(effect.target);
        break;
      case 'say':
        hooks.say?.(effect.text);
        break;
      case 'highlight':
        hooks.highlight?.(effect.row);
        break;
      case 'remember':
        hooks.remember?.(effect.view);
        break;
      default:
        // An effect this build does not know is left alone.
        break;
    }
  }

  function sendRequest({ number, request, keepalive }) {
    outstanding += 1;
    const answered = (answer) => {
      outstanding -= 1;
      send({ event: 'answered', number, status: answer.status, body: answer.body ?? null });
    };
    source.send(request, { keepalive }).then(answered, () => answered({ status: 0, body: null }));
  }

  function askQuestion(question) {
    const agreed = hooks.ask ? hooks.ask(question) : Promise.resolve(false);
    Promise.resolve(agreed).then((yes) => {
      if (yes) send({ event: 'confirmed', question });
    }, () => {});
  }

  function stopSaveTimer() {
    if (saveTimer === null) return;
    clearTimer(saveTimer);
    saveTimer = null;
  }

  return {
    send,
    busy: () => outstanding > 0 || unfinished() !== null,
  };
}

// Whether an open cell must be finished before `event`. Finishing and cancelling it are the
// events that end it, and starting the same cell again keeps it open.
function leavesCell(event, open) {
  if (event.event === 'finish_cell' || event.event === 'cancel_cell') return false;
  if (event.event === 'start_cell' && event.row === open.row && event.column === open.column) {
    return false;
  }
  return true;
}
