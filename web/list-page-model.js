export { hydrateResolved, visibleRootFields } from './list-fields.js';
export { createBinPager, createStructureWatcher } from './list-history.js';

/** Reload options for an acknowledged item conflict; no second discard question is needed. */
export function conflictReloadOptions() {
  return { discard: false };
}

/**
 * Whether expanding a row must fetch the item again: nothing is cached, or the row's version
 * (query rows carry it) differs from the version the cached groups were read at.
 */
export function expandedNeedsFetch(cached, cachedVersion, rowVersion) {
  if (!cached) return true;
  return Boolean(rowVersion) && rowVersion !== cachedVersion;
}

/** Whether a page-level Escape should close the item panel rather than an open dialog. */
export function shouldCloseItemOnEscape(event, { panelHidden, dialogOpen }) {
  return event.key === 'Escape'
    && !panelHidden
    && !event.defaultPrevented
    && !event.target?.closest?.('dialog')
    && !dialogOpen;
}
