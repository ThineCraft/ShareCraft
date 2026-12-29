// What the Admin centre's Overview makes of the server's figures (GET /api/admin/overview): the
// "Needs attention" list, the greeting, and the geometry of the sign-in chart. Pure and tested.

import { countText } from './admin-shell.js';

/** Whole days from `now` to the day `expires` ("2027-01-05"), both UTC; NaN without one. */
function daysLeft(expires, now) {
  return (Date.parse(expires) - Date.parse(now.toISOString().slice(0, 10))) / 86_400_000;
}

/**
 * The Overview's line on ShareCraft's own HTTPS (mode and certificate expiry), or null when it
 * is off.
 */
export function httpsLine(overview, now = new Date()) {
  const https = overview?.https;
  if (!https || https.mode === 'off') return null;
  const by = https.mode === 'files' ? 'your own certificate files' : 'Let’s Encrypt';
  let certificate;
  if (!https.expires) certificate = https.mode === 'files' ? 'expiry date unknown' : 'the certificate has not been issued yet';
  else if (daysLeft(https.expires, now) < 0) certificate = `certificate ran out on ${https.expires}`;
  else certificate = https.mode === 'files' ? `valid until ${https.expires}` : `certificate valid until ${https.expires}`;
  return `HTTPS: ${by}, ${certificate}.`;
}

/**
 * The things an administrator should look at, most urgent first. Each is
 * `{ key, tone: 'stop' | 'warn' | 'info', title, text, href, action }`. Empty when all is well.
 * `href` and `action` are left out where no page can put it right (HTTPS). `now` is today.
 */
export function attentionItems(overview, now = new Date()) {
  const o = overview ?? {};
  const items = [];
  const days = Array.isArray(o.sign_ins) ? o.sign_ins : [];
  const lastWeek = days.slice(-7);
  const locked = lastWeek.reduce((sum, day) => sum + (Number(day.locked) || 0), 0);
  const failed = lastWeek.reduce((sum, day) => sum + (Number(day.failed) || 0), 0);
  const held = Number(o.quarantine) || 0;
  if (held > 0) {
    items.push({
      key: 'quarantine',
      tone: 'stop',
      title: `${countText(held, ['file is', 'files are'])} held in quarantine`,
      text: 'Nobody can open them until an administrator releases or deletes them.',
      href: '/quarantine.html',
      action: 'Review the quarantine',
    });
  }
  if (locked > 0) {
    items.push({
      key: 'locked',
      tone: 'stop',
      title: `${countText(locked, ['sign-in lock-out', 'sign-in lock-outs'])} this week`,
      text: 'Too many wrong passwords in a row locked an account or an address for a while.',
      href: '/activity-log.html?filter=sign_in',
      action: 'See the sign-ins',
    });
  }
  const failing = Number(o.sources?.failing) || 0;
  if (failing > 0) {
    items.push({
      key: 'sources-failing',
      tone: 'stop',
      title: `${countText(failing, ['connected library is', 'connected libraries are'])} not in step`,
      text: 'A sync failed, the storage refused the connection, or changes could not be written to it.',
      href: '/storage.html?show=attention',
      action: 'See which',
    });
  }
  const secrets = Array.isArray(o.secrets) ? o.secrets : [];
  const expired = secrets.filter((s) => s.status === 'expired');
  const soon = secrets.filter((s) => s.status === 'expires_soon');
  if (expired.length > 0) {
    items.push({
      key: 'secret-expired',
      tone: 'stop',
      title: expired.length === 1 ? `The Microsoft 365 secret for ${expired[0].name} has run out` : `${expired.length} Microsoft 365 secrets have run out`,
      text: 'SharePoint libraries on that connection can no longer be read or written. Make a new secret and set it under Storage settings.',
      href: '/sharing.html#m365',
      action: 'Renew it',
    });
  }
  if (soon.length > 0) {
    const first = soon.map((s) => s.expires).filter(Boolean).sort()[0];
    items.push({
      key: 'secret-soon',
      tone: 'warn',
      title: soon.length === 1 ? `The Microsoft 365 secret for ${soon[0].name} runs out soon` : `${soon.length} Microsoft 365 secrets run out soon`,
      text: `${first ? `The first stops working on ${first}. ` : ''}Renew it before then so SharePoint libraries keep working.`,
      href: '/sharing.html#m365',
      action: 'Renew it',
    });
  }
  if (o.microsoft_signin_secret) {
    items.push({
      key: 'microsoft-signin-secret',
      tone: 'warn',
      title: `The Microsoft sign-in secret runs out on ${o.microsoft_signin_secret.expires}.`,
      text: 'Make a new one in Entra and enter it on the Microsoft sign-in settings.',
      href: '/sharing.html#microsoft-signin',
      action: 'Renew it',
    });
  }
  const https = o.https ?? {};
  const left = daysLeft(https.expires, now);
  if (left < 14) {
    items.push({
      key: 'https-expiry',
      tone: left < 0 ? 'stop' : 'warn',
      title: `The HTTPS certificate ${left < 0 ? 'ran' : 'runs'} out on ${https.expires}.`,
      text: https.mode === 'files'
        ? 'Put a new certificate and key in the files ShareCraft reads, then restart ShareCraft.'
        : 'ShareCraft renews it by itself well before this. Check the server log for why it has not.',
    });
  }
  if (https.last_error) {
    items.push({
      key: 'https-renewal',
      tone: 'warn',
      title: `ShareCraft could not ${https.expires ? 'renew' : 'get'} its HTTPS certificate: ${https.last_error.replace(/\.$/, '')}.`,
      text: `${https.last_attempt ? `Last tried on ${https.last_attempt}. ` : ''}It keeps trying. The server log has each attempt.`,
    });
  }
  const waitingSources = Number(o.sources?.waiting) || 0;
  if (waitingSources > 0) {
    items.push({
      key: 'sources-waiting',
      tone: 'warn',
      title: countText(waitingSources, ['connected library waits on its storage', 'connected libraries wait on their storage']),
      text: 'The storage cannot be reached, asked ShareCraft to slow down, or does not accept changes for now. Files can still be opened.',
      href: '/storage.html?show=attention',
      action: 'See which',
    });
  }  const requests = Number(o.requests_open) || 0;
  if (requests > 0) {
    items.push({
      key: 'requests',
      tone: 'warn',
      title: `${countText(requests, ['request for access is', 'requests for access are'])} waiting`,
      text: 'People are waiting for an answer from whoever manages those items.',
      href: '/requests.html',
      action: 'Open the requests',
    });
  }
  if (o.scanner === false) {
    items.push({
      key: 'scanner',
      tone: 'warn',
      title: 'No malware scanner is set up',
      text: 'New uploads are available at once, without being checked.',
      href: '/sharing.html#safety',
      action: 'Set up a scanner',
    });
  }
  if (o.sharing?.anyone_links) {
    const most = Number(o.sharing.anyone_link_max_days) || 0;
    items.push({
      key: 'anyone',
      tone: 'warn',
      title: 'Links for anyone are on',
      text: `Anyone with such a link can open what it shares, for up to ${countText(most, ['day', 'days'])}.`,
      href: '/sharing.html#general',
      action: 'Review sharing',
    });
  }
  const admins = Number(o.people?.admins) || 0;
  if (admins === 1) {
    items.push({
      key: 'admins',
      tone: 'warn',
      title: 'Only one administrator',
      text: 'If that account is lost, nobody can manage people, sites or settings.',
      href: '/people.html',
      action: 'Add another',
    });
  }
  const full = (o.sites?.top ?? []).filter((site) => site.quota && site.used / site.quota >= 0.9);
  for (const site of full) {
    items.push({
      key: `quota-${site.id}`,
      tone: site.used >= site.quota ? 'stop' : 'warn',
      title: `${site.name} is ${Math.min(999, Math.round((site.used / site.quota) * 100))}% full`,
      text: 'People cannot upload there once it reaches its quota.',
      href: '/admin-sites.html',
      action: 'See the sites',
    });
  }
  if (failed >= 10 && locked === 0) {
    items.push({
      key: 'failed',
      tone: 'info',
      title: `${failed} refused sign-ins this week`,
      text: 'Wrong passwords for known accounts, or disabled accounts trying to sign in.',
      href: '/activity-log.html?filter=sign_in',
      action: 'See the sign-ins',
    });
  }
  const never = Number(o.people?.never_signed_in) || 0;
  if (never > 0) {
    items.push({
      key: 'never',
      tone: 'info',
      title: `${countText(never, ['person has', 'people have'])} never signed in`,
      text: 'Their accounts exist but have not been used yet.',
      href: '/people.html?show=never',
      action: 'See who',
    });
  }
  const deleted = Number(o.sites?.deleted) || 0;
  if (deleted > 0) {
    items.push({
      key: 'deleted',
      tone: 'info',
      title: `${countText(deleted, ['deleted site', 'deleted sites'])} can still be restored`,
      text: 'Each is purged for good 93 days after it was deleted.',
      href: '/admin-sites.html',
      action: 'See the sites',
    });
  }
  const order = { stop: 0, warn: 1, info: 2 };
  return items.map((item, index) => ({ item, index }))
    .sort((a, b) => order[a.item.tone] - order[b.item.tone] || a.index - b.index)
    .map(({ item }) => item);
}

/** "Good morning", "Good afternoon" or "Good evening" for the hour (0 to 23). */
export function greeting(hour) {
  if (hour < 5 || hour >= 18) return 'Good evening';
  if (hour < 12) return 'Good morning';
  return 'Good afternoon';
}

/**
 * Bars for `values` in a `width` by `height` box with `gap` between bars: `{ x, y, w, h }` each,
 * anchored to the bottom, the tallest reaching the top. A zero is a 0-high bar.
 */
export function barGeometry(values, { width, height, gap = 2 }) {
  const list = Array.isArray(values) ? values.map((v) => Math.max(0, Number(v) || 0)) : [];
  if (list.length === 0) return [];
  const most = Math.max(...list);
  const w = (width - gap * (list.length - 1)) / list.length;
  return list.map((value, index) => {
    const h = most === 0 ? 0 : (value / most) * height;
    return { x: index * (w + gap), y: height - h, w, h };
  });
}

/** A day "2026-12-01" as a short label in `language`: "1 Dec". */
export function dayLabel(day, language = 'en') {
  const date = new Date(`${day}T12:00:00Z`);
  if (Number.isNaN(date.getTime())) return String(day);
  return new Intl.DateTimeFormat(language, { day: 'numeric', month: 'short', timeZone: 'UTC' }).format(date);
}

/**
 * The security checklist: `{ key, ok, title, detail, href }` for each check, in order. Built
 * from the overview's figures, so it needs no other request.
 */
export function securityChecks(overview) {
  const o = overview ?? {};
  const lastWeek = (Array.isArray(o.sign_ins) ? o.sign_ins : []).slice(-7);
  const locked = lastWeek.reduce((sum, day) => sum + (Number(day.locked) || 0), 0);
  const maxDays = Number(o.sharing?.anyone_link_max_days) || 0;
  const admins = Number(o.people?.admins) || 0;
  const stale = Number(o.people?.stale_admins) || 0;
  const blocked = Number(o.blocked_types) || 0;
  const held = Number(o.quarantine) || 0;
  const connected = Number(o.sources?.total) || 0;
  const outOfStep = Number(o.sources?.failing) || 0;
  const tenants = Number(o.microsoft365_connections) || 0;
  const secrets = Array.isArray(o.secrets) ? o.secrets : [];
  const storage = [];
  // Only for an organisation that uses connected storage or Microsoft 365.
  if (connected > 0) {
    storage.push({
      key: 'storage',
      ok: outOfStep === 0,
      title: 'Every connected library is in step',
      detail: outOfStep === 0 ? `All ${countText(connected, ['connected library', 'connected libraries'])} synced or waiting normally.` : `${countText(outOfStep, ['is', 'are'])} failing or refused by the storage.`,
      href: '/storage.html?show=attention',
    });
  }
  if (tenants > 0) {
    const expired = secrets.filter((s) => s.status === 'expired').length;
    storage.push({
      key: 'secrets',
      ok: secrets.length === 0,
      title: 'Microsoft 365 secrets are current',
      detail: secrets.length === 0 ? 'None runs out within 30 days.' : expired > 0 ? `${countText(expired, ['has', 'have'])} run out.` : `${countText(secrets.length, ['runs', 'run'])} out within 30 days.`,
      href: '/sharing.html#m365',
    });
  }
  return [
    {
      key: 'scanner',
      ok: o.scanner === true,
      title: 'Uploads are scanned for malware',
      detail: o.scanner ? 'A scanner checks every new upload.' : 'No scanner is set up.',
      href: '/sharing.html#scanner',
    },
    {
      key: 'anyone',
      ok: !o.sharing?.anyone_links || maxDays <= 30,
      title: 'Links for anyone are off or short-lived',
      detail: !o.sharing?.anyone_links ? 'They are off.' : `They are on, for up to ${countText(maxDays, ['day', 'days'])}.`,
      href: '/sharing.html#anyone-links',
    },
    {
      key: 'blocked',
      ok: blocked > 0,
      title: 'Dangerous file types are blocked',
      detail: blocked > 0 ? `${countText(blocked, ['type is', 'types are'])} blocked everywhere.` : 'No file type is blocked.',
      href: '/sharing.html#files',
    },
    {
      key: 'admins',
      ok: admins >= 2,
      title: 'More than one administrator',
      detail: `${countText(admins, ['administrator', 'administrators'])}.`,
      href: '/people.html?show=admins',
    },
    {
      key: 'stale',
      ok: stale === 0,
      title: 'Every administrator is active',
      detail: stale === 0 ? 'All have signed in within 90 days.' : `${countText(stale, ['has', 'have'])} not signed in for 90 days.`,
      href: '/people.html?show=admins&sort=recent',
    },
    {
      key: 'locked',
      ok: locked === 0,
      title: 'No sign-in lock-outs this week',
      detail: locked === 0 ? 'Nobody tripped the sign-in throttle.' : `${countText(locked, ['lock-out', 'lock-outs'])} in the last 7 days.`,
      href: '/activity-log.html?filter=sign_in&days=7',
    },
    {
      key: 'quarantine',
      ok: held === 0,
      title: 'Nothing waits in quarantine',
      detail: held === 0 ? 'The quarantine is empty.' : `${countText(held, ['file is', 'files are'])} held.`,
      href: '/quarantine.html',
    },
    ...storage,
  ];
}

/** The score of `checks`: `{ passed, total, tone }`, the tone 'ok' for all, 'warn' for most, else 'stop'. */
export function securityScore(checks) {
  const total = checks.length;
  const passed = checks.filter((check) => check.ok).length;
  const tone = passed === total ? 'ok' : passed >= total - 2 ? 'warn' : 'stop';
  return { passed, total, tone };
}

/**
 * This week against the week before, from `days` (the overview's `sign_ins`, oldest first, 14
 * days): `[{ key, label, now, before, trend, words, tone }]` for sign-ins, refused sign-ins and
 * lock-outs. `trend` is 'up', 'down' or 'same'; `words` says it ("up 50% on last week", "new this
 * week", "same as last week"); `tone` is 'warn' when refusals or lock-outs rose, else ''.
 */
export function weekCompare(days) {
  const list = Array.isArray(days) ? days : [];
  const now = list.slice(-7);
  const before = list.slice(-14, -7);
  const sum = (part, key) => part.reduce((total, day) => total + (Number(day[key]) || 0), 0);
  return [
    { key: 'sign_ins', label: 'Sign-ins', bad: false },
    { key: 'failed', label: 'Refused', bad: true },
    { key: 'locked', label: 'Lock-outs', bad: true },
  ].map(({ key, label, bad }) => {
    const a = sum(now, key);
    const b = sum(before, key);
    let trend = 'same';
    let words = 'same as last week';
    if (a > b) {
      trend = 'up';
      words = b === 0 ? 'new this week' : `up ${Math.round(((a - b) / b) * 100)}% on last week`;
    } else if (a < b) {
      trend = 'down';
      words = `down ${Math.round(((b - a) / b) * 100)}% on last week`;
    }
    return { key, label, now: a, before: b, trend, words, tone: bad && trend === 'up' ? 'warn' : '' };
  });
}

/**
 * The first-run guide on the Overview: `[{ key, title, detail, done, href }]` from the overview's
 * figures and `extra`: `{ regionalChanged, branded }` (whether the language or time zone was ever
 * set, and whether a theme or icon of the organisation's own exists).
 */
export function setupSteps(overview, extra = {}) {
  const o = overview ?? {};
  const sites = (Number(o.sites?.active) || 0) + (Number(o.sites?.archived) || 0);
  const people = Number(o.people?.total) || 0;
  const admins = Number(o.people?.admins) || 0;
  return [
    { key: 'site', title: 'Create the first site', detail: 'A site holds a team’s libraries, pages and groups.', done: sites > 0, href: '/admin-sites.html' },
    { key: 'people', title: 'Add the people who will use it', detail: 'One at a time, or many at once from a CSV file.', done: people > 1, href: '/people.html' },
    { key: 'admins', title: 'Make a second administrator', detail: 'So nobody is locked out when one is away.', done: admins >= 2, href: '/people.html?show=admins' },
    { key: 'regional', title: 'Choose the language and time zone', detail: 'Used by new sites and in every date shown.', done: Boolean(extra.regionalChanged), href: '/sharing.html#regional' },
    { key: 'brand', title: 'Make it look like yours', detail: 'Add a theme or an icon in the Brand centre.', done: Boolean(extra.branded), href: '/brand-centre.html' },
  ];
}

/**
 * The Overview's Connected libraries tile from the overview's figures, or null for an
 * organisation with none: `{ href, value, detail }`. Trouble leads to the Needs attention view.
 */
export function storageTile(overview) {
  const s = overview?.sources ?? {};
  const total = Number(s.total) || 0;
  if (total === 0) return null;
  const failing = Number(s.failing) || 0;
  const waiting = Number(s.waiting) || 0;
  const parts = [failing ? `${failing} not in step` : '', waiting ? `${waiting} waiting` : ''].filter(Boolean);
  return {
    href: failing || waiting ? '/storage.html?show=attention' : '/storage.html',
    value: String(total),
    detail: parts.length ? parts.join(' · ') : 'All in step',
  };
}