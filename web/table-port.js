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
// `highlight(row)`, `remember(view)`, and `broken(text)`, which says for good that the page has to be
// reloaded. A missing hook does nothing.

// Events that come by themselves. What is half typed in a cell is not finished for them.
const BACKGROUND = new Set(['started', 'answered', 'save_timer', 'confirmed', 'leaving']);
// Events that end the open cell themselves.
const ENDS_CELL = new Set(['finish_cell', 'cancel_cell']);
// Requests that only read. Leaving the page while one is out loses nothing.
const READS = new Set(['load_views', 'run_query', 'get_row']);

// What is said when the Rust client failed. It can't go on after that.
const BROKEN = 'Something went wrong on this page. Reload the page to go on.';

const sameCell = (one, other) => one.row === other?.row && one.column === other?.column;

/** Whether an effect tells the person something. */
export const speaks = ({ effect }) => effect === 'say' || effect === 'ask';

/**
 * Returns `{ send(event, { late }), attempt(event, judge), busy() }`. `send` queues an event. With `late`
 * it follows an answer that came after the person went on, so it leaves the open cell alone. `busy()` says
 * whether leaving the page would lose something: a save is out, or a cell has text that is not saved.
 *
 * `attempt` sends an event for a dialog that stays open until it is known how that went. From then on
 * `judge(event, { effects }, own)` is called for every event that was handled, once the screen is
 * drawn; `own` says that it is the attempt's. It returns `undefined` to wait, or whether the attempt
 * went well. The promise resolves to `{ ok, reason, question }`. When the attempt was refused, what
 * that update says and asks is in `reason` and `question`, for the dialog to show in place of the page.
 * `'keep'` waits too, but keeps what this update says and asks until the outcome is known.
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

  // The attempts whose outcome is not known yet: `{ judge, resolve, kept }`.
  let attempts = [];

  const stamp = (event) => ({ ...event, new_id: newId() });

  function send(event, { late = false } = {}) {
    queue.push({ event: stamp(event), late });
    drain();
  }

  function attempt(event, judge) {
    return new Promise((resolve) => {
      queue.push({ event: stamp(event), attempted: { judge, resolve, kept: [] } });
      drain();
    });
  }

  // Handles what is queued, one event after another. Nothing here is awaited, so an event that
  // arrives meanwhile is only queued and runs when the current one is done.
  function drain() {
    if (running) return;
    running = true;
    try {
      while (queue.length > 0) {
        const { event, attempted, late } = queue.shift();
        const leaving = !late && leavesCell(event) ? cell.leave() : null;
        if (leaving) apply(stamp(leaving));
        if (attempted) attempts.push(attempted);
        apply(event, attempted);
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

  function apply(event, attempted = null) {
    const open = ENDS_CELL.has(event.event) ? null : cell.state();
    let update;
    try {
      update = JSON.parse(client.handle(JSON.stringify(event)));
    } catch (error) {
      console.error(error);
      giveUp();
      return;
    }
    try {
      if (update.screen) draw(update.screen);
    } catch (error) {
      // A request that was not sent, or a save timer not started, would lose more than the drawing.
      console.error(error);
    }
    for (const effect of judged(event, update.effects ?? [], attempted)) run(effect);
    // The cell went with its row or column, and what was typed in it with the cell. Rust doesn't
    // know of text it wasn't given; of a value it refused it speaks itself.
    if (open?.changed && !open.refused && !sameCell(open, cell.state())) {
      hooks.say?.(`${open.name} was not saved.`);
    }
  }

  // Says that the page can't go on, also in the dialogs that wait for an attempt.
  function giveUp() {
    hooks.broken?.(BROKEN);
    for (const { resolve } of attempts.splice(0)) resolve({ ok: false, reason: BROKEN, question: null });
  }

  // Settles the attempts that this update decides. Returns the effects left for the page.
  function judged(event, effects, attempted) {
    let left = effects;
    attempts = attempts.filter((each) => {
      const ok = each.judge(event, { effects }, each === attempted);
      if (ok === undefined) return true;
      if (ok === true) {
        // Nothing was refused, so what was kept is for the page after all.
        left = [...each.kept, ...left];
        each.resolve({ ok, reason: null, question: null });
        return false;
      }
      const told = [...each.kept, ...left.filter(speaks)];
      left = left.filter((effect) => !told.includes(effect));
      if (ok === 'keep') {
        each.kept = told;
        return true;
      }
      each.resolve({
        ok,
        reason: told.find(({ effect }) => effect === 'say')?.text ?? null,
        question: told.find(({ effect }) => effect === 'ask')?.question ?? null,
      });
      return false;
    });
    return left;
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
    attempt,
    busy: () => saves > 0 || Boolean(cell.state()?.changed),
  };
}
