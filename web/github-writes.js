// The words of a read-and-write GitHub library (owned by the GitHub track; stubs until it is
// built).

/** How the pages name the store. */
export const STORE_NAME = 'GitHub';

/** The first sentence of an away library, by away reason (filled by the track). */
export const AWAY_WORDS = {};

/** The library's summary; null: source-panel keeps today's summary. */
// eslint-disable-next-line no-unused-vars
export function summary(source, age, now) {
  return null;
}

/** The read-and-write panel of the library's settings; null: none is shown. */
// eslint-disable-next-line no-unused-vars
export function modePanel(source, isAdmin) {
  return null;
}

/** Whether items may be copied out of a read-only GitHub library (already allowed). */
export const COPY_OUT = true;
