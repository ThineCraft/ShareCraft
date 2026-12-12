// The page's link to the Rust client: events go in, updates come out. This is the one place that
// sends events, so it is the one place that gives each event its identifier, and the one place
// that finishes an open cell before the person does anything else. Events are handled one at a time,
// in the order they were sent; an event sent while another is being handled waits its turn.
//
// `client` is the WebAssembly `TableClient`. `source` is `listSource` from list-source.js.
// `draw(screen)` draws a screen. `cell` is the open cell as cell-editor.js gives it: `state()` is
// `{ row, column, name, changed, refused }`, or `null` when none is open or it is being saved, and
// `leave()` is the event that finishes it, or `null`. `hooks` holds the parts that show things:
// `ask(question)` resolves to whether the person agreed, `say(text)`, `focus(target)`,
// `highlight(row)`, and `remember(view)` when a later task needs it. A missing hook does nothing.

// Events that come by themselves. What is half typed in a cell is not finished for them.
const BACKGROUND = new Set(['started', 'answered', 'save_timer', 'confirmed', 'leaving']);
// Events that end the open cell themselves.
const ENDS_CELL = new Set(['finish_cell', 'cancel_cell']);
// Requests that only read. Leaving the page while one is out loses nothing.
const READS = new Set(['load_views', 'run_query', 'get_row']);

const sameCell = (one, other) => one.row === other?.row && one.column === other?.column;

/**
 * Returns `{ send(event), busy() }`. `send` queues an event; `busy()` says whether leaving the page
 * would lose something: a save is out, or a cell has text that is not saved.
 */
export function createPort({
  client,
  source,
  draw,
  cell,
  hooks = {},
  newId = () => globalThis.crypto.randomUUID(),
  setTimer = globalThis.setTimeout,
  clearTimer = globalThis.clearTimeout,
}) {
  const queue = [];
  let running = false;
  let saves = 0;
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
        const leaving = leavesCell(event) ? cell.leave() : null;
        if (leaving) apply(stamp(leaving));
        apply(event);
      }
    } finally {
      running = false;
    }
  }

  // Whether the person goes on from the open cell with `event`. Starting the same cell again keeps
  // it open.
  function leavesCell(event) {
    if (BACKGROUND.has(event.event) || ENDS_CELL.has(event.event)) return false;
    return event.event !== 'start_cell' || !sameCell(event, cell.state());
  }

  function apply(event) {
    const open = ENDS_CELL.has(event.event) ? null : cell.state();
    const update = JSON.parse(client.handle(JSON.stringify(event)));
    if (update.screen) draw(update.screen);
    for (const effect of update.effects ?? []) run(effect);
    // The cell went with its row or column, and what was typed in it with the cell. Rust doesn't
    // know of text it wasn't given; of a value it refused it speaks itself.
    if (open?.changed && !open.refused && !sameCell(open, cell.state())) {
      hooks.say?.(`${open.name} was not saved.`);
    }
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
    const weight = READS.has(request.request) ? 0 : 1;
    saves += weight;
    const answered = (answer) => {
      saves -= weight;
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
    busy: () => saves > 0 || Boolean(cell.state()?.changed),
  };
}
