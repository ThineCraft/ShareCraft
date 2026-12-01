// Empty Quarantine and Access requests pages that still say something useful: what "nothing
// here" means right now (no scanner set up means nothing can be caught) and the last few things
// that happened there, from the event log. Pure and tested: `emptyAdvice`, `RECENT_KINDS`.

import { api, h } from './common.js';
import { eventSentence } from './activity-log-text.js';
import { agoText } from './people-view.js';

/** The events each page's "Recently" list shows. */
export const RECENT_KINDS = Object.freeze({
  quarantine: ['content.released'],
  requests: ['request.approved', 'request.declined'],
});

/**
 * What the empty page says beyond "nothing here", from the overview's figures: `{ tone, text,
 * link?, href? }`. Quarantine without a scanner warns that nothing can be caught.
 */
export function emptyAdvice(kind, overview) {
  if (kind === 'quarantine') {
    if (overview && !overview.scanner) {
      return { tone: 'warn', text: 'No malware scanner is set up, so uploads are not checked and nothing can be caught here.', link: 'Set up a scanner', href: '/sharing.html#scanner' };
    }
    return { tone: 'ok', text: 'Uploads are checked by the malware scanner. Anything it flags waits here until an administrator releases or deletes it.' };
  }
  return { tone: 'ok', text: 'When someone asks for access to an item you manage, the request waits here for you to approve or decline it.' };
}

/**
 * Fills the page's empty state (`element`, holding `.calm-more`) for `kind` ('quarantine' or
 * 'requests'). Administrators also see the last five things that happened there.
 */
export async function fillEmpty(element, kind, { isAdmin }) {
  const more = element?.querySelector('.calm-more');
  if (!more) return;
  let overview = null;
  if (isAdmin && kind === 'quarantine') {
    const result = await api('GET', '/admin/overview');
    if (result.ok) overview = result.data;
  }
  const advice = emptyAdvice(kind, overview);
  const parts = [h('p', { class: `calm-advice ${advice.tone}` }, advice.text, advice.link ? ' ' : null, advice.link ? h('a', { href: advice.href }, advice.link) : null)];
  if (isAdmin) {
    const result = await api('GET', `/admin/events?kinds=${RECENT_KINDS[kind].join(',')}&limit=5`);
    if (result.ok && result.data.events.length) {
      parts.push(h('h2', { class: 'calm-recent-heading' }, 'Recently'),
        h('ul', { class: 'calm-recent' }, ...result.data.events.map((event) => h('li', {},
          h('span', {}, eventSentence(event)), h('time', { datetime: event.at, class: 'meta' }, agoText(event.at))))),
        h('p', {}, h('a', { href: `/activity-log.html?filter=${kind === 'requests' ? 'access' : 'content'}` }, 'All of it in the Activity log')));
    }
  }
  more.replaceChildren(...parts);
}
