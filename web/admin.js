// The Admin centre's first page, for administrators: what needs attention now, the figures at a
// glance (each a way into its section), sign-ins over the last fourteen days and the largest
// sites. Everything comes from one request, GET /api/admin/overview.

import { api, formatSize, h, messageFor, organisationChrome, requireMe, setupTopbar, showMessage } from './common.js';
import { countText, mountAdminShell, updateBadges } from './admin-shell.js';
import { attentionItems, barGeometry, dayLabel, greeting, securityChecks, securityScore, weekCompare } from './admin-insights.js';

const $ = (id) => document.getElementById(id);
const SVG = 'http://www.w3.org/2000/svg';
const TONE_WORD = { stop: 'Urgent', warn: 'Check', info: 'Note' };

const me = await requireMe();
setupTopbar(me, $('error'));
mountAdminShell({ me, current: 'overview' });
await organisationChrome();

if (!me.is_admin) {
  $('status').textContent = 'Only administrators can see the overview.';
} else {
  const first = (me.name || '').split(/\s+/)[0];
  $('summary').textContent = `${greeting(new Date().getHours())}${first ? `, ${first}` : ''}. Here is ShareCraft today.`;
  const result = await api('GET', '/admin/overview');
  if (!result.ok) {
    showMessage($('error'), messageFor(result.error));
  } else {
    draw(result.data);
    $('content').hidden = false;
    updateBadges(result.data);
  }
}

function draw(o) {
  drawAttention(attentionItems(o));
  drawTiles(o);
  drawSecurity(o);
  drawSignIns(o.sign_ins ?? []);
  drawStorage(o.sites ?? {});
}

function drawAttention(items) {
  const list = $('attention');
  if (items.length === 0) {
    list.replaceChildren(
      h('li', { class: 'attention ok' }, h('span', { class: 'attention-mark', 'aria-hidden': 'true' }, '✓'),
        h('span', { class: 'attention-text' }, h('strong', {}, 'All clear'), h('span', {}, 'Nothing needs your attention right now.'))),
    );
    return;
  }
  list.replaceChildren(...items.map((item) => h(
    'li',
    { class: `attention ${item.tone}` },
    h('span', { class: 'attention-mark', 'aria-hidden': 'true' }, item.tone === 'info' ? 'i' : '!'),
    h('span', { class: 'attention-text' },
      h('strong', {}, h('span', { class: 'visually-hidden' }, `${TONE_WORD[item.tone]}: `), item.title),
      h('span', {}, item.text)),
    h('a', { class: 'button plain attention-action', href: item.href }, item.action),
  )));
}

function tile({ href, label, value, detail, icon }) {
  return h('li', {}, h('a', { class: 'stat-tile', href },
    h('span', { class: 'stat-label' }, label),
    h('span', { class: 'stat-value' }, value),
    h('span', { class: 'stat-detail' }, detail),
    icon ? h('span', { class: 'stat-icon', 'aria-hidden': 'true' }, icon) : null));
}

function drawTiles(o) {
  const people = o.people ?? {};
  const sites = o.sites ?? {};
  const parts = (list) => list.filter(Boolean).join(' · ') || ' ';
  $('tiles').replaceChildren(
    tile({
      href: '/people.html',
      label: 'People',
      value: String(people.total ?? 0),
      detail: parts([countText(people.admins ?? 0, ['administrator', 'administrators']), people.disabled ? `${people.disabled} disabled` : '']),
    }),
    tile({
      href: '/admin-sites.html',
      label: 'Sites',
      value: String(sites.active ?? 0),
      detail: parts([sites.hubs ? countText(sites.hubs, ['hub', 'hubs']) : '', sites.archived ? `${sites.archived} archived` : '', sites.deleted ? `${sites.deleted} deleted` : '']),
    }),
    tile({ href: '/admin-sites.html', label: 'Storage used', value: formatSize(sites.used ?? 0), detail: 'Every version, bins included' }),
    tile({ href: '/quarantine.html', label: 'Quarantine', value: String(o.quarantine ?? 0), detail: o.scanner ? 'Scanner on' : 'No scanner' }),
    tile({ href: '/requests.html', label: 'Access requests', value: String(o.requests_open ?? 0), detail: 'Waiting for an answer' }),
  );
}

function svg(name, attributes = {}, ...children) {
  const element = document.createElementNS(SVG, name);
  for (const [key, value] of Object.entries(attributes)) element.setAttribute(key, String(value));
  element.append(...children);
  return element;
}

/** The security checklist: a ring with the score, then each check, passed or with a way to fix it. */
function drawSecurity(o) {
  const checks = securityChecks(o);
  const score = securityScore(checks);
  const radius = 26;
  const circumference = 2 * Math.PI * radius;
  const ring = svg('svg', { viewBox: '0 0 64 64', width: 64, height: 64, 'aria-hidden': 'true', class: `ring ${score.tone}` });
  ring.append(
    svg('circle', { cx: 32, cy: 32, r: radius, class: 'ring-track' }),
    svg('circle', { cx: 32, cy: 32, r: radius, class: 'ring-fill', 'stroke-dasharray': `${(circumference * score.passed) / score.total} ${circumference}`, transform: 'rotate(-90 32 32)' }),
  );
  const label = svg('text', { x: 32, y: 37, 'text-anchor': 'middle', class: 'ring-label' });
  label.textContent = `${score.passed}/${score.total}`;
  ring.append(label);
  $('security-ring').replaceChildren(ring);
  $('security-text').textContent = score.passed === score.total
    ? 'Every check passes.'
    : `${score.passed} of ${score.total} checks pass. Each one that does not says how to fix it.`;
  $('security-checks').replaceChildren(...checks.map((check) => h(
    'li',
    { class: check.ok ? 'check-ok' : 'check-no' },
    h('span', { class: 'check-mark', 'aria-hidden': 'true' }, check.ok ? '✓' : '!'),
    h('span', { class: 'check-text' },
      h('strong', {}, h('span', { class: 'visually-hidden' }, check.ok ? 'Passes: ' : 'Needs work: '), check.title),
      h('span', {}, check.detail)),
    check.ok ? null : h('a', { href: check.href, class: 'check-fix' }, 'Fix'),
  )));
}

function drawSignIns(days) {
  const width = 560;
  const height = 140;
  const total = days.reduce((sum, d) => sum + (d.sign_ins || 0), 0);
  const refused = days.reduce((sum, d) => sum + (d.failed || 0), 0);
  $('signins-total').textContent = `${countText(total, ['sign-in', 'sign-ins'])}${refused ? `, ${countText(refused, ['refused', 'refused'])}` : ''}.`;
  const bars = barGeometry(days.map((d) => d.sign_ins), { width, height, gap: 6 });
  const chart = svg('svg', { viewBox: `0 0 ${width} ${height + 22}`, role: 'img', 'aria-label': `Sign-ins per day: ${countText(total, ['sign-in', 'sign-ins'])} in 14 days` });
  chart.append(svg('line', { x1: 0, x2: width, y1: height + 0.5, y2: height + 0.5, class: 'chart-base' }));
  // The last seven days sit on a faint band, so "this week" reads against the week before.
  if (bars.length >= 8) {
    const first = bars[bars.length - 7];
    const last = bars[bars.length - 1];
    const band = svg('rect', { x: first.x - 3, y: 0, width: last.x + last.w - first.x + 6, height, rx: 6, class: 'chart-week' });
    const tag = svg('text', { x: first.x + 2, y: 12, 'text-anchor': 'start', class: 'chart-week-label' });
    tag.textContent = 'This week';
    chart.append(band, tag);
  }
  bars.forEach((bar, index) => {
    const day = days[index];
    const label = `${dayLabel(day.day)}: ${countText(day.sign_ins, ['sign-in', 'sign-ins'])}${day.failed ? `, ${day.failed} refused` : ''}${day.locked ? `, ${countText(day.locked, ['lock-out', 'lock-outs'])}` : ''}`;
    const group = svg('g', { class: 'chart-bar' });
    group.append(
      svg('rect', { x: bar.x, y: 0, width: bar.w, height, class: 'chart-hit' }),
      svg('rect', { x: bar.x, y: bar.y, width: bar.w, height: Math.max(bar.h, day.sign_ins ? 2 : 0), rx: Math.min(4, bar.w / 2), class: 'chart-fill' }),
      svg('title', {}, label),
    );
    if (day.failed || day.locked) {
      group.append(svg('circle', { cx: bar.x + bar.w / 2, cy: Math.max(6, bar.y - 8), r: 4, class: day.locked ? 'chart-flag stop' : 'chart-flag' }));
    }
    if (index === 0 || index === days.length - 1 || index === Math.floor(days.length / 2)) {
      const text = svg('text', { x: bar.x + bar.w / 2, y: height + 16, 'text-anchor': 'middle', class: 'chart-axis' });
      text.textContent = dayLabel(day.day);
      group.append(text);
    }
    chart.append(group);
  });
  $('signins-chart').replaceChildren(chart);
  const arrow = { up: '↑', down: '↓', same: '→' };
  $('signins-week').replaceChildren(...weekCompare(days).map((item) => h('li', { class: `week-item ${item.trend}${item.tone ? ` ${item.tone}` : ''}` },
    h('span', { class: 'week-label' }, item.label),
    h('strong', { class: 'week-value' }, String(item.now)),
    h('span', { class: 'week-trend' }, h('span', { 'aria-hidden': 'true' }, `${arrow[item.trend]} `), item.words))));
  $('signins-table').tBodies[0].replaceChildren(...days.map((d) => h('tr', {},
    h('td', {}, dayLabel(d.day)), h('td', {}, String(d.sign_ins)), h('td', {}, String(d.failed)), h('td', {}, String(d.locked)))));
}

function drawStorage(sites) {
  const top = sites.top ?? [];
  $('storage-total').textContent = `${formatSize(sites.used ?? 0)} in all.`;
  const most = Math.max(1, ...top.map((s) => s.used));
  $('storage-bars').replaceChildren(...top.map((site) => {
    const share = Math.max(0.01, site.used / most);
    const quota = site.quota ? ` of ${formatSize(site.quota)}` : '';
    const fill = h('span', { class: 'storage-fill' });
    fill.style.inlineSize = `${(share * 100).toFixed(1)}%`; // through the CSSOM: the CSP allows no style attributes
    return h('li', {},
      h('span', { class: 'storage-name' }, site.name),
      h('span', { class: 'storage-size' }, `${formatSize(site.used)}${quota}`),
      h('span', { class: 'storage-track', 'aria-hidden': 'true' }, fill));
  }));
  if (top.length === 0) $('storage-bars').replaceChildren(h('li', { class: 'meta' }, 'No sites yet.'));
}
