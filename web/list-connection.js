// Reading the list's items again once the server can be reached. Nothing is sent while they are being
// read, so the view's Retry at the same moment doesn't make it two requests.

/**
 * Follows the rows on screen. `link` is the page's connection (connection.js), and `refresh()` has the
 * rows read again. When they could not be read and the connection is gone, that is done as soon as it is
 * back. An open cell is waited for, because the rows read can be without its row.
 *
 * Returns `{ draw(screen) }`, to be called with every screen.
 */
export function createReadAgain({ link, refresh }) {
  let rows = { state: 'loading', cell: null };
  let waiting = false;
  let due = false;

  // Runs after the events that are being handled, as one of them may open the next cell.
  function check() {
    if (rows.state !== 'failed') due = false;
    else if (due && !rows.cell) {
      due = false;
      refresh();
    } else if (!due && !waiting && link && link.state !== 'online') wait();
  }

  async function wait() {
    waiting = true;
    // The connection stops waiting after a while, which says nothing of the rows.
    while (!(await link.whenBack()));
    waiting = false;
    due = true;
    check();
  }

  return {
    draw(screen) {
      rows = screen.rows;
      queueMicrotask(check);
    },
  };
}
